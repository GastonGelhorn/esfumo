//! Cooperative heavy-job admission. Waiting clients own their tickets. There
//! is no polling or extra process when the queue is empty.
use crate::*;

#[derive(clap::Args)]
#[group(id = "AdmissionOptions")]
pub struct Options {
    /// Queue a build or another expensive command. Tests use the queue automatically.
    #[arg(long)]
    pub heavy: bool,
    /// Interactive tasks take precedence over other queued tasks.
    #[arg(long)]
    pub priority: bool,
    /// Maximum time to wait for capacity, in seconds.
    #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u64).range(0..=3600))]
    pub wait: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    max_tasks: Option<usize>,
    memory_mib: Option<u64>,
    min_free_mib: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Ticket {
    owner: Identity,
    priority: u8,
    running: bool,
}

pub struct Permit(PathBuf);
impl Drop for Permit {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn limits(home: &Path) -> Result<Limits> {
    let p = home.join("limits.toml");
    let l: Limits = if p.exists() {
        toml::from_str(&fs::read_to_string(p)?).context("INVALID_LIMITS: Check limits.toml")?
    } else {
        Limits {
            max_tasks: None,
            memory_mib: None,
            min_free_mib: None,
        }
    };
    ensure!(
        (1..=256).contains(&l.max_tasks.unwrap_or(4)) && l.memory_mib != Some(0),
        "INVALID_LIMITS: Use max_tasks 1..256 and a positive memory_mib"
    );
    Ok(l)
}

pub fn check_space(home: &Path) -> Result<()> {
    let floor = limits(home)?.min_free_mib.unwrap_or(16);
    ensure!(
        runtime::free(home)? / 1_048_576 >= floor,
        "LOW_DISK: Need {floor} MiB free in the session store"
    );
    Ok(())
}

pub fn check_pressure(level: i32) -> Result<()> {
    ensure!(
        level < 4,
        "MEMORY_PRESSURE: macOS reports critical pressure"
    );
    Ok(())
}

fn queue(home: &Path) -> Result<(usize, Vec<PathBuf>)> {
    let mut running = 0;
    let mut waiting = vec![];
    let dir = home.join("queue");
    if dir.exists() {
        for e in fs::read_dir(dir)? {
            let path = e?.path();
            if path.extension().is_none_or(|x| x != "ticket") {
                continue;
            }
            let Ok(ticket) = read_json::<Ticket>(&path) else {
                continue;
            };
            if !ticket.owner.alive() {
                let _ = fs::remove_file(path);
                continue;
            }
            if ticket.running {
                running += 1;
            } else {
                waiting.push((std::cmp::Reverse(ticket.priority), path));
            }
        }
    }
    waiting.sort_unstable();
    Ok((running, waiting.into_iter().map(|(_, p)| p).collect()))
}

fn available(l: &Limits, active: usize, pressure: i32, bytes: u64) -> usize {
    let n = l.max_tasks.unwrap_or(4);
    if pressure >= 4 || l.memory_mib.is_some_and(|budget| bytes / 1048576 >= budget) {
        return 0;
    }
    (if pressure >= 2 { n.min(1) } else { n }).saturating_sub(active)
}

pub fn summary(store: &Store, usage: &Value) -> Result<Value> {
    let l = limits(&store.home)?;
    let _lock = lock(&store.home, "admission")?;
    let (active, waiting) = queue(&store.home)?;
    let memory = usage["total"]["memory_bytes"].as_u64().unwrap_or(0);
    let pressure = usage["memory_pressure"].as_i64().unwrap_or(1) as i32;
    Ok(
        json!({"max_tasks":l.max_tasks.unwrap_or(4),"memory_mib":l.memory_mib,
        "running":active,"waiting":waiting.len(),"available_slots":available(&l,active,pressure,memory)}),
    )
}

pub fn enter(store: &Store, o: &Options, existing: bool) -> Result<Permit> {
    let h = &store.home;
    let l = limits(h)?;
    let dir = h.join("queue");
    fs::create_dir_all(&dir)?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let permit = Permit(dir.join(format!("{now:032}-{}.ticket", token())));
    let mut ticket = Ticket {
        owner: Identity::me(),
        priority: if o.priority { 2 } else { u8::from(existing) },
        running: false,
    };
    atomic(&permit.0, &ticket)?;
    let start = Instant::now();
    loop {
        {
            let _guard = lock(h, "admission")?;
            let (active, waiting) = queue(h)?;
            if waiting.first() == Some(&permit.0) {
                let bytes = if l.memory_mib.is_some() {
                    metrics::report(store, None, None, None)?["total"]["memory_bytes"]
                        .as_u64()
                        .unwrap_or(0)
                } else {
                    0
                };
                if available(&l, active, state::pressure(), bytes) > 0 {
                    ticket.running = true;
                    atomic(&permit.0, &ticket)?;
                    return Ok(permit);
                }
            }
        }
        ensure!(
            start.elapsed() < Duration::from_secs(o.wait),
            "CAPACITY_BUSY: No free heavy task slot within the wait limit"
        );
        pause(100);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn memory_pressure_sheds_load_and_recovers() {
        let l = Limits {
            max_tasks: Some(4),
            memory_mib: Some(100),
            min_free_mib: None,
        };
        assert_eq!(available(&l, 0, 1, 0), 4);
        assert_eq!(available(&l, 0, 2, 0), 1);
        assert_eq!(available(&l, 1, 2, 0), 0);
        assert_eq!(available(&l, 0, 4, 0), 0);
        assert_eq!(available(&l, 0, 1, 100 * 1048576), 0);
        assert!(
            check_pressure(4)
                .unwrap_err()
                .to_string()
                .starts_with("MEMORY_PRESSURE:")
        );
        assert!(check_pressure(1).is_ok());
        assert_eq!(available(&l, 1, 1, 0), 3);
    }
}
