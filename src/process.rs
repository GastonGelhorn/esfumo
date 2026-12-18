use crate::*;
use std::os::unix::process::CommandExt;

// A caller launching several commands at once can pass us a sibling's pipe
// before setting close-on-exec. A long-lived writer would keep it open.
pub fn background_command() -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    let mut inherited = Vec::new();
    for entry in fs::read_dir("/dev/fd")? {
        if let Ok(fd) = entry?.file_name().to_string_lossy().parse::<i32>()
            && fd > libc::STDERR_FILENO
            && unsafe { libc::fcntl(fd, libc::F_GETFD) } == 0
        {
            inherited.push(fd);
        }
    }
    if !inherited.is_empty() {
        // Only change the child. Keep the normal spawn path when there are
        // no extra descriptors. The callback uses only async-signal-safe calls.
        unsafe {
            command.pre_exec(move || {
                for &fd in &inherited {
                    if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::EBADF) {
                            return Err(error);
                        }
                    }
                }
                Ok(())
            });
        }
    }
    Ok(command)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    pub pid: i32,
    start: u64,
    group: i32,
}
impl Identity {
    pub fn get(pid: i32) -> Option<Self> {
        unsafe {
            let mut info = std::mem::zeroed::<libc::proc_bsdinfo>();
            let size = std::mem::size_of_val(&info) as i32;
            if pid <= 1
                || libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                ) != size
                || info.pbi_status == libc::SZOMB
            {
                return None;
            }
            Some(Self {
                pid,
                start: info.pbi_start_tvsec * 1000000 + info.pbi_start_tvusec,
                group: info.pbi_pgid as i32,
            })
        }
    }
    pub fn me() -> Self {
        Self::get(std::process::id() as i32).unwrap()
    }
    pub fn alive(&self) -> bool {
        Self::get(self.pid) == Some(*self)
    }
    // A group created by setsid can outlive its leader. Never use an old
    // negative PID without checking the tracked leader or a surviving member.
    pub fn group_live(self) -> bool {
        if self.pid <= 1 || self.pid != self.group || self.start == 0 {
            return false;
        }
        if let Some(leader) = Self::get(self.pid) {
            return leader == self && unsafe { libc::getsid(self.pid) == self.pid };
        }
        if unsafe { libc::kill(-self.pid, 0) } != 0 || self.start / 1_000_000 < state::boot_time() {
            return false;
        }
        let mut members = [0i32; 32];
        let count = unsafe {
            libc::proc_listpgrppids(
                self.pid,
                members.as_mut_ptr().cast(),
                std::mem::size_of_val(&members) as i32,
            )
        };
        count > 0
            && members.into_iter().any(|pid| {
                pid > 1
                    && pid != self.pid
                    && Self::get(pid).is_some_and(|p| {
                        p.group == self.pid
                            && p.start >= self.start
                            && unsafe { libc::getsid(pid) == self.pid }
                    })
            })
            && Self::get(self.pid).is_none()
    }

    pub fn stop(self) -> Result<()> {
        ensure!(
            self.pid == self.group || !self.alive(),
            "Refusing to stop unrelated process"
        );
        for (signal, count) in [(libc::SIGTERM, 150), (libc::SIGKILL, 50)] {
            if !self.group_live() {
                return Ok(());
            }
            unsafe {
                libc::kill(-self.pid, signal);
            }
            for _ in 0..count {
                if !self.group_live() {
                    return Ok(());
                }
                // A worker left behind after the leader exited cannot complete
                // the leader's shutdown protocol. Give it a brief grace period.
                if signal == libc::SIGTERM && !self.alive() {
                    pause(100);
                    break;
                }
                pause(20);
            }
        }
        bail!("STOP_FAILED: PID {}", self.pid)
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Unit {
    pub argv: Vec<String>,
    pub env: Vars,
    pub cwd: PathBuf,
    pub restarts: Vec<u64>,
}
impl Unit {
    pub fn new(cwd: &Path, env: &Vars, argv: Vec<String>) -> Self {
        Self {
            argv,
            cwd: cwd.into(),
            env: env.clone(),
            restarts: vec![],
        }
    }
    pub fn launch(&self, dir: &Path, name: &str) -> Result<Identity> {
        let path = dir.join(format!("{name}.unit"));
        if let Some(previous) = identity(&path).filter(|p| !p.alive()) {
            previous.stop()?;
        }
        atomic(&path, self)?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{name}.log")))?;
        let mut child = background_command()?
            .arg("internal-exec")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        for _ in 0..200 {
            if let Some(id) = identity(&path)
                && id.pid == child.id() as i32
                && id.alive()
            {
                return Ok(id);
            }
            if child.try_wait()?.is_some() {
                break;
            }
            pause(5)
        }
        let _ = child.kill();
        let _ = child.wait();
        if let Some(id) = identity(&path).filter(|p| p.pid == child.id() as i32) {
            id.stop()?;
        }
        bail!("PROCESS_FAILED: {name} failed to start")
    }
}
pub fn exec(path: &Path) -> Result<()> {
    let unit: Unit = read_json(path)?;
    unsafe {
        ensure!(libc::setsid() >= 0, "Failed to detach process");
    }
    atomic(&path.with_extension("pid"), &Identity::me())?;
    Err(Command::new(&unit.argv[0])
        .args(&unit.argv[1..])
        .current_dir(unit.cwd)
        .env_clear()
        .envs(unit.env)
        .exec()
        .into())
}
pub fn identity(unit: &Path) -> Option<Identity> {
    read_json(&unit.with_extension("pid")).ok()
}
pub fn units(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "unit"))
        .collect())
}
pub fn reap_task(dir: &Path) -> Result<()> {
    let path = dir.join("task.job");
    if path.exists() {
        if let Some(id) = identity(&path) {
            id.stop()?;
        }
        fs::remove_file(path)?;
    }
    Ok(())
}
pub fn stop_all(dir: &Path) -> Result<()> {
    reap_task(dir)?;
    for p in units(dir)? {
        if let Some(id) = identity(&p) {
            id.stop()?;
        }
        fs::remove_file(p)?;
    }
    Ok(())
}
pub fn supervise(dir: &Path) -> Result<Vec<Identity>> {
    let mut running = vec![];
    for p in units(dir)? {
        if p.ends_with("php.unit")
            && (dir.join("php.asleep").exists() || dir.join("php.group").exists())
        {
            continue;
        }
        if let Some(id) = identity(&p).filter(|i| i.alive()) {
            running.push(id);
            continue;
        }
        let mut u: Unit = read_json(&p)?;
        u.restarts.retain(|t| now().saturating_sub(*t) < 60);
        ensure!(u.restarts.len() < 3, "RESTART_LIMIT: {}", p.display());
        u.restarts.push(now());
        pause(25 << u.restarts.len());
        running.push(u.launch(dir, p.file_stem().unwrap().to_str().unwrap())?);
    }
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.extension().is_some_and(|e| e == "log") && fs::metadata(&p)?.len() > 2_097_152 {
            fs::copy(&p, p.with_extension("log.1"))?;
            File::create(&p)?;
        }
    }
    Ok(running)
}
pub fn port() -> Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}
pub fn ready(id: Identity, mut check: impl FnMut() -> bool) -> Result<()> {
    let start = Instant::now();
    let mut delay = 2;
    loop {
        ensure!(
            id.alive(),
            "PROCESS_FAILED: Process {} exited before readiness",
            id.pid
        );
        if check() {
            return Ok(());
        }
        ensure!(
            start.elapsed().as_secs() < 30,
            "START_TIMEOUT: Service did not become ready in 30 seconds"
        );
        pause(delay);
        delay = (delay * 2).min(25);
    }
}
pub fn probe(port: u16, health: Option<&str>) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect_timeout(
        &([127, 0, 0, 1], port).into(),
        Duration::from_millis(200),
    ) else {
        return false;
    };
    if let Some(uri) = health {
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        if write!(
            s,
            "GET {uri} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .is_err()
        {
            return false;
        }
        let mut bytes = [0; 12];
        return s.read_exact(&mut bytes).is_ok() && matches!(bytes[9], b'2' | b'3');
    }
    true
}
pub fn checked(command: &mut Command) -> Result<()> {
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "COMMAND_FAILED: {}: {}",
        command.get_program().to_string_lossy(),
        String::from_utf8_lossy(&output.stderr)
            .chars()
            .take(500)
            .collect::<String>()
    );
    Ok(())
}
