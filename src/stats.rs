//! Local workload accounting. Only the outer CLI writes, including for MCP
//! operations dispatched to a CLI child. No sampling or session-store queries.
use crate::*;
use std::collections::{BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;

const LIMIT: u64 = 512 * 1024;
const CURRENT: &str = "usage.jsonl";
const PREVIOUS: &str = "usage.previous.jsonl";

#[derive(clap::Args)]
pub struct Request {
    /// Select only this checkout (use -C to choose another).
    #[arg(long)]
    project: bool,
    /// Limit the retained history to this many rolling days.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    days: Option<u32>,
    /// Include the most recent matching events, newest first.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u16).range(..=100))]
    last: u16,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Environment,
    Project,
    Unknown,
}

fn diagnostic(code: &str) -> Failure {
    match code {
        "MANUAL_INSTALL"
        | "DEPENDENCY_MISS"
        | "LOCKFILE_REQUIRED"
        | "DEPENDENCIES_INCOMPLETE"
        | "MISSING_EXTENSION"
        | "RUNTIME_MISMATCH"
        | "RUNTIME_UNAVAILABLE"
        | "MISSING_VITE_ASSETS"
        | "COVERAGE_DRIVER_UNAVAILABLE"
        | "SEARCH_UNAVAILABLE"
        | "SERVICE_UNAVAILABLE"
        | "PORT_BUSY"
        | "LOW_DISK"
        | "CAPACITY_BUSY"
        | "WORKSPACE_BUSY"
        | "MEMORY_PRESSURE"
        | "CONTAINER_UNAVAILABLE"
        | "DOWNLOAD_FAILED"
        | "DATABASE_BUSY"
        | "INSTALL_FAILED"
        | "SESSION_NOT_FOUND"
        | "UNSAFE_DATABASE" => Failure::Environment,
        _ => Failure::Unknown,
    }
}

fn classify(value: &Value) -> Failure {
    if let Some(runners) = value["runners"].as_array() {
        let mut failures = runners.iter().filter(|r| r["exit_code"] != 0).map(classify);
        let first = failures.next().unwrap_or(Failure::Unknown);
        return if failures.all(|f| f == first) {
            first
        } else {
            Failure::Unknown
        };
    }
    let error = value["error"]["code"]
        .as_str()
        .or_else(|| value["issues"][0]["code"].as_str())
        .unwrap_or("");
    let failed = value["failed"].as_u64().unwrap_or(0) > 0
        || value["tests"]["failed"].as_u64().unwrap_or(0) > 0;
    if matches!(error, "TIMEOUT" | "CANCELLED")
        || (value["search_failures"].is_number() && value["search_failures"] != value["failed"])
    {
        Failure::Unknown
    } else if failed && error != "SEARCH_UNAVAILABLE" && error != "SERVICE_UNAVAILABLE" {
        Failure::Project
    } else {
        diagnostic(error)
    }
}

#[derive(Serialize, Deserialize)]
struct Event {
    at: u64,
    project: String,
    agent: String,
    command: String,
    exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_kind: Option<Failure>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    passed_with_warnings: bool,
    duration_ms: u64,
    cpu_us: u64,
    peak_rss_bytes: u64,
}

pub struct Recording {
    start: Instant,
    project: String,
    agent: &'static str,
    command: &'static str,
}

fn enabled() -> bool {
    !matches!(std::env::var("ESFUMO_STATS").as_deref(), Ok("0" | "off"))
}

fn client(cli: &Cli) -> &'static str {
    let has = |k| std::env::var_os(k).is_some_and(|s| !s.is_empty());
    match std::env::var("ESFUMO_CLIENT").as_deref() {
        Ok("claude") => "claude",
        Ok("codex") => "codex",
        Ok("local") => "local",
        _ if has("CLAUDECODE") || has("CLAUDE_SESSION_ID") || has("CLAUDE_CODE_SESSION_ID") => {
            "claude"
        }
        _ if has("CODEX_THREAD_ID") || has("CODEX_SESSION_ID") => "codex",
        _ if cli.agent.is_some() || has("ESFUMO_AGENT") => "custom",
        _ => "local",
    }
}

