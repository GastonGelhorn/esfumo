use crate::*;
use rusqlite::{Connection, OptionalExtension, params};

pub struct Store {
    pub home: PathBuf,
    db: Connection,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub root: PathBuf,
    pub owner: String,
    #[serde(default)]
    pub owner_process: Option<Identity>,
    pub spec: Spec,
    pub versions: Vars,
    pub env: Vars,
    pub url: Option<String>,
    pub ports: BTreeMap<String, u16>,
    pub transient: bool,
    pub created: u64,
}
impl Session {
    pub fn view(&self, status: &str) -> Value {
        json!({"id":self.id,"root":self.root,"profile":profile::name(&self.spec,&self.root),"status":status,"url":self.url,"ports":self.ports,
            "runtime":self.versions,"services":self.spec.services.keys().collect::<Vec<_>>(),
            "backend":self.spec.backend,"restricted":self.spec.restricted,"idle_timeout":self.spec.idle_timeout,"created_at":self.created})
    }
}
impl Store {
    // Metadata queries shouldn't queue behind another CLI initializing a
    // checkout. The WAL reader sees a consistent committed snapshot.
    pub fn reader(home: &Path) -> Result<Option<Self>> {
        let path = home.join("state.sqlite");
        if !path.try_exists()? {
            return Ok(None);
        }
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_secs(8))?;
        // The first writer may still be creating the store.
        if !db.table_exists(None, "sessions")? {
            return Ok(None);
        }
        Ok(Some(Self {
            home: home.to_owned(),
            db,
        }))
    }

    pub fn open(home: PathBuf) -> Result<Self> {
        for d in [
            "locks",
            "cache",
            "logs",
            "gateway",
            "php-groups",
            "runtimes",
            "recipes",
            "templates",
            "sessions",
            "pools",
        ] {
            fs::create_dir_all(home.join(d))?;
        }
        let _guard = lock(&home, "init")?;
        let db = Connection::open(home.join("state.sqlite"))?;
        db.busy_timeout(Duration::from_secs(8))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, root TEXT NOT NULL UNIQUE, state TEXT NOT NULL);")?;
        Ok(Self { home, db })
    }
    pub fn rows(&self) -> Result<Vec<(String, String, PathBuf)>> {
        let mut stmt = self
            .db
            .prepare("SELECT id,state,root FROM sessions ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, PathBuf::from(r.get::<_, String>(2)?)))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub fn lookup(&self, root: &Path) -> Result<Option<(String, String)>> {
        Ok(self
            .db
            .query_row(
                "SELECT id,state FROM sessions WHERE root=?",
                [strpath(root)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }
    pub fn dir(&self, id: &str) -> PathBuf {
        self.home.join("sessions").join(id)
    }
    pub fn load(&self, id: &str) -> Result<Session> {
        ensure!(spec::name_ok(id), "INVALID_SESSION");
        read_json(&self.dir(id).join("session.json"))
    }
    pub fn activity(&self, id: &str) -> Result<()> {
        File::create(self.dir(id).join("touch"))?;
        Ok(())
    }
    pub fn status(&self, filter: Option<&str>) -> Result<Value> {
        let mut list = vec![];
        for (id, state, root) in self.rows()? {
            if filter.is_some_and(|f| f != id) {
                continue;
            }
            let d = self.dir(&id);
            let mut item = self.load(&id).map(|s| s.view(&state)).unwrap_or_else(|_| {
                let status = if state == "ready" {
                    "unreadable"
                } else {
                    &state
                };
                json!({"id":id,"root":root,"status":status})
            });
            if d.join("bind.error").is_file() {
                item["status"] = json!("port_busy");
                item["url"] = Value::Null;
            }
            item["idle_seconds"] = json!(idle(&d));
            if d.join("php.unit").exists() {
                item["php_shared"] = json!(d.join("php.group").exists());
                item["php_suspended"] = json!(d.join("php.asleep").exists());
            }
            let (mut processes, mut memory) = (0, 0u64);
            for p in units(&d).unwrap_or_default() {
                if let Some(i) = identity(&p).filter(|i| i.alive()) {
                    processes += 1;
                    memory += metrics::footprint(i.pid);
                }
            }
            item["supervised_processes"] = json!(processes);
            item["supervised_bytes"] = json!(memory);
            list.push(item);
        }
        Ok(json!({"sessions":list}))
    }
    pub fn recovery(&self) -> Result<Value> {
        let mut abandoned = 0;
        let mut orphan_groups = 0;
        let mut conflicts = 0;
        let mut unreadable = 0;
        let mut dirs = vec![self.home.join("gateway")];
        for (id, status, root) in self.rows()? {
            let d = self.dir(&id);
            unreadable += usize::from(status == "ready" && self.load(&id).is_err());
            if d.join("task.job").is_file() && try_lock(&self.home, &key(&root)).is_ok() {
                abandoned += 1;
            }
            conflicts += usize::from(d.join("bind.error").is_file());
            dirs.push(d);
        }
        for base in ["pools", "php-groups"] {
            for entry in fs::read_dir(self.home.join(base))? {
                let d = entry?;
                if d.file_type()?.is_dir() && (base != "pools" || d.path().join(".owned").is_file())
                {
                    dirs.push(d.path());
                }
            }
        }
        for dir in dirs {
            let mut paths = units(&dir).unwrap_or_default();
            if dir.join("task.job").is_file() {
                paths.push(dir.join("task.job"));
            }
            orphan_groups += paths
                .iter()
                .filter_map(|path| identity(path))
                .filter(|p| !p.alive() && p.group_live())
                .count();
        }
        Ok(
            json!({"abandoned_tasks":abandoned, "orphan_groups":orphan_groups, "port_conflicts":conflicts,"unreadable_sessions":unreadable}),
        )
    }
    pub fn create(&self, s: &mut Session) -> Result<()> {
        if search::enabled(&s.spec) {
            search::java_home()?;
        }
        if s.spec.backend == "container" {
            web::require_container()?;
        }
        self.db.execute(
            "INSERT INTO sessions VALUES(?,?,'preparing')",
            params![s.id, strpath(&s.root)],
        )?;
        let d = self.dir(&s.id);
        fs::create_dir(&d)?;
        atomic(&d.join("session.json"), s)?;
        self.watch()?;
        s.versions = runtime::prepare(&self.home, &s.spec)?;
        s.env = runtime::environment(&self.home, &d, &s.root, &s.versions)?;
        self.configure(s, &d)?;
        atomic(&d.join("session.json"), s)?;
        self.start(s, &d)?;
        self.activity(&s.id)?;
        monitor::notify(&self.home);
        self.db
            .execute("UPDATE sessions SET state='ready' WHERE id=?", [&s.id])?;
        Ok(())
    }
    fn configure(&self, s: &mut Session, d: &Path) -> Result<()> {
        let env = &mut s.env;
        if s.versions.contains_key("php") {
            for (k, v) in [
                ("APP_ENV", "local"),
                ("APP_DEBUG", "false"),
                ("DB_CONNECTION", "sqlite"),
                ("DB_URL", ""),
                ("DATABASE_URL", ""),
                ("DB_HOST", "127.0.0.1"),
                ("DB_PORT", "0"),
                ("DB_SOCKET", ""),
                ("DB_USERNAME", "esfumo"),
                ("DB_PASSWORD", ""),
                ("PROJECTION_DB_CONNECTION", ""),
                ("PROJECTION_DB_HOST", "127.0.0.1"),
                ("PROJECTION_DB_PORT", "0"),
                ("PROJECTION_DB_NAME", "esfumo"),
                ("PROJECTION_DB_USER", "esfumo"),
                ("PROJECTION_DB_PASSWORD", ""),
                ("CACHE_STORE", "array"),
                ("QUEUE_CONNECTION", "sync"),
                ("SESSION_DRIVER", "array"),
                ("MAIL_MAILER", "array"),
                ("FILESYSTEM_DISK", "local"),
                ("REDIS_HOST", "127.0.0.1"),
                ("REDIS_PORT", "0"),
                ("REDIS_URL", ""),
                ("DB_SSL", "false"),
                ("AWS_EC2_METADATA_DISABLED", "true"),
                ("LIVE_FEEDS_DISK", "local"),
                ("ARCHIVE_DISK", "local"),
                ("FRONTEND_INGEST_URL", ""),
                ("PROJECTION_MODE", "off"),
            ] {
                env.insert(k.into(), v.into());
            }
            env.insert("APP_KEY".into(), token());
            env.insert("APP_CONFIG_CACHE".into(), strpath(&d.join("config.php")));
            let db = d.join("testing.sqlite");
            File::create(&db)?;
            env.insert("DB_DATABASE".into(), strpath(&db));
        }
        for (name, svc) in &s.spec.services {
            if svc.kind != "elasticsearch" {
                db::attach(&self.home, d, svc, name, env)?;
            }
        }
        if s.versions.contains_key("wp-cli") && env.contains_key("DB_PORT") {
            env.insert("DB_HOST".into(), format!("127.0.0.1:{}", env["DB_PORT"]));
        }
        env.extend(s.spec.env.clone());
        env.insert("ESFUMO_SESSION".into(), s.id.clone());
        let mut reserved = Vec::new();
        let mut reserve = |port: u16| -> Result<u16> {
            let socket = std::net::TcpListener::bind(("127.0.0.1", port))
                .with_context(|| format!("PORT_BUSY: {port}"))?;
            let n = socket.local_addr()?.port();
            reserved.push(socket);
            Ok(n)
        };
        if search::enabled(&s.spec) {
            let port = reserve(0)?;
            s.ports.insert("elasticsearch".into(), port);
            search::configure(env, port);
        }
        if s.spec.web.is_some() {
            let url = format!("http://127.0.0.1:{}", reserve(0)?);
            for k in ["APP_URL", "SITE_URL", "FRONTEND_URL"] {
                env.entry(k.into()).or_insert_with(|| url.clone());
            }
            s.url = Some(url);
        }
        for (name, p) in &s.spec.processes {
            if let Some(n) = p.port {
                let n = reserve(n)?;
                env.insert(format!("{}_PORT", name.to_uppercase()), n.to_string());
                s.ports.insert(name.clone(), n);
            }
        }
        Ok(())
    }
    fn start(&self, s: &Session, d: &Path) -> Result<()> {
        let mut pending = vec![];
        if search::enabled(&s.spec) {
            search::start(&self.home, s, d)?;
        }
        for (name, p) in &s.spec.processes {
            let mut env = s.env.clone();
            let cwd = spec::inside(&s.root, p.cwd.as_deref().unwrap_or(Path::new(".")))?;
            let n = s.ports.get(name).copied();
            if let Some(n) = n {
                env.insert("PORT".into(), n.to_string());
            }
            for (k, v) in &p.env {
                env.insert(k.clone(), expand(v, &env));
            }
            let mut args = p
                .command
                .iter()
                .map(|a| expand(a, &env))
                .collect::<Vec<_>>();
            if s.spec.backend == "container" {
                (env, args) = web::docker(
                    &self.home,
                    s,
                    &cwd,
                    &env,
                    &args,
                    n,
                    &format!("{}_{name}", s.id),
                )?;
            }
            let unit = Unit::new(&cwd, &env, isolation::wrap(s, d, args)?);
            let id = unit.launch(d, &format!("proc-{name}"))?;
            pending.push((id, n, p.health.as_deref()));
        }
        for (id, n, health) in pending {
            if let Some(port) = n {
                ready(id, || probe(port, health))?
            } else {
                pause(30);
                ensure!(id.alive(), "PROCESS_FAILED: Worker exited");
            }
        }
        if let Some(url) = &s.url {
            web::serve(&self.home, d, s, url.rsplit_once(':').unwrap().1.parse()?)?;
        }
        Ok(())
    }
    pub fn remove(&self, id: &str) -> Result<usize> {
        let mut verified = 0;
        ensure!(spec::name_ok(id), "INVALID_SESSION");
        let d = self.dir(id);
        self.db
            .execute("UPDATE sessions SET state='stopping' WHERE id=?", [id])?;
        web::remove(&self.home, id)?;
        if d.is_dir() {
            let _wake = if d.join("php.unit").exists() {
                Some(wake::guard(&d)?)
            } else {
                None
            };
            php_group::detach(&self.home, &d)?;
            stop_all(&d)?;
            web::containers(&self.home, &d, id)?;
            verified = db::release(&self.home, &d)?;
            fs::remove_dir_all(&d)?;
        }
        self.db.execute("DELETE FROM sessions WHERE id=?", [id])?;
        Ok(verified)
    }
    pub fn sweep(&self, force: bool) -> Result<bool> {
        self.scheduled_sweep(force, &mut monitor::Wait::immediate())
    }
    fn scheduled_sweep(&self, force: bool, wait: &mut monitor::Wait) -> Result<bool> {
        let boot = boot_time();
        web::reap_containers(&self.home)?;
        for (id, _, root) in self.rows()? {
            let Ok(_lock) = try_lock(&self.home, &key(&root)) else {
                wait.within(1);
                continue;
            };
            let Some((current, state)) = self.lookup(&root)? else {
                continue;
            };
            if current != id {
                continue;
            }
            let d = self.dir(&id);
            if d.is_dir() {
                reap_task(&d)?;
            }
            let elapsed = idle(&d);
            let cleanup = match self.load(&id) {
                Ok(s) => {
                    if let Some(owner) = s.owner_process {
                        wait.processes(vec![owner]);
                    }
                    if s.transient
                        || matches!(root.try_exists(), Ok(false))
                        || s.owner_process.is_some_and(|owner| !owner.alive())
                        || s.created < boot
                        || matches!(state.as_str(), "preparing" | "stopping")
                        || elapsed >= s.spec.idle_timeout
                    {
                        true
                    } else {
                        wait.within(s.spec.idle_timeout - elapsed);
                        if state == "ready" {
                            wake::suspend(&self.home, &d, &s, elapsed, wait)?;
                        }
                        false
                    }
                }
                // A temporary read error or a newer recipe schema must not
                // discard a ready database. Partial creates are still rolled back.
                Err(_) => matches!(state.as_str(), "preparing" | "stopping") || !d.exists(),
            };
            if cleanup {
                self.remove(&id)?;
            } else if state == "ready" {
                match supervise(&d) {
                    Ok(pids) => wait.processes(pids),
                    Err(e) => {
                        self.db
                            .execute("UPDATE sessions SET state='failed' WHERE id=?", [id])?;
                        fs::write(d.join("failure.log"), format!("{e:#}"))?;
                    }
                }
            }
        }
        php_group::collect(&self.home, wait)?;
        let pools = db::collect(&self.home, force || pressure() >= 2)?;
        if pools {
            wait.within(1);
        }
        Ok(pools || !self.rows()?.is_empty())
    }
    pub fn watch(&self) -> Result<()> {
        let Ok(guard) = try_lock(&self.home, "watcher") else {
            return Ok(());
        };
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.home.join("logs/watcher.log"))?;
        // Pass the locked file through the otherwise unused stdin descriptor.
        // On macOS flock follows this open file description through exec, so
        // another cold start cannot spawn a duplicate while the child boots.
        background_command()?
            .arg("internal-watch")
            .current_dir(&self.home)
            .env("ESFUMO_HOME", &self.home)
            .env("MallocSpaceEfficient", "1")
            .stdin(guard)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()?;
        Ok(())
    }
    fn inherited_watcher_lock(&self) -> Result<File> {
        use std::os::{
            fd::{AsFd, AsRawFd},
            unix::fs::MetadataExt,
        };
        let guard = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        let got = guard.metadata()?;
        let expected = fs::metadata(self.home.join("locks/watcher"))?;
        ensure!(
            got.is_file() && got.dev() == expected.dev() && got.ino() == expected.ino(),
            "Invalid supervisor lock handoff"
        );
        guard.try_lock()?;
        let null = File::open("/dev/null")?;
        // Restore stdin before starting threads or invoking any other process.
        // The cloned descriptor is close-on-exec.
        ensure!(
            unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } == libc::STDIN_FILENO,
            "Cannot reset supervisor stdin"
        );
        Ok(guard)
    }
    pub fn monitor(&self, inherited: bool) -> Result<()> {
        unsafe {
            libc::setsid();
        }
        let guard = if inherited {
            self.inherited_watcher_lock()?
        } else if let Ok(guard) = try_lock(&self.home, "watcher") {
            guard
        } else {
            return Ok(());
        };
        wake::start(&self.home)?;
        atomic(&self.home.join("watcher.pid"), &Identity::me())?;
        let dbfile = self.home.join("state.sqlite");

        let mut gateway = gateway::Gateway::default();
        while dbfile.is_file() {
            unsafe { while libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) > 0 {} }
            let mut wait = monitor::Wait::new(&self.home)?;
            match self.scheduled_sweep(false, &mut wait) {
                Ok(false) => {
                    drop(guard);
                    if !self.rows()?.is_empty() {
                        self.watch()?;
                    }
                    break;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    pause(2000);
                    continue;
                }
                _ => (),
            }
            if let Err(err) = gateway.sync(self, &mut wait) {
                eprintln!("Gateway: {err:#}");
                wait.within(1);
            }
            wait.sleep();
        }
        Ok(())
    }
}
pub fn tail(dir: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut buffer = String::new();
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.extension().is_some_and(|v| v == "log") && !p.ends_with("activity.log") {
            let mut f = File::open(&p)?;
            let n = f.metadata()?.len();
            if n == 0 {
                continue;
            }
            f.seek(SeekFrom::Start(n.saturating_sub(8192)))?;
            let mut v = vec![];
            f.take(8192).read_to_end(&mut v)?;
            buffer += &format!(
                "{}\n{}\n",
                p.file_name().unwrap().to_string_lossy(),
                String::from_utf8_lossy(&v)
            );
        }
    }
    if let Ok(s) = read_json::<Session>(&dir.join("session.json")) {
        for (k, v) in s
            .env
            .into_iter()
            .chain(s.spec.processes.into_values().flat_map(|p| p.env))
        {
            if secret(&k) && !v.is_empty() {
                buffer = buffer.replace(&v, "***");
            }
        }
    }
    Ok(buffer)
}
pub fn secret(k: &str) -> bool {
    ["TOKEN", "PASSWORD", "SECRET", "KEY", "CREDENTIAL"]
        .iter()
        .any(|s| k.to_ascii_uppercase().contains(s))
}
fn expand(arg: &str, env: &Vars) -> String {
    if let Some(k) = arg.strip_prefix('$')
        && let Some(v) = env.get(k)
    {
        return v.clone();
    }
    env.iter().fold(arg.to_owned(), |s, (k, v)| {
        s.replace(&format!("${{{k}}}"), v)
    })
}
pub fn idle(dir: &Path) -> u64 {
    ["touch", "activity.log"]
        .iter()
        .filter_map(|n| {
            fs::metadata(dir.join(n))
                .ok()?
                .modified()
                .ok()?
                .elapsed()
                .ok()
        })
        .map(|t| t.as_secs())
        .min()
        .unwrap_or_default()
}
pub fn pressure() -> i32 {
    let mut level = 0i32;
    let mut size = std::mem::size_of_val(&level);
    unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&mut level as *mut i32).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        );
    }
    level
}
pub fn boot_time() -> u64 {
    unsafe {
        let mut boot = std::mem::zeroed::<libc::timeval>();
        let mut size = std::mem::size_of_val(&boot);
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&mut boot as *mut libc::timeval).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        );
        boot.tv_sec as u64
    }
}
