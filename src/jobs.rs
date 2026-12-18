//! Bound structured output while draining both pipes. Each job enters a new
//! POSIX session before exec, so cancellation can also reach its workers.
use crate::*;
use std::collections::VecDeque;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[derive(clap::Args)]
pub struct Options {
    /// Wall time for the child process, in seconds.
    #[arg(long,default_value_t=300,value_parser=clap::value_parser!(u64).range(1..=86400))]
    pub timeout: u64,
    /// Maximum captured bytes per stream. Plain terminal output streams directly.
    #[arg(long,default_value_t=32768,value_parser=clap::value_parser!(u64).range(1..=8388608))]
    pub max_output: u64,
    /// Permit a recognized destructive command on a reviewed non-production target.
    #[arg(long)]
    pub allow_destructive: bool,
    #[command(flatten)]
    pub queue: admission::Options,
}

#[derive(Clone, Copy)]
pub struct Capture {
    limit: usize,
    artisan: bool,
}

impl Capture {
    pub fn new(args: &[String], limit: usize) -> Self {
        let artisan = args.windows(2).any(|w| {
            Path::new(&w[0]).file_name().is_some_and(|p| p == "artisan") && w[1] == "test"
        });
        Self { limit, artisan }
    }
}

struct Captured {
    text: String,
    truncated: bool,
    tests: Option<Value>,
}

// Keep complete lines at both ends. One byte before the retained tail tells
// whether its first byte starts a line. Never expose a split secret or UTF-8.
fn capture(mut pipe: impl Read, options: Capture) -> std::io::Result<Captured> {
    let limit = options.limit;
    let prefix = limit / 3;
    let capacity = (limit - prefix + 1).max(if options.artisan { 4096 } else { 0 });
    let mut head = Vec::new();
    let mut tail = VecDeque::new();
    let mut total = 0usize;
    let mut buf = [0; 8192];
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n);
        let take = n.min(prefix - head.len());
        head.extend_from_slice(&buf[..take]);
        let chunk = &buf[take.max(n.saturating_sub(capacity))..n];
        let remove = (tail.len() + chunk.len()).saturating_sub(capacity);
        tail.drain(..remove);
        tail.extend(chunk);
    }
    let tail: &[u8] = tail.make_contiguous();
    let truncated = total > limit;
    let tests = if options.artisan {
        let end = &tail[tail.len().saturating_sub(4096)..];
        if end.len() == 4096 {
            artisan_summary(end)
        } else {
            // The ring has not wrapped. The recap may span the split.
            let mut last = head[head.len().saturating_sub(4096 - end.len())..].to_vec();
            last.extend_from_slice(end);
            artisan_summary(&last)
        }
    } else {
        None
    };
    if truncated {
        head.truncate(head.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
        let remaining = limit - head.len();
        let tail = &tail[tail.len().saturating_sub(remaining + 1)..];
        if let Some(i) = tail.iter().position(|b| *b == b'\n') {
            let suffix = &tail[i + 1..];
            if !head.is_empty() && !suffix.is_empty() && suffix.len() + 4 <= remaining {
                head.extend_from_slice(b"...\n");
            }
            head.extend_from_slice(suffix);
        }
    } else {
        head.extend_from_slice(tail);
    }
    Ok(Captured {
        text: String::from_utf8_lossy(&head).into_owned(),
        truncated,
        tests,
    })
}

// Collision prints a single recap on stdout. Parse only allowlisted numbers
// before applying the caller's display limit. The runner's exit remains final.
fn artisan_summary(bytes: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(bytes);
    let mut clean = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.next_if_eq(&'[').is_some() {
            chars.find(|v| ('@'..='~').contains(v));
        } else {
            clean.push(c);
        }
    }
    let recap = clean
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("Tests:"))?;
    let (categories, assertions) = recap.trim().split_once(" (")?;
    let (number, label) = assertions.split_once(' ')?;
    if !matches!(label, "assertions)" | "assertion)") {
        return None;
    }
    let mut result =
        json!({"passed":0,"failed":0,"skipped":0,"assertions":number.parse::<u64>().ok()?});
    let mut total = 0u64;
    for pair in categories.split(',') {
        let mut words = pair.split_whitespace();
        let n = words.next()?.parse::<u64>().ok()?;
        let key = match words.next()? {
            "warning" | "warnings" => "warnings",
            "notice" | "notices" => "notices",
            "todo" | "todos" => "todos",
            s @ ("passed" | "failed" | "skipped" | "incomplete" | "risky" | "deprecated"
            | "pending") => s,
            _ => return None,
        };
        if words.next().is_some() || n == 0 || result[key].as_u64().unwrap_or(0) != 0 {
            return None;
        }
        result[key] = json!(n);
        total = total.checked_add(n)?;
    }
    result["total"] = json!(total);
    Some(result)
}

