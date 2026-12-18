//! Keep loopback listening sockets in the supervisor. A sleeping gateway
//! leaves connections queued in the kernel until nginx inherits the sockets.
use crate::*;
use std::net::TcpListener;
use std::os::{fd::AsRawFd, unix::process::CommandExt};

#[derive(Default)]
pub struct Gateway {
    sockets: BTreeMap<String, TcpListener>,
    running: Option<Identity>,
    command: Option<Unit>,
    started: Option<Instant>,
    recovered: bool,
}

impl Gateway {
    fn launch(&mut self, g: &Path) -> Result<()> {
        let unit = self.command.as_ref().context("Missing gateway command")?;
        let fds: Vec<_> = self.sockets.values().map(AsRawFd::as_raw_fd).collect();
        let inherited: String = fds.iter().map(|fd| format!("{fd};")).collect();
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(g.join("gateway.log"))?;
        let mut cmd = Command::new(&unit.argv[0]);
        cmd.args(&unit.argv[1..])
            .current_dir(g)
            .env_clear()
            .env("NGINX", inherited)
            .env("MallocSpaceEfficient", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        // Only the child about to exec nginx can inherit these descriptors.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for &fd in &fds {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let Some(pid) = Identity::get(child.id() as i32) else {
            let _ = child.kill();
            bail!("GATEWAY_FAILED: nginx exited at startup")
        };
        if let Err(e) =
            atomic(&g.join("gateway.pid"), &pid).and_then(|_| atomic(&g.join("gateway.unit"), unit))
        {
            let _ = pid.stop();
            return Err(e);
        }
        self.running = Some(pid);
        self.started = Some(Instant::now());
        Ok(())
    }

    fn retire(&mut self, g: &Path) -> Result<()> {
        if let Some(pid) = self.running.take()
            && pid.alive()
        {
            ensure!(
                unsafe { libc::kill(pid.pid, libc::SIGQUIT) } == 0 || !pid.alive(),
                "GATEWAY_FAILED: Cannot retire nginx"
            );
        }
        if g.join("gateway.unit").exists() {
            fs::remove_file(g.join("gateway.unit"))?;
        }
        Ok(())
    }

    pub fn sync(&mut self, store: &Store, wait: &mut monitor::Wait) -> Result<()> {
        let home = &store.home;
        let g = home.join("gateway");
        let _lock = lock(home, "gateway")?;
        if !self.recovered {
            // Recover from a supervisor crash, including an orphaned master.
            stop_all(&g)?;
            self.recovered = true;
        }
        let mut sites = BTreeMap::new();
        for entry in fs::read_dir(&g)? {
            let p = entry?.path();
            if p.extension().is_some_and(|s| s == "site") {
                let id = p.file_stem().unwrap().to_string_lossy().into_owned();
                sites.insert(id.clone(), store.dir(&id));
            }
        }
        let old_len = self.sockets.len();
        self.sockets.retain(|id, _| sites.contains_key(id));
        if self.sockets.len() != old_len {
            self.command = None;
        }
        // A port can be taken while the supervisor is down. Keep serving the
        // other sites and reload nginx only if the set of bound sockets changes.
        for (id, dir) in &sites {
            if self.sockets.contains_key(id) {
                continue;
            }
            let s = store.load(id)?;
            let addr = s
                .url
                .as_deref()
                .and_then(|u| u.strip_prefix("http://127.0.0.1:"))
                .context("Missing site port")?
                .parse::<u16>()?;
            let listener = match TcpListener::bind(("127.0.0.1", addr)) {
                Ok(listener) => listener,
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    let marker = dir.join("bind.error");
                    if !marker.exists() {
                        fs::write(marker, format!("Port {addr} in use"))?;
                    }
                    wait.within(1);
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            listener.set_nonblocking(true)?;
            self.sockets.insert(id.clone(), listener);
            self.command = None;
        }
        if self.sockets.is_empty() {
            self.retire(&g)?;
            return Ok(());
        }
        if self.command.is_none() {
            let first = self.sockets.keys().next().unwrap();
            let nginx = runtime::path(home, &store.load(first)?.versions, "nginx")?;
            let unit = web::gateway(home, &nginx, &self.sockets)?;
            self.retire(&g)?;
            let owner = Identity::me();
            for id in self.sockets.keys() {
                let dir = &sites[id];
                let bound = dir.join("bound");
                if read_json::<Identity>(&bound).ok() != Some(owner) {
                    atomic(&bound, &owner)?;
                }
                let error = dir.join("bind.error");
                if error.exists() {
                    fs::remove_file(error)?;
                }
            }
            self.command = Some(unit);
        }
        if self.running.is_some_and(|pid| !pid.alive()) {
            self.retire(&g)?;
            if self.started.is_some_and(|t| t.elapsed().as_millis() < 100) {
                wait.within(1);
                return Ok(());
            }
        }
        if let Some(pid) = self.running {
            let mut park = self
                .started
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(2));
            if !park {
                wait.within(2);
            }
            for dir in sites.values() {
                let idle = state::idle(dir);
                if idle < 10 {
                    wait.within(10 - idle);
                    park = false;
                }
                if dir.join("php.unit").exists() && !dir.join("php.asleep").exists()
                    || dir.join("proxy").exists()
                {
                    park = false;
                }
            }
            if !park {
                wait.processes(vec![pid]);
                return Ok(());
            }
            self.retire(&g)?;
        }
        for socket in self.sockets.values() {
            let fd = socket.as_raw_fd();
            let mut event = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut event, 1, 0) } > 0 {
                self.launch(&g)?;
                wait.processes(vec![self.running.unwrap()]);
                wait.within(2);
                return Ok(());
            }
            wait.readable(fd);
        }
        Ok(())
    }
}
