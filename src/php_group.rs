//! Opt-in FPM sharing. Freeze membership for a master's entire lifetime so
//! starting another project never reloads a running application.
use crate::*;

const MEMBERS: usize = 3;

struct Candidate {
    dir: PathBuf,
    session: Session,
    unit: Unit,
    ini: String,
    scan: String,
}

impl Candidate {
    fn load(dir: &Path) -> Option<Self> {
        let session: Session = read_json(&dir.join("session.json")).ok()?;
        session.spec.web.as_ref()?.pool_group.as_ref()?;
        let unit: Unit = read_json(&dir.join("php.unit")).ok()?;
        if session.spec.env.contains_key("PHPRC")
            || session.spec.env.contains_key("PHP_INI_SCAN_DIR")
            || dir.join("ini").exists()
            || unit
                .env
                .keys()
                .any(|k| k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            || session
                .root
                .to_string_lossy()
                .contains(['"', '\n', '\r', '$', '\\', ';'])
        {
            return None;
        }
        Some(Self {
            dir: dir.into(),
            ini: fs::read_to_string(unit.env.get("PHPRC")?).ok()?,
            scan: fs::read_to_string(dir.join("fpm-ini/esfumo.ini")).ok()?,
            session,
            unit,
        })
    }

    fn compatible(&self, other: &Self) -> bool {
        self.session.owner == other.session.owner
            && self.session.spec.web.as_ref().unwrap().pool_group
                == other.session.spec.web.as_ref().unwrap().pool_group
            && self.unit.argv[0] == other.unit.argv[0]
            && self.ini == other.ini
            && self.scan == other.scan
            && self.unit.env.get("DYLD_LIBRARY_PATH") == other.unit.env.get("DYLD_LIBRARY_PATH")
    }
}

fn group(home: &Path, dir: &Path) -> Option<PathBuf> {
    let id: String = read_json(&dir.join("php.group")).ok()?;
    (id.starts_with("grp_") && spec::name_ok(&id)).then(|| home.join("php-groups").join(id))
}

fn members(home: &Path, g: &Path) -> Result<Vec<PathBuf>> {
    let ids: Vec<String> = read_json(&g.join("members"))?;
    Ok(ids
        .into_iter()
        .filter(|id| spec::name_ok(id))
        .map(|id| home.join("sessions").join(id))
        .filter(|dir| group(home, dir).as_deref() == Some(g))
        .collect())
}

fn clear(home: &Path, g: &Path) -> Result<()> {
    for dir in members(home, g)? {
        File::create(dir.join("php.asleep"))?;
        fs::remove_file(dir.join("php.group"))?;
    }
    stop_all(g)?;
    fs::remove_dir_all(g)?;
    Ok(())
}

fn build(home: &Path, g: &Path, sites: &[Candidate]) -> Result<()> {
    let first = &sites[0];
    fs::create_dir(g.join("scan"))?;
    fs::write(g.join("php.ini"), &first.ini)?;
    fs::write(g.join("scan/esfumo.ini"), &first.scan)?;
    let mut vars = Vars::from([
        ("MallocSpaceEfficient".into(), "1".into()),
        ("PHPRC".into(), strpath(&g.join("php.ini"))),
        ("PHP_INI_SCAN_DIR".into(), strpath(&g.join("scan"))),
        (
            "DYLD_LIBRARY_PATH".into(),
            first.unit.env["DYLD_LIBRARY_PATH"].clone(),
        ),
    ]);
    let mut config = format!(
        "[global]\ndaemonize = no\nerror_log = {}/php.log\n",
        g.display()
    );
    for (i, c) in sites.iter().enumerate() {
        profile::configure(home, &c.dir, &c.session)?;
        let text = fs::read_to_string(c.dir.join("fpm.conf"))?;
        let (_, pool) = text
            .split_once("[esfumo]\n")
            .context("Missing pool configuration")?;
        config += &format!(
            "[{}]\nchdir = \"{}\"\n{}",
            c.session.id,
            c.session.root.display(),
            pool.replace("clear_env = no", "clear_env = yes")
        );
        // Expand through FPM's environment syntax. Never put secrets, quotes
        // or other project values in the parsed configuration.
        for (key, value) in &c.unit.env {
            let internal = format!("EF{i}_{key}");
            config += &format!("env[{key}] = ${internal}\n");
            vars.insert(internal, value.clone());
        }
    }
    let path = g.join("fpm.conf");
    fs::write(&path, config)?;
    let unit = Unit::new(
        g,
        &vars,
        vec![
            first.unit.argv[0].clone(),
            "-y".into(),
            strpath(&path),
            "-F".into(),
        ],
    );
    let pid = unit.launch(g, "php")?;
    // Groups are rebuilt on demand. The supervisor only needs a PID marker.
    atomic(&g.join("php.unit"), &Unit::new(g, &Vars::new(), unit.argv))?;
    ready(pid, || {
        sites.iter().all(|c| c.dir.join("php.sock").exists())
    })
}

pub fn start(home: &Path, dir: &Path) -> Result<bool> {
    let Some(first) = Candidate::load(dir) else {
        return Ok(false);
    };
    let _guard = lock(home, "php-groups")?;
    if let Some(g) = group(home, dir) {
        if identity(&g.join("php.unit")).is_some_and(|p| p.alive()) && dir.join("php.sock").exists()
        {
            File::create(dir.join("touch"))?;
            return Ok(true);
        }
        clear(home, &g)?;
    }
    let mut sites = vec![first];
    for entry in fs::read_dir(home.join("sessions"))? {
        let path = entry?.path();
        if path == dir
            || !path.join("php.asleep").exists()
            || path.join("php.group").exists()
            || path.join("php.private").exists()
            || identity(&path.join("php.unit")).is_some_and(|p| p.alive())
            || !path.join("bound").exists()
        {
            continue;
        }
        if let Some(peer) = Candidate::load(&path)
            && sites[0].compatible(&peer)
        {
            sites.push(peer);
            if sites.len() == MEMBERS {
                break;
            }
        }
    }
    if sites.len() == 1 {
        File::create(dir.join("php.private"))?;
        return Ok(false);
    }
    let id = format!("grp_{}", &token()[..12]);
    let g = home.join("php-groups").join(&id);
    fs::create_dir(&g)?;
    atomic(
        &g.join("members"),
        &sites.iter().map(|c| &c.session.id).collect::<Vec<_>>(),
    )?;
    let result = (|| -> Result<()> {
        for c in &sites {
            atomic(&c.dir.join("php.group"), &id)?;
            if c.dir.join("php.sock").exists() {
                fs::remove_file(c.dir.join("php.sock"))?;
            }
        }
        build(home, &g, &sites)?;
        File::create(dir.join("touch"))?;
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("FPM sharing unavailable, using private pool: {e:#}");
        clear(home, &g)?;
        File::create(dir.join("php.private"))?;
        return Ok(false);
    }
    Ok(true)
}

pub fn park(home: &Path, dir: &Path, delay: u64, wait: &mut monitor::Wait) -> Result<()> {
    let _guard = lock(home, "php-groups")?;
    let busy = group(home, dir)
        .and_then(|g| identity(&g.join("php.unit")))
        .is_some_and(|p| p.alive() && wake::has_children(p));
    if busy || state::idle(dir) < delay {
        wait.within(1);
        return Ok(());
    }
    File::create(dir.join("php.asleep"))?;
    Ok(())
}

pub fn detach(home: &Path, dir: &Path) -> Result<()> {
    let _guard = lock(home, "php-groups")?;
    if let Some(g) = group(home, dir) {
        fs::remove_file(dir.join("php.group"))?;
        if members(home, &g)?.is_empty() {
            clear(home, &g)?;
        }
    }
    if dir.join("bound").exists() {
        fs::remove_file(dir.join("bound"))?;
    }
    Ok(())
}

pub fn collect(home: &Path, wait: &mut monitor::Wait) -> Result<()> {
    let _guard = lock(home, "php-groups")?;
    for entry in fs::read_dir(home.join("php-groups"))? {
        let entry = entry?;
        let g = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("grp_") || !g.join("members").is_file()
        {
            continue;
        }
        let Some(pid) = identity(&g.join("php.unit")).filter(|p| p.alive()) else {
            clear(home, &g)?;
            continue;
        };
        let dirs = members(home, &g)?;
        if dirs.iter().all(|d| d.join("php.asleep").exists()) {
            if dirs.iter().all(|d| state::idle(d) > 0) && !wake::has_children(pid) {
                clear(home, &g)?;
                continue;
            }
            wait.within(1);
        }
        wait.processes(vec![pid]);
    }
    Ok(())
}