// Darwin reports ru_maxrss in bytes. Use the larger high-water mark,
// never the sum of peaks that may have occurred at different times.
fn resources() -> (u64, u64) {
    let mut cpu = 0;
    let mut peak = 0;
    for who in [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN] {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(who, &mut usage) } == 0 {
            for t in [usage.ru_utime, usage.ru_stime] {
                cpu += t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
            }
            peak = peak.max(usage.ru_maxrss as u64);
        }
    }
    (cpu, peak)
}

impl Recording {
    pub fn start(cli: &Cli, root: &Path, start: Instant) -> Option<Self> {
        let command = match &cli.cmd {
            Action::Up { .. } => "up",
            Action::Down => "down",
            Action::Check { .. } => "check",
            Action::Test(_) => "test",
            Action::Run { .. } => "run",
            Action::Prepare(options) if !options.check => "prepare",
            Action::Deps { .. } => "deps",
            Action::Cancel => "cancel",
            Action::Snapshot => "snapshot",
            Action::Restore { .. } => "restore",
            Action::Reset => "reset",
            _ => return None,
        };
        enabled().then(|| Self {
            start,
            project: key(root),
            agent: client(cli),
            command,
        })
    }

    pub fn finish(self, home: &Path, result: &Result<(Value, i32)>) -> Result<()> {
        if result
            .as_ref()
            .is_ok_and(|(v, _)| self.command == "down" && v["removed"] == false)
        {
            return Ok(());
        }
        let (cpu_us, peak_rss_bytes) = resources();
        let failure_kind = match result {
            Ok((_, 0)) => None,
            Ok((value, _)) => Some(classify(value)),
            Err(error) => {
                let message = error.to_string();
                Some(diagnostic(message.split(':').next().unwrap_or_default()))
            }
        };
        let event = Event {
            at: now(),
            project: self.project,
            agent: self.agent.into(),
            command: self.command.into(),
            exit_code: result.as_ref().map_or(1, |(_, code)| *code),
            failure_kind,
            passed_with_warnings: result.as_ref().is_ok_and(|(v, code)| {
                *code == 0
                    && (v["status"] == "passed_with_warnings"
                        || v["tests"]["warnings"].as_u64().unwrap_or(0) > 0)
            }),
            duration_ms: self.start.elapsed().as_millis() as u64,
            cpu_us,
            peak_rss_bytes,
        };
        append(home, &event)
    }
}

fn append(home: &Path, event: &Event) -> Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    // Keep contention bounded even if a reader stalls. Never delay a job
    // indefinitely for statistics or propagate a write failure to its caller.
    let deadline = Instant::now() + Duration::from_millis(10);
    let _guard = loop {
        match try_lock(home, "usage") {
            Ok(guard) => break guard,
            Err(_) if Instant::now() < deadline => pause(1),
            Err(err) => return Err(err),
        }
    };
    let path = home.join(CURRENT);
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(meta.is_file(), "Invalid usage file");
        if meta.len().saturating_add(line.len() as u64) > LIMIT {
            fs::rename(&path, home.join(PREVIOUS))?;
        }
    }
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?
        .write_all(&line)?;
    Ok(())
}

#[derive(Default, Serialize)]
struct Summary {
    calls: u64,
    failures: u64,
    environment_failures: u64,
    project_failures: u64,
    unclassified_failures: u64,
    passed_with_warnings: u64,
    duration_ms: u64,
    cpu_us: u64,
    peak_rss_bytes: u64,
}

impl Summary {
    fn add(&mut self, e: &Event) {
        self.calls += 1;
        self.passed_with_warnings += u64::from(e.passed_with_warnings);
        if e.exit_code != 0 {
            self.failures += 1;
            match e.failure_kind.unwrap_or(Failure::Unknown) {
                Failure::Environment => self.environment_failures += 1,
                Failure::Project => self.project_failures += 1,
                Failure::Unknown => self.unclassified_failures += 1,
            }
        }
        self.duration_ms = self.duration_ms.saturating_add(e.duration_ms);
        self.cpu_us = self.cpu_us.saturating_add(e.cpu_us);
        self.peak_rss_bytes = self.peak_rss_bytes.max(e.peak_rss_bytes);
    }
}