fn drain(
    pipe: impl Read + Send + 'static,
    options: Capture,
) -> mpsc::Receiver<std::io::Result<Captured>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(capture(pipe, options));
    });
    rx
}

fn terminate(pid: i32) {
    // A leader can exit before the last member of its group.
    unsafe {
        if libc::getpgid(pid) == pid {
            libc::kill(-pid, libc::SIGTERM);
            pause(100);
            if libc::getpgid(pid) < 0 || libc::getpgid(pid) == pid {
                libc::kill(-pid, libc::SIGKILL);
            }
        } else if libc::getpgid(pid) > 0 {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

pub fn cancel(store: &Store, root: &Path, owner: &str, session: Option<&str>) -> Result<Value> {
    let (id, _) = store
        .lookup(root)?
        .context("SESSION_NOT_FOUND: No running task")?;
    let s = store.load(&id)?;
    ensure!(
        s.owner == owner && session.is_none_or(|x| x == id),
        "WORKSPACE_BUSY: Another agent owns this workspace"
    );
    let dir = store.dir(&id);
    let task = identity(&dir.join("task.job"))
        .filter(|p| p.alive())
        .context("TASK_NOT_FOUND: No running command")?;
    atomic(&dir.join("cancel.json"), &task)?;
    Ok(json!({"id":id,"cancellation_requested":true}))
}

pub fn execute(
    s: &Session,
    vars: &Vars,
    path: &Path,
    mut command: Command,
    timeout: u64,
    output: Option<Capture>,
) -> Result<(Value, i32)> {
    let cancelled = Arc::new(AtomicBool::new(false));
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&cancelled))?;
    }
    let started = Instant::now();
    if output.is_some() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = command.spawn()?;
    let pid = child.id() as i32;
    let streams = if let Some(options) = output {
        vec![
            drain(child.stdout.take().unwrap(), options),
            drain(
                child.stderr.take().unwrap(),
                Capture {
                    artisan: false,
                    ..options
                },
            ),
        ]
    } else {
        vec![]
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });
    let cancel = path.with_file_name("cancel.json");
    let mut owner_exited = None;
    let mut timed_out = false;
    let mut stopped = false;
    let status = loop {
        let left = Duration::from_secs(timeout).saturating_sub(started.elapsed());
        match rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok(status) => break status?,
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("TASK_FAILED: Lost child"),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
        timed_out = started.elapsed() >= Duration::from_secs(timeout);
        if owner_exited.is_none() && s.owner_process.is_some_and(|owner| !owner.alive()) {
            owner_exited = Some(Instant::now());
        }
        stopped = cancelled.load(Ordering::Relaxed)
            || owner_exited.is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
            || (cancel.exists()
                && read_json::<Identity>(&cancel).is_ok_and(|p| p.pid == pid && p.alive()));
        if timed_out || stopped {
            terminate(pid);
            break rx.recv()??;
        }
    };
    // A child can fork background jobs and return without closing its pipes.
    if let Some(leader) = identity(path).filter(|p| p.pid == pid) {
        leader.stop()?;
    }
    let code = if timed_out {
        124
    } else if stopped {
        130
    } else {
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
    };
    let Some(options) = output else {
        return Ok((Value::Null, code));
    };
    let mut result =
        json!({"id":s.id,"exit_code":code,"duration_ms":started.elapsed().as_millis()});
    for (name, rx) in ["stdout", "stderr"].into_iter().zip(streams) {
        let captured = rx
            .recv_timeout(Duration::from_secs(1))
            .context("TASK_FAILED: Output pipe stayed open")??;
        if let Some(tests) = captured.tests {
            result["tests"] = tests;
        }
        let mut text = agent::redact(&s.root, vars, captured.text);
        if captured.truncated || text.len() > options.limit {
            if text.len() > options.limit {
                let i = text.len() - options.limit;
                let offset = text.as_bytes()[i..]
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(text.len(), |n| i + n + 1);
                text.drain(..offset);
            }
            result["truncated"] = json!(true);
        }
        result[name] = json!(text);
    }
    if code != 0 {
        result["error"] = agent::diagnose(
            &format!(
                "{}\n{}",
                result["stdout"].as_str().unwrap(),
                result["stderr"].as_str().unwrap()
            ),
            timed_out,
            stopped,
        );
    }
    Ok((result, code))
}
