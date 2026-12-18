mod admission;
mod agent;
mod db;
mod deps;
mod gateway;
mod isolation;
mod jobs;
mod mcp;
mod metrics;
mod monitor;
mod php_group;
mod prepare;
mod process;
mod profile;
mod runtime;
mod search;
mod snapshot;
mod spec;
mod state;
mod stats;
mod testing;
mod wake;
mod web;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use process::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spec::Spec;
use state::{Session, Store};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

type Vars = BTreeMap<String, String>;
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(long, short = 'C', global = true, default_value = ".")]
    dir: PathBuf,
    /// JSON recipe path or - for stdin
    #[arg(long, global = true)]
    spec: Option<String>,
    #[arg(long, global = true)]
    backend: Option<String>,
    #[arg(long, global = true)]
    session: Option<String>,
    #[arg(long, global = true)]
    agent: Option<String>,
    /// Require restricted native project processes with local managed services only.
    #[arg(long, global = true)]
    restricted: bool,
    /// Opt in to a disposable, restricted Elasticsearch OSS node (requires local JDK 21).
    #[arg(long, global = true, value_parser = ["6.8.2"])]
    elasticsearch: Option<String>,
    /// Lifetime without requests or commands, in seconds
    #[arg(long, global = true)]
    idle_timeout: Option<u64>,
    #[command(subcommand)]
    cmd: Action,
}
impl Cli {
    fn owner(&self) -> String {
        self.agent
            .clone()
            .or_else(|| {
                ["ESFUMO_AGENT", "CODEX_THREAD_ID", "CLAUDE_SESSION_ID"]
                    .into_iter()
                    .find_map(|k| std::env::var(k).ok())
            })
            .unwrap_or("local".into())
    }
}
#[derive(Subcommand)]
enum Action {
    /// Detect project metadata without running project code
    Inspect,
    /// Summarize the project without running its code or waking a service.
    Context {
        /// Include the one-time participation prompt for supported agents.
        #[arg(long)]
        invite: bool,
    },
    /// Run tests and return compact JUnit results.
    Test(testing::Request),
    /// Probe a local web session without returning its body.
    Check {
        #[arg(default_value = "/")]
        path: String,
    },
    /// Save a logical copy of the session's managed database.
    Snapshot,
    /// Replace the session database with its most recent checkpoint.
    Restore {
        /// Recover the private backup left by an interrupted server restore.
        #[arg(long)]
        rollback: bool,
    },
    /// Recreate the initial database contents in this session.
    Reset,
    /// Request cancellation of this agent's current task.
    Cancel,
    /// Summarize global task slots and current memory on demand.
    Capacity,
    /// Serve this trusted project over MCP on stdin/stdout
    Mcp,
    /// Resolve recipes and list runtime downloads
    Plan,
    /// Start or reuse a session
    Up {
        /// Release the session on exit of this long-lived agent process.
        #[arg(long)]
        owner_pid: Option<i32>,
    },
    /// Execute a task without an implicit web server
    Run {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        options: jobs::Options,
        #[arg(last = true, required = true)]
        args: Vec<String>,
    },
    /// Reuse trusted dependencies and check project requirements.
    Prepare(prepare::Request),
    /// Clone matching dependencies from the trusted main checkout or --from.
    Deps {
        #[arg(long)]
        from: Option<PathBuf>,
        #[arg(long)]
        manager: Option<deps::Manager>,
    },
    Status,
    /// Summarize recent local work without starting any services.
    Stats(stats::Request),
    /// Show the public issue destination. Never sends or saves feedback.
    Feedback {
        /// Check for an invitation or a follow-up after observing a concrete issue.
        #[arg(long, group = "feedback_action")]
        invite: bool,
        /// Opt in to occasional issue suggestions. Publishing still needs approval.
        #[arg(long, group = "feedback_action")]
        join: bool,
        /// Stop invitations and suggestions on this Mac.
        #[arg(long, group = "feedback_action")]
        leave: bool,
    },
    /// Inspect live process trees without renewing sessions.
    Metrics {
        /// Optional CPU sampling interval in milliseconds.
        #[arg(long, value_parser = clap::value_parser!(u64).range(10..=5000))]
        sample_ms: Option<u64>,
        /// Limit the report to this workspace and exclude shared resources.
        #[arg(long)]
        project: bool,
    },
    Logs,
    Down,
    Doctor,
    Gc,
    Schema,
    #[command(hide = true)]
    InternalExec {
        path: PathBuf,
    },
    #[command(hide = true)]
    InternalWatch,
    #[command(hide = true)]
    InternalRecover,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms))
}
fn strpath(p: &Path) -> String {
    p.to_string_lossy().into()
}
fn key(p: &Path) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(p.as_os_str().as_encoded_bytes()))[..16].into()
}
fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> Result<T> {
    let file = File::open(p).with_context(|| format!("Cannot read {}", p.display()))?;
    Ok(serde_json::from_reader(std::io::BufReader::new(file))?)
}
fn atomic<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    let f = tempfile::NamedTempFile::new_in(p.parent().unwrap())?;
    serde_json::to_writer(f.as_file(), v)?;
    f.persist(p)?;
    Ok(())
}
fn open_lock(h: &Path, k: &str) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .open(h.join("locks").join(k))?)
}
fn try_lock(h: &Path, k: &str) -> Result<File> {
    let f = open_lock(h, k)?;
    f.try_lock()
        .map_err(|_| anyhow::anyhow!("WORKSPACE_BUSY: Another operation is in progress"))?;
    Ok(f)
}
fn lock(h: &Path, k: &str) -> Result<File> {
    let f = open_lock(h, k)?;
    f.lock()?;
    Ok(f)
}
fn home() -> Result<PathBuf> {
    let h = std::env::var_os("ESFUMO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".esfumo"));
    ensure!(
        h.is_absolute() && h.parent().is_some(),
        "INVALID_HOME: Use an absolute private directory"
    );
    Ok(h)
}
fn task(
    store: &Store,
    s: &Session,
    args: &[String],
    json: bool,
    timeout: u64,
    max_output: u64,
) -> Result<(Value, i32)> {
    let d = store.dir(&s.id);
    let mut vars = s.env.clone();
    let mut cmd = args.to_vec();
    if s.root.join("artisan").is_file()
        && !s.spec.env.contains_key("APP_ENV")
        && (args
            .iter()
            .any(|a| a.ends_with("phpunit") || a.ends_with("/pest"))
            || args.windows(2).any(|a| a == ["artisan", "test"]))
    {
        vars.insert("APP_ENV".into(), "testing".into());
    }
    if s.spec.backend == "container" {
        (vars, cmd) = web::docker(
            &store.home,
            s,
            &s.root,
            &vars,
            &cmd,
            None,
            &format!("{}_{}", s.id, &token()[..8]),
        )?;
    }
    if s.spec.backend == "native" && !s.transient {
        let needed = match args[0].as_str() {
            "node" | "npx" | "npm" => "node",
            "pnpm" => "pnpm",
            "wp" => "wp-cli",
            "php" | "composer" => "php",
            "python" | "python3" | "pytest" | "uv" => "python",
            _ => "",
        };
        if !needed.is_empty() && !s.versions.contains_key(needed) {
            let mut add: Spec = serde_json::from_value(spec::detect(&s.root, Some(&args[0])))?;
            add.services.clear();
            add.web = None;
            add.runtime.retain(|name, _| !s.versions.contains_key(name));
            let mut versions = s.versions.clone();
            versions.extend(runtime::prepare(&store.home, &add)?);
            let extra = runtime::environment(&store.home, &d, &s.root, &versions)?;
            vars.extend(extra);
        }
    }
    let path = d.join("task.job");
    let cmd = isolation::wrap(s, &d, cmd)?;
    atomic(&path, &Unit::new(&s.root, &vars, cmd))?;
    let mut c = Command::new(std::env::current_exe()?);
    c.arg("internal-exec").arg(&path);
    monitor::notify(&store.home);
    let capture = json.then(|| jobs::Capture::new(args, max_output as usize));
    let result = jobs::execute(s, &vars, &path, c, timeout, capture);
    let _ = fs::remove_file(d.join("cancel.json"));
    fs::remove_file(path)?;
    result
}
fn execute(cli: Cli) -> Result<(Value, i32)> {
    let start = Instant::now();
    if let Action::InternalExec { path } = &cli.cmd {
        process::exec(path)?;
    }
    if matches!(cli.cmd, Action::Schema) {
        return Ok((
            json!({"spec":schemars::schema_for!(Spec),"runtimes":runtime::catalog()}),
            0,
        ));
    }
    let h = home()?;
    if matches!(cli.cmd, Action::InternalRecover) && !h.join("state.sqlite").is_file() {
        return Ok((Value::Null, 0));
    }
    let owner = cli.owner();
    let mut root = cli
        .dir
        .canonicalize()
        .context("INVALID_PATH: Project not found")?;
    ensure!(root.is_dir(), "INVALID_PATH: Not a directory");
    if let Action::Feedback {
        invite,
        join,
        leave,
    } = cli.cmd
    {
        ensure!(
            cli.session.is_none(),
            "INVALID_ARGUMENT: Select a worktree with -C"
        );
        if join || leave {
            stats::participate(&h, join)?;
            return Ok((json!({"participating":join}), 0));
        }
        let offer = if invite {
            stats::claim_invitation(&h, &root, &cli)
        } else {
            None
        };
        return Ok((
            json!({
                "invite":offer == Some(stats::Offer::Invite),
                "suggest":offer == Some(stats::Offer::Suggest),
                "repository":"GastonGelhorn/esfumo",
                "version_cli":env!("CARGO_PKG_VERSION"), "public":true,
                "requires_approval":true, "published":false
            }),
            0,
        ));
    }
    if let Action::Stats(options) = &cli.cmd {
        ensure!(
            cli.session.is_none(),
            "INVALID_ARGUMENT: Select a worktree with -C"
        );
        return Ok((stats::report(&h, &root, options)?, 0));
    }
    if matches!(cli.cmd, Action::Mcp) {
        mcp::serve(&cli, &root)?;
        return Ok((Value::Null, 0));
    }
    if matches!(cli.cmd, Action::Inspect) {
        return Ok((
            json!({"project":root,"recipe":h.join("recipes").join(format!("{}.json",key(&root))),"detected":spec::detect(&root,None)}),
            0,
        ));
    }
    if matches!(cli.cmd, Action::Plan) {
        let s = spec::resolve(&h, &root, &cli, None)?;
        let mut packages = vec![];
        for (k, v) in spec::packages(&s) {
            let pkg = runtime::select(&k, &v)?;
            packages
                .push(json!({"name":k,"version":pkg.version,"installed":pkg.path(&h).exists()}));
        }
        return Ok((
            json!({"project":root,"profile":profile::name(&s, &root),"packages":packages,"backend":s.backend,"restricted":s.restricted,"processes":s.processes.keys().collect::<Vec<_>>(),"services":s.services,"web":s.web,"idle_timeout":s.idle_timeout}),
            0,
        ));
    }
    if let Action::Context { invite } = cli.cmd {
        let mut context = agent::context(&h, &root, &cli, &owner)?;
        if invite && let Some(hint) = stats::feedback_hint(&h, &cli) {
            context["feedback"] = json!(hint);
        }
        return Ok((context, 0));
    }
    let store = Store::open(h.clone())?;
    match cli.cmd {
        Action::InternalWatch | Action::InternalRecover => {
            store.monitor(matches!(cli.cmd, Action::InternalWatch))?;
            return Ok((Value::Null, 0));
        }
        Action::Doctor => {
            return Ok((
                json!({"home":h,"recovery":store.recovery()?,"version_cli":env!("CARGO_PKG_VERSION"),"free_bytes":runtime::free(&h)?,"memory_pressure":state::pressure(),"orbstack":Path::new("/Applications/OrbStack.app").exists(),"container_available":web::container_available(),"pending_containers":fs::read_dir(h.join("pending-containers")).map(|d|d.count()).unwrap_or_default(),"installed":runtime::catalog().into_iter().filter(|p|p.path(&h).is_dir()).map(|p|format!("{}@{}",p.name,p.version)).collect::<Vec<_>>(),"watcher":try_lock(&h,"watcher").is_err()}),
                0,
            ));
        }
        Action::Status => return Ok((store.status(cli.session.as_deref())?, 0)),
        Action::Metrics { sample_ms, project } => {
            return Ok((
                metrics::report(
                    &store,
                    cli.session.as_deref(),
                    project.then_some(root.as_path()),
                    sample_ms,
                )?,
                0,
            ));
        }
        Action::Capacity => {
            let u = metrics::report(&store, None, None, None)?;
            let mut view = admission::summary(&store, &u)?;
            view["sessions"] = json!(u["sessions"].as_array().unwrap().len());
            for k in ["active", "php_suspended", "memory_pressure", "total"] {
                view[k] = u[k].clone();
            }
            return Ok((view, 0));
        }
        Action::Gc => {
            if store.sweep(true)? {
                store.watch()?;
            }
            return Ok((json!({"cache_bytes_removed":runtime::prune(&h)?}), 0));
        }
        _ => (),
    }
    if let Some(id) = &cli.session {
        root = store
            .load(id)
            .context("SESSION_NOT_FOUND: Unknown session")?
            .root;
    }
    let recording = stats::Recording::start(&cli, &root, start);
    let result = workspace(cli, root, owner, store, start);
    if let Some(recording) = recording {
        let _ = recording.finish(&h, &result);
    }
    result
}

fn workspace(
    cli: Cli,
    root: PathBuf,
    owner: String,
    store: Store,
    start: Instant,
) -> Result<(Value, i32)> {
    let h = store.home.clone();
    if matches!(cli.cmd, Action::Cancel) {
        return Ok((
            jobs::cancel(&store, &root, &owner, cli.session.as_deref())?,
            0,
        ));
    }
    let owner_process = match cli.cmd {
        Action::Up {
            owner_pid: Some(pid),
        } => Some(Identity::get(pid).context("INVALID_ARGUMENT: Owner PID is not running")?),
        _ => None,
    };
    let wait = Instant::now();
    let _guard = loop {
        match try_lock(&h, &key(&root)) {
            Ok(guard) => break guard,
            Err(_) if wait.elapsed() < Duration::from_millis(100) => pause(4),
            Err(e) => return Err(e),
        }
    };
    let existing = store.lookup(&root)?;
    if let Action::Prepare(options) = &cli.cmd {
        ensure!(
            cli.session.is_none(),
            "INVALID_ARGUMENT: Select a worktree with -C"
        );
        let spec = if let Some((id, _)) = &existing {
            let session = store.load(id)?;
            ensure!(
                session.owner == owner,
                "WORKSPACE_BUSY: Another agent owns this workspace"
            );
            ensure!(
                options.check,
                "SESSION_ACTIVE: Only prepare --check is available during a session"
            );
            session.spec
        } else {
            spec::resolve(&h, &root, &cli, None)?
        };
        if !options.check {
            admission::check_space(&h)?;
        }
        return prepare::execute(&h, &root, spec, options);
    }
    if let Action::Deps { from, manager } = cli.cmd {
        ensure!(
            cli.session.is_none(),
            "INVALID_ARGUMENT: Select a worktree with -C"
        );
        if let Some((id, _)) = &existing {
            ensure!(
                store.load(id)?.owner == owner,
                "WORKSPACE_BUSY: Another agent owns this workspace"
            );
        }
        return Ok((deps::reuse(&h, &root, from, manager)?, 0));
    }
    if let Some(id) = &cli.session {
        ensure!(
            existing.as_ref().is_some_and(|(x, _)| x == id),
            "SESSION_NOT_FOUND: Unknown session"
        );
    }
    if existing.is_none() && matches!(cli.cmd, Action::Down) {
        return Ok((json!({"removed":false}), 0));
    }
    if existing.is_none()
        && matches!(
            cli.cmd,
            Action::Logs
                | Action::Snapshot
                | Action::Restore { .. }
                | Action::Reset
                | Action::Check { .. }
        )
    {
        bail!("SESSION_NOT_FOUND: No active session")
    }
    let existing = existing
        .map(|(id, state)| store.load(&id).map(|s| (s, state)))
        .transpose()?;
    if let Some((s, _)) = &existing {
        ensure!(
            s.owner == owner,
            "WORKSPACE_BUSY: Another agent owns this workspace"
        );
    }
    let plan = if let Action::Test(req) = &cli.cmd {
        Some(testing::Suite::prepare(&h, &root, req)?)
    } else {
        None
    };
    let _permit = match &cli.cmd {
        Action::Run { options, args, .. }
            if options.queue.heavy
                || options.queue.priority
                || args.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "test" | "build" | "pytest" | "vendor/bin/phpunit" | "vendor/bin/pest"
                    )
                }) =>
        {
            Some(admission::enter(
                &store,
                &options.queue,
                existing.is_some(),
            )?)
        }
        Action::Test(req) => Some(admission::enter(&store, &req.queue, existing.is_some())?),
        _ => None,
    };
    let session = if let Some((s, state)) = existing {
        let id = s.id.clone();
        match cli.cmd {
            Action::Down => {
                let verified = store.remove(&id)?;
                return Ok((
                    json!({"removed":true,"id":id,"verified_database_releases":verified}),
                    0,
                ));
            }
            Action::Logs => {
                return Ok((
                    json!({"id":id,"logs":agent::redact(&s.root,&s.env,state::tail(&store.dir(&id))?)}),
                    0,
                ));
            }
            _ => (),
        }
        ensure!(
            state == "ready" && !s.transient,
            "SESSION_FAILED: Check logs and run down"
        );
        ensure!(
            !cli.restricted || s.spec.restricted,
            "SPEC_CONFLICT: Recreate this session with --restricted"
        );
        if s.spec.restricted {
            isolation::validate(&root, &s.spec)?;
        }
        ensure!(
            owner_process.is_none() || owner_process == s.owner_process,
            "SPEC_CONFLICT: Owner process differs"
        );
        if cli.spec.is_some()
            || cli.backend.is_some()
            || cli.idle_timeout.is_some()
            || cli.elasticsearch.is_some()
        {
            ensure!(
                spec::resolve(&h, &root, &cli, None)? == s.spec,
                "SPEC_CONFLICT: Stop the existing session first"
            );
        }
        if matches!(
            cli.cmd,
            Action::Test(_) | Action::Snapshot | Action::Run { .. }
        ) {
            admission::check_space(&h)?;
        }
        let dir = store.dir(&id);
        // Holding the workspace lock proves any previous task lost its CLI.
        reap_task(&dir)?;
        ensure!(
            s.owner_process.is_none_or(|p| p.alive()),
            "OWNER_EXITED: Session owner exited"
        );
        store.activity(&id)?;
        store.watch()?;
        if s.url.is_some() && matches!(cli.cmd, Action::Up { .. } | Action::Check { .. }) {
            web::wait_bound(&h, &dir)?;
        }
        s
    } else {
        let task = if let Action::Run { args, .. } = &cli.cmd {
            Some(args[0].as_str())
        } else {
            plan.as_ref().map(testing::Suite::command)
        };
        let mut spec = spec::resolve(&h, &root, &cli, task)?;
        if let Some(tests) = &plan {
            tests.include_runtimes(&root, &mut spec)?;
        }
        admission::check_space(&h)?;
        if state::pressure() >= 4 {
            db::collect(&h, true)?;
            admission::check_pressure(state::pressure())?;
        }
        let mut s = Session {
            id: format!("ef_{}", &token()[..12]),
            root,
            owner,
            owner_process,
            spec,
            versions: Vars::new(),
            env: Vars::new(),
            url: None,
            ports: BTreeMap::new(),
            created: now(),
            transient: task.is_some(),
        };
        if let Err(e) = store.create(&mut s) {
            let mut logs = state::tail(&store.dir(&s.id)).unwrap_or_default();
            if logs.len() > 1200 {
                logs = logs.chars().take(1200).collect();
            }
            if store.lookup(&s.root)?.is_some_and(|(id, _)| id == s.id) {
                store.remove(&s.id)?;
            }
            if disk_full(&e) {
                return Err(e);
            }
            bail!("{e:#} {logs}");
        }
        s
    };
    if matches!(
        cli.cmd,
        Action::Snapshot | Action::Restore { .. } | Action::Reset
    ) {
        return Ok((
            snapshot::execute(&store.dir(&session.id), &session, &cli.cmd)?,
            0,
        ));
    }
    if let Action::Check { path } = &cli.cmd {
        return agent::check(&session, path);
    }
    if matches!(cli.cmd, Action::Run { .. } | Action::Test(_)) {
        let r = (|| match &cli.cmd {
            Action::Run {
                args,
                json,
                options,
            } => {
                agent::guard(&session, args, options.allow_destructive)?;
                task(
                    &store,
                    &session,
                    args,
                    *json,
                    options.timeout,
                    options.max_output,
                )
            }
            Action::Test(req) => {
                let p = plan.as_ref().unwrap();
                ensure!(
                    session.spec.backend == "native",
                    "INVALID_SPEC: Structured tests require a native runtime"
                );
                p.run(&store, &session, req)
            }
            _ => unreachable!(),
        })();
        if session.transient {
            store.remove(&session.id)?;
        } else {
            store.activity(&session.id)?;
        }
        return r;
    }
    let mut view = session.view("ready");
    if session
        .spec
        .web
        .as_ref()
        .is_some_and(|w| w.kind == "php-fpm")
    {
        view["php_suspended"] = json!(store.dir(&session.id).join("php.asleep").exists());
    }
    view["startup_ms"] = json!(start.elapsed().as_millis());
    Ok((view, 0))
}
fn disk_full(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)))
            || cause
                .downcast_ref::<rusqlite::Error>()
                .is_some_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull))
            || cause
                .downcast_ref::<serde_json::Error>()
                .is_some_and(|e| e.io_error_kind() == Some(std::io::ErrorKind::StorageFull))
    })
}