pub fn report(home: &Path, root: &Path, options: &Request) -> Result<Value> {
    let project = options.project.then(|| key(root));
    let since = options
        .days
        .map_or(0, |d| now().saturating_sub(u64::from(d) * 86400));
    let mut total = Summary::default();
    let mut agents = BTreeMap::<String, Summary>::new();
    let mut commands = BTreeMap::<String, Summary>::new();
    let mut projects = BTreeSet::new();
    let mut last = VecDeque::new();
    let mut skipped = 0;
    let mut files = vec![];
    if home.join("locks/usage").try_exists()? {
        let guard = File::open(home.join("locks/usage"))?;
        guard.lock_shared()?;
        for name in [PREVIOUS, CURRENT] {
            let path = home.join(name);
            if path.try_exists()? {
                let f = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(path)?;
                let meta = f.metadata()?;
                ensure!(meta.is_file() && meta.len() <= LIMIT, "Invalid usage file");
                files.push(f.take(meta.len()));
            }
        }
    }
    for file in files {
        for line in BufReader::new(file).split(b'\n') {
            let Ok(event) = serde_json::from_slice::<Event>(&line?) else {
                skipped += 1;
                continue;
            };
            if event.at < since || project.as_ref().is_some_and(|p| *p != event.project) {
                continue;
            }
            total.add(&event);
            projects.insert(event.project.clone());
            agents.entry(event.agent.clone()).or_default().add(&event);
            commands
                .entry(event.command.clone())
                .or_default()
                .add(&event);
            if options.last != 0 {
                last.push_front(event);
                last.truncate(usize::from(options.last));
            }
        }
    }
    Ok(
        json!({"recording":enabled(),"project":project,"projects":projects.len(),"total":total,
        "agents":agents,"commands":commands,"last":last,"skipped":skipped}),
    )
}

const OFFERED: &str = "feedback.offered";
const SUGGESTION_INTERVAL: u64 = 30 * 86_400;

#[derive(PartialEq)]
pub enum Offer {
    Invite,
    Suggest,
}

// Missing means never invited. An empty file suppresses future invitations.
// Only an explicit opt-in authorizes storing the last suggestion timestamp.
pub fn participate(home: &Path, join: bool) -> Result<()> {
    fs::create_dir_all(home.join("locks"))?;
    let _guard = lock(home, "feedback")?;
    let path = home.join(OFFERED);
    if join {
        atomic(&path, &now())?;
    } else {
        tempfile::NamedTempFile::new_in(home)?.persist(path)?;
    }
    Ok(())
}

fn next_offer(marker: &Path) -> Option<Offer> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(marker)
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Offer::Invite),
        result => result.ok()?,
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 20 {
        return None;
    }
    let last: u64 = serde_json::from_reader(file.take(21)).ok()?;
    (last > 0 && now().saturating_sub(last) >= SUGGESTION_INTERVAL).then_some(Offer::Suggest)
}

fn offers_enabled(cli: &Cli) -> bool {
    enabled()
        && matches!(client(cli), "codex" | "claude")
        && std::env::var_os("CI").is_none()
        && !matches!(std::env::var("ESFUMO_FEEDBACK").as_deref(), Ok("0" | "off"))
}

// Claim the question before showing it. A refusal or no answer needs no
// second call. A follow-up still needs a real task and a separate claim.
pub fn feedback_hint(home: &Path, cli: &Cli) -> Option<&'static str> {
    if !offers_enabled(cli) {
        return None;
    }
    let marker = home.join(OFFERED);
    match next_offer(&marker)? {
        Offer::Invite => {
            fs::create_dir_all(home).ok()?;
            File::create_new(marker).ok()?;
            Some("ask")
        }
        Offer::Suggest => Some("ready"),
    }
}

pub fn claim_invitation(home: &Path, root: &Path, cli: &Cli) -> Option<Offer> {
    if !offers_enabled(cli) {
        return None;
    }
    let agent = client(cli);
    let marker = home.join(OFFERED);
    let _guard = try_lock(home, "feedback").ok()?;
    let offer = next_offer(&marker)?;

    let options = Request {
        project: true,
        days: Some(1),
        last: 0,
    };
    let activity = report(home, root, &options).ok()?;
    if activity["agents"][agent]["calls"].as_u64().unwrap_or(0) == 0 {
        return None;
    }
    match offer {
        Offer::Invite => {
            File::create_new(marker).ok()?;
        }
        Offer::Suggest => atomic(&marker, &now()).ok()?,
    }
    Some(offer)
}
