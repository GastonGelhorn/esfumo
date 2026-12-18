//! PHP workers retire first. Park the empty master behind a private nginx
//! subrequest so even a POST after a long pause is delivered only once.
use crate::*;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};

const DEFAULT_DELAY: u64 = 12;
const MARKER: &str = "php.asleep";

fn socket(home: &Path) -> PathBuf {
    home.join("gateway/wake.sock")
}

pub fn nginx(home: &Path, dir: &Path, session: &Session) -> Result<String> {
    if session.spec.web.as_ref().and_then(|w| w.suspend_after) == Some(0) {
        return Ok(String::new());
    }
    let marker = strpath(&dir.join(MARKER));
    let path = strpath(&socket(home));
    ensure!(
        !path.contains(':'),
        "INVALID_PATH: Colon in activation socket path"
    );
    Ok(format!(
        r#"
location = /_esfumo_wake {{
    internal;
    access_log off;
    if (!-f "{marker}") {{ return 204; }}
    proxy_method GET;
    proxy_pass_request_body off;
    proxy_pass_request_headers off;
    proxy_set_header Content-Length "";
    proxy_set_header Connection close;
    proxy_pass "http://unix:{path}:/{}";
}}
"#,
        session.id
    ))
}

pub fn prepare(home: &Path, dir: &Path, php: &Unit) -> Result<()> {
    let path = socket(home);
    ensure!(
        path.as_os_str().len() < 104,
        "INVALID_PATH: Shorten ESFUMO_HOME for Unix sockets"
    );
    for _ in 0..200 {
        if path.exists() && identity(&home.join("watcher.pid")).is_some_and(|p| p.alive()) {
            File::create(dir.join(MARKER))?;
            return atomic(&dir.join("php.unit"), php);
        }
        pause(5);
    }
    bail!("START_TIMEOUT: PHP activation socket unavailable")
}

pub fn start(home: &Path) -> Result<()> {
    let path = socket(home);
    if path.as_os_str().len() >= 104 {
        return Ok(());
    }
    if path.exists() {
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(path)?;
    let home = home.to_owned();
    // A cold session must not block requests for other projects. The runtime
    // starts blocking threads on demand and retires them after a quiet spell.
    let workers = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(10)
        .thread_keep_alive(Duration::from_secs(3))
        .build()?;
    std::thread::Builder::new()
        .name("php-wake".into())
        .spawn(move || {
            for incoming in listener.incoming() {
                match incoming {
                    Ok(mut stream) => {
                        let home = home.clone();
                        workers.spawn_blocking(move || {
                            let status = match handle(&home, &mut stream) {
                                Ok(()) => "204 No Content",
                                Err(e) => {
                                    eprintln!("PHP activation failed: {e:#}");
                                    "503 Unavailable"
                                }
                            };
                            let _ = write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
                        });
                    }
                    Err(e) => {
                        eprintln!("Activation socket: {e}");
                        pause(200);
                    }
                }
            }
        })?;
    Ok(())
}

pub fn guard(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("wake.lock"))?;
    file.lock()?;
    Ok(file)
}

fn handle(home: &Path, stream: &mut UnixStream) -> Result<()> {
    use std::io::Read;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut request = BufReader::new(stream.take(4096));
    let mut line = String::new();
    request.read_line(&mut line)?;
    let id = line
        .strip_prefix("GET /")
        .and_then(|s| s.split_once(' '))
        .map(|(id, _)| id)
        .filter(|s| s.starts_with("ef_") && spec::name_ok(s))
        .context("Invalid wake request")?;
    let mut header = String::new();
    loop {
        header.clear();
        ensure!(
            request.read_line(&mut header)? > 0,
            "Incomplete wake request"
        );
        if header == "\r\n" {
            break;
        }
    }
    let dir = home.join("sessions").join(id);
    let _guard = guard(&dir)?;
    let marker = dir.join(MARKER);
    if !marker.exists() {
        return Ok(());
    }
    let path = dir.join("php.unit");
    let sock = dir.join("php.sock");
    if php_group::start(home, &dir)? {
        File::create(dir.join("touch"))?;
        fs::remove_file(marker)?;
        monitor::notify(home);
        return Ok(());
    }
    if !identity(&path).is_some_and(|p| p.alive()) {
        if sock.exists() {
            fs::remove_file(&sock)?;
        }
        let unit: Unit = read_json(&path)?;
        let session = read_json(&dir.join("session.json"))?;
        profile::configure(home, &dir, &session)?;
        unit.launch(&dir, "php")?;
    }
    let pid = identity(&path).context("PROCESS_FAILED: Missing PHP identity")?;
    ready(pid, || sock.exists())?;
    File::create(dir.join("touch"))?;
    fs::remove_file(marker)?;
    if dir.join("php.private").exists() {
        fs::remove_file(dir.join("php.private"))?;
    }
    monitor::notify(home);
    Ok(())
}

pub fn suspend(
    home: &Path,
    dir: &Path,
    session: &Session,
    idle: u64,
    wait: &mut monitor::Wait,
) -> Result<()> {
    let Some(web) = session.spec.web.as_ref().filter(|w| w.kind == "php-fpm") else {
        return Ok(());
    };
    let mut delay = web.suspend_after.unwrap_or(DEFAULT_DELAY);
    if web.suspend_after.is_none() && state::pressure() >= 2 {
        delay = 3;
    }
    if delay == 0 || !dir.join("fpm-ini").is_dir() || dir.join(MARKER).exists() {
        return Ok(());
    }
    if idle < delay {
        wait.within(delay - idle);
        return Ok(());
    }
    let _guard = guard(dir)?;
    if dir.join("php.group").exists() {
        return php_group::park(home, dir, delay, wait);
    }
    let Some(pid) = identity(&dir.join("php.unit")).filter(|p| p.alive()) else {
        return Ok(());
    };
    if has_children(pid) || state::idle(dir) < delay {
        wait.within(2);
        return Ok(());
    }
    let marker = dir.join(MARKER);
    File::create(&marker)?;
    // Let requests that already passed the subrequest reach the FPM socket.
    pause(5);
    if has_children(pid)
        || state::idle(dir) < delay
        || !pid.alive()
        || unsafe { libc::kill(pid.pid, libc::SIGQUIT) } != 0
    {
        fs::remove_file(marker)?;
        wait.within(2);
        return Ok(());
    }
    for _ in 0..50 {
        if !pid.alive() {
            unsafe {
                libc::waitpid(pid.pid, std::ptr::null_mut(), libc::WNOHANG);
            }
            // The private OPcache can be removed only after FPM has exited.
            // A new one is created under the same activation lock on demand.
            if web.opcache_file_only == Some(true)
                && let Err(e) = fs::remove_dir_all(dir.join("opcache"))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("OPcache cleanup: {e}");
            }
            return Ok(());
        }
        pause(10);
    }
    fs::remove_file(marker)?;
    wait.within(1);
    Ok(())
}

pub fn has_children(pid: Identity) -> bool {
    let mut child = 0i32;
    unsafe { libc::proc_listchildpids(pid.pid, (&mut child as *mut i32).cast(), 4) != 0 }
}