fn main() {
    unsafe {
        libc::umask(0o077);
    }
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        if e.exit_code()==0 {e.exit();}
        eprintln!("{}",json!({"ok":false,"version":1,"error":{"code":"INVALID_ARGUMENT","message":e.to_string(),"retryable":false,"suggestion":"Run esfumo --help"}}));
        std::process::exit(2)
    });
    match execute(cli) {
        Ok((mut v, code)) => {
            if !v.is_null() {
                v["version"] = json!(1);
                v["ok"] = json!(code == 0);
                println!("{v}");
            }
            std::process::exit(code)
        }
        Err(e) => {
            let message = format!("{e:#}");
            let code = if disk_full(&e) {
                "LOW_DISK"
            } else {
                message
                    .split(':')
                    .next()
                    .filter(|s| s.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
                    .unwrap_or("ESFUMO_ERROR")
            };
            let suggestion = match code {
                "DESTRUCTIVE_COMMAND" => {
                    "Verify the target and use --allow-destructive only for disposable data"
                }
                "RECOVERY_REQUIRED" => {
                    "Quiesce writers and use esfumo restore --rollback before closing this session"
                }
                "RESTRICTED" => "Use a clean native worktree and managed local services",
                "UNSAFE_DATABASE" => "Use a clean project with local, non-production settings",
                "LOW_DISK" => "Free space on the session volume and retry",
                "PORT_BUSY" => "Release the port or use a different local port",
                "MEMORY_PRESSURE" => "Wait for memory pressure to subside and retry",
                "CAPACITY_BUSY" => "Inspect esfumo capacity or increase --wait",
                "RUNTIME_UNAVAILABLE" => "Choose a catalog version or a container image",
                "CONTAINER_UNAVAILABLE" => "Start OrbStack or choose the native backend",
                "WORKSPACE_BUSY" => "Choose a different worktree or retry later",
                "DEPENDENCY_MISS" | "UNSAFE_DEPENDENCIES" => {
                    "Install dependencies normally in this worktree"
                }
                "INVALID_SPEC" => "Check esfumo schema",
                _ => "Check esfumo doctor and esfumo logs",
            };
            eprintln!(
                "{}",
                json!({"ok":false,"version":1,"error":{"code":code,"message":message,"retryable":matches!(code,"LOW_DISK"|"CAPACITY_BUSY"|"DATABASE_BUSY"|"WORKSPACE_BUSY"|"CONTAINER_UNAVAILABLE"|"PORT_BUSY"|"MEMORY_PRESSURE"|"START_TIMEOUT"|"DOWNLOAD_FAILED"),"suggestion":suggestion}})
            );
            std::process::exit(1)
        }
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    #[test]
    fn cli_arguments_have_unique_groups() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn full_store_reports_low_disk_and_preserves_existing_rows() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = rusqlite::Connection::open(tmp.path().join("db"))?;
        db.execute_batch(
            "PRAGMA page_size=4096; CREATE TABLE items(body BLOB);
            INSERT INTO items VALUES ('preserved'); PRAGMA max_page_count=3;",
        )?;
        let failure = db
            .execute("INSERT INTO items VALUES (zeroblob(65536))", [])
            .unwrap_err();
        assert!(disk_full(
            &anyhow::Error::new(failure).context("writing a page")
        ));
        assert_eq!(
            db.query_row("SELECT body FROM items", [], |row| row.get::<_, String>(0))?,
            "preserved"
        );
        for code in [libc::ENOSPC, libc::EDQUOT] {
            assert!(disk_full(&std::io::Error::from_raw_os_error(code).into()));
        }
        assert!(!disk_full(
            &std::io::Error::from_raw_os_error(libc::EACCES).into()
        ));
        Ok(())
    }
}
