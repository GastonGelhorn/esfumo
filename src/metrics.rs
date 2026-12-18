//! Point-in-time macOS accounting. Never sample in the supervisor.
use crate::*;
use std::collections::BTreeSet;

fn usage(pid: i32) -> Option<libc::rusage_info_v2> {
    unsafe {
        let mut info = std::mem::zeroed::<libc::rusage_info_v2>();
        let rc = libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            (&mut info as *mut libc::rusage_info_v2).cast(),
        );
        (rc == 0).then_some(info)
    }
}

pub fn footprint(pid: i32) -> u64 {
    usage(pid).map_or(0, |info| info.ri_phys_footprint)
}

#[derive(Default)]
struct Snapshot {
    seen: BTreeSet<i32>,
    cpu: BTreeMap<i32, (Identity, u64)>,
}

#[derive(Default)]
struct Usage {
    processes: usize,
    bytes: u64,
    ticks: u64,
    delta: u64,
}

impl Usage {
    fn add(&mut self, other: &Self) {
        self.processes += other.processes;
        self.bytes += other.bytes;
        self.ticks += other.ticks;
        self.delta += other.delta;
    }

    fn view(&self, ms_per_tick: f64, elapsed: Option<Duration>) -> Value {
        let mut v = json!({"processes":self.processes,"memory_bytes":self.bytes,
            "cpu_ms": (self.ticks as f64 * ms_per_tick * 100.0).round()/100.0});
        if let Some(duration) = elapsed {
            let percent = self.delta as f64 * ms_per_tick / (duration.as_secs_f64() * 10.0);
            v["cpu_percent"] = json!((percent * 1000.0).round() / 1000.0);
        }
        v
    }
}

impl Snapshot {
    fn collect(&mut self, root: Identity, children: bool, totals: &mut Usage, before: &Snapshot) {
        let mut stack = vec![root];
        while let Some(p) = stack.pop() {
            if !self.seen.insert(p.pid) {
                continue;
            }
            let Some(info) = usage(p.pid).filter(|_| p.alive()) else {
                continue;
            };
            let ticks = info.ri_user_time + info.ri_system_time;
            self.cpu.insert(p.pid, (p, ticks));
            totals.processes += 1;
            totals.bytes += info.ri_phys_footprint;
            totals.ticks += ticks;
            if let Some((id, old)) = before.cpu.get(&p.pid)
                && *id == p
            {
                totals.delta += ticks.saturating_sub(*old);
            }
            if children {
                let mut ids = vec![0i32; 16];
                loop {
                    let n = unsafe {
                        libc::proc_listchildpids(
                            p.pid,
                            ids.as_mut_ptr().cast(),
                            std::mem::size_of_val(ids.as_slice()) as i32,
                        )
                    };
                    if n < ids.len() as i32 || ids.len() >= 65536 {
                        break;
                    }
                    ids.resize(ids.len() * 2, 0);
                }
                stack.extend(
                    ids.into_iter()
                        .filter(|&pid| pid > 1)
                        .filter_map(Identity::get),
                );
            }
        }
    }

    fn directory(&mut self, d: &Path, result: &mut Usage, before: &Snapshot) {
        let mut files = units(d).unwrap_or_default();
        if d.join("task.job").is_file() {
            files.push(d.join("task.job"));
        }
        for file in files {
            if let Some(id) = identity(&file) {
                self.collect(id, true, result, before);
            }
        }
    }
}

#[allow(deprecated)] // libc still exposes the system Mach ABI on macOS.
fn ms_per_tick() -> Result<f64> {
    let mut timebase = libc::mach_timebase_info { numer: 0, denom: 0 };
    ensure!(
        unsafe { libc::mach_timebase_info(&mut timebase) } == 0 && timebase.denom > 0,
        "Invalid system clock"
    );
    Ok(timebase.numer as f64 / timebase.denom as f64 / 1e6)
}

pub fn report(
    store: &Store,
    filter: Option<&str>,
    project: Option<&Path>,
    sample_ms: Option<u64>,
) -> Result<Value> {
    let scale = ms_per_tick()?;
    let global = filter.is_none() && project.is_none();
    let mut before = Snapshot::default();
    let mut start = None;
    loop {
        let mut current = Snapshot::default();
        let mut total = Usage::default();
        let mut sessions = Vec::new();
        let mut active = 0;
        let mut suspended = 0;
        let elapsed = start.as_ref().map(Instant::elapsed);
        for (id, status, root) in store.rows()? {
            if filter.is_some_and(|s| s != id) || project.is_some_and(|p| p != root) {
                continue;
            }
            let dir = store.dir(&id);
            let mut used = Usage::default();
            current.directory(&dir, &mut used, &before);
            let asleep = dir.join("php.asleep").exists();
            suspended += usize::from(asleep);
            let grouped = dir.join("php.group").exists();
            active += usize::from(used.processes > 0 || (grouped && !asleep));
            total.add(&used);
            let mut item = json!({"root":root,"id":id,"status":status,"idle_seconds":state::idle(&dir),
                "usage":used.view(scale, elapsed)});
            if dir.join("php.unit").exists() {
                item["php_suspended"] = json!(asleep);
                item["php_shared"] = json!(grouped);
                if !asleep {
                    item["php_workers_limit"] =
                        read_json(&dir.join("workers.json")).unwrap_or_default();
                }
            }
            sessions.push(item);
        }
        let mut shared = Usage::default();
        if global {
            if let Some(watcher) = identity(&store.home.join("watcher.pid")) {
                // A woken pool can be a child of the watcher. Count it with its site.
                current.collect(watcher, false, &mut shared, &before);
            }
            current.directory(&store.home.join("gateway"), &mut shared, &before);
            for group in fs::read_dir(store.home.join("php-groups"))? {
                current.directory(&group?.path(), &mut shared, &before);
            }
            for pool in fs::read_dir(store.home.join("pools"))? {
                current.directory(&pool?.path(), &mut shared, &before);
            }
            total.add(&shared);
        }
        if let Some(ms) = sample_ms
            && start.is_none()
        {
            before = current;
            start = Some(Instant::now());
            pause(ms);
            continue;
        }
        let mut report = json!({"sessions":sessions,"active":active,"php_suspended":suspended,
            "memory_pressure":state::pressure(),"total":total.view(scale,elapsed)});
        if global {
            report["gateway_running"] = json!(
                identity(&store.home.join("gateway/gateway.unit")).is_some_and(|p| p.alive())
            );
            report["shared"] = shared.view(scale, elapsed);
        }
        if let Some(duration) = elapsed {
            report["sample_ms"] = json!(duration.as_millis());
        }
        return Ok(report);
    }
}
