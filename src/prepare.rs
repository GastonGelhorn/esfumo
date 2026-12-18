//! Prepare a trusted checkout. The default path is strictly local. Online
//! installs use a fresh staging directory and publish through the APFS checks.
use crate::*;
use deps::Manager;

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum Scope {
    Php,
    Node,
}

#[derive(clap::Args)]
#[group(id = "PrepareOptions")]
pub struct Request {
    /// Limit dependency checks and preparation to one ecosystem.
    #[arg(long, value_enum)]
    pub only: Option<Scope>,
    /// Report requirements without writing to the project.
    #[arg(long, conflicts_with_all = ["install", "from"])]
    pub check: bool,
    /// Trusted source checkout. Defaults to the main Git worktree.
    #[arg(long)]
    pub from: Option<PathBuf>,
    /// On cache misses, permit locked dependency downloads with scripts disabled.
    #[arg(long)]
    pub install: bool,
}

fn suggestions(vars: &Vars, spec: &Spec) -> Value {
    let mut services = json!({});
    if !spec.services.contains_key("db")
        && let Some(connection) = vars.get("DB_CONNECTION")
    {
        let kind = match connection.as_str() {
            "pgsql" | "postgres" | "postgresql" => Some("postgresql"),
            "mysql" => Some("mysql"),
            "mariadb" => Some("mariadb"),
            "sqlite" => Some("sqlite"),
            _ => None,
        };
        if let Some(kind) = kind {
            services["db"] = json!({"type":kind});
        }
    }
    if !spec.services.values().any(|s| s.kind == "redis")
        && [
            "CACHE_STORE",
            "CACHE_DRIVER",
            "QUEUE_CONNECTION",
            "SESSION_DRIVER",
        ]
        .iter()
        .filter_map(|k| vars.get(*k))
        .any(|v| matches!(v.as_str(), "redis" | "predis" | "phpredis"))
    {
        services["redis"] = json!({"type":"redis"});
    }
    services
}

fn read_manifest(path: &Path) -> Result<Value> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "UNSAFE_DEPENDENCIES: Expected a regular manifest file"
    );
    let manifest: Value = read_json(path).context("INVALID_MANIFEST: Expected JSON")?;
    ensure!(
        manifest.is_object(),
        "INVALID_MANIFEST: Expected a JSON object"
    );
    Ok(manifest)
}

fn install(home: &Path, root: &Path, spec: &Spec, manager: Manager) -> Result<()> {
    ensure!(
        spec.backend == "native" && !spec.restricted,
        "RESTRICTED: Dependency downloads require an unrestricted native project"
    );
    let (folder, manifest, lock, versions) = manager.inputs();
    let data = read_manifest(&root.join(manifest))?;
    // A standalone locked install cannot faithfully materialize a workspace,
    // a custom dependency directory, or package manager hooks.
    ensure!(
        data.get("workspaces").is_none()
            && data["config"].get("vendor-dir").is_none()
            && data["config"].get("bin-dir").is_none()
            && (manager == Manager::Composer
                || [
                    ".npmrc",
                    "pnpm-workspace.yaml",
                    ".pnpmfile.cjs",
                    ".pnpmfile.mjs"
                ]
                .iter()
                .all(|f| !root.join(f).exists())),
        "MANUAL_INSTALL: Use the project's configured installer"
    );
    let tmp = tempfile::Builder::new()
        .prefix(".esfumo-prepare-")
        .tempdir_in(home.join("cache"))?;
    let dir = tmp.path();
    for file in [manifest, lock].into_iter().chain(versions.iter().copied()) {
        let source = root.join(file);
        if versions.contains(&file) && !source.try_exists()? {
            continue;
        }
        ensure!(
            source.symlink_metadata()?.is_file(),
            "UNSAFE_DEPENDENCIES: Invalid {file}"
        );
        fs::copy(source, dir.join(file))?;
    }
    let argv: &[&str] = match manager {
        Manager::Composer => &[
            "composer",
            "install",
            "--no-scripts",
            "--no-plugins",
            "--no-interaction",
            "--no-progress",
            "--prefer-dist",
        ],
        Manager::Npm => &["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
        Manager::Pnpm => &[
            "pnpm",
            "install",
            "--frozen-lockfile",
            "--ignore-scripts",
            "--ignore-pnpmfile",
        ],
    };
    let mut runtime = spec.runtime.clone();
    runtime.retain(|name, _| match manager {
        Manager::Composer => matches!(name.as_str(), "php" | "composer"),
        Manager::Npm => name == "node",
        Manager::Pnpm => matches!(name.as_str(), "node" | "pnpm"),
    });
    let config = dir.join("prepare.json");
    atomic(
        &config,
        &json!({"backend":"native","runtime":runtime,"services":null,"env":null}),
    )?;
    // Reuse CLI task timeouts, admission, process groups and cleanup. Avoid
    // returning raw package manager output, which can include private URLs.
    let status = Command::new(std::env::current_exe()?)
        .current_dir(dir)
        .env("ESFUMO_HOME", home)
        .env("ESFUMO_STATS", "0")
        .arg("--spec")
        .arg(&config)
        .args(["run", "--heavy", "--json", "--max-output", "4096", "--"])
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    ensure!(
        status.success(),
        "INSTALL_FAILED: Review the lockfile, required credentials and package manager settings"
    );
    if manager != Manager::Composer && !dir.join(folder).try_exists()? {
        fs::create_dir(dir.join(folder))?;
    }
    deps::restore(home, root, Some(dir.to_owned()), manager)
}

fn prepare_manager(
    home: &Path,
    root: &Path,
    spec: &Spec,
    req: &Request,
    manager: Manager,
) -> Result<&'static str> {
    let (folder, _, lock, _) = manager.inputs();
    let dir = root.join(folder);
    if dir.is_symlink() || (dir.exists() && !dir.is_dir()) {
        bail!("UNSAFE_DEPENDENCIES: Refusing to modify {folder}");
    }
    if dir.is_dir() {
        ensure!(
            manager != Manager::Composer || dir.join("autoload.php").is_file(),
            "DEPENDENCIES_INCOMPLETE: Review the existing vendor directory"
        );
        return Ok("present");
    }
    ensure!(
        root.join(lock)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file()),
        "LOCKFILE_REQUIRED: Missing {lock}"
    );
    if req.check {
        return Ok("missing");
    }
    match deps::restore(home, root, req.from.clone(), manager) {
        Ok(()) => Ok("cloned"),
        Err(e) if req.install && e.to_string().starts_with("DEPENDENCY_MISS:") => {
            install(home, root, spec, manager)?;
            Ok("installed")
        }
        Err(e) => Err(e),
    }
}

pub fn execute(home: &Path, root: &Path, mut spec: Spec, req: &Request) -> Result<(Value, i32)> {
    let mut issues = Vec::new();
    let mut managers = Vec::new();
    let mut constraints = Vars::new();
    let mut resolved = Vars::new();
    let mut actions = json!({});
    let has = |p: &str| root.join(p).is_file();
    let mut composer = Value::Null;
    let mut package = Value::Null;
    if req.only != Some(Scope::Node) && has("composer.json") {
        composer = read_manifest(&root.join("composer.json"))?;
        if let Some(php) = composer["require"]["php"].as_str() {
            constraints.insert("php".into(), php.into());
        }
        managers.push(Manager::Composer);
    }
    if req.only != Some(Scope::Php) && has("package.json") {
        package = read_manifest(&root.join("package.json"))?;
        if let Some(node) = package["engines"]["node"].as_str() {
            constraints.insert("node".into(), node.into());
        }
        // PHP projects normally defer Node until the first frontend command.
        if spec.backend == "native" && !spec.runtime.contains_key("node") {
            let detected: Spec = serde_json::from_value(spec::detect(root, Some("node")))?;
            for (name, version) in detected.runtime {
                if matches!(name.as_str(), "node" | "pnpm") {
                    spec.runtime.entry(name).or_insert(version);
                }
            }
        }
        let pnpm = has("pnpm-lock.yaml");
        let unsupported = has("yarn.lock") || has("bun.lock") || has("bun.lockb");
        if unsupported || (pnpm && has("package-lock.json")) {
            issues.push(json!({"code":"MANUAL_INSTALL","directory":"node_modules",
                "hint":"Choose a single supported lockfile or install manually"}));
        } else {
            managers.push(if pnpm { Manager::Pnpm } else { Manager::Npm });
        }
    }
    if let Some(scope) = req.only {
        let manifest = if scope == Scope::Php {
            "composer.json"
        } else {
            "package.json"
        };
        ensure!(
            has(manifest),
            "INVALID_MANIFEST: Missing {manifest} for --only"
        );
        spec.runtime.retain(|name, _| match scope {
            Scope::Php => matches!(
                name.as_str(),
                "php" | "composer" | "phpredis-src" | "lz4-src" | "wp-cli"
            ),
            Scope::Node => matches!(name.as_str(), "node" | "pnpm"),
        });
    }
    let packages = if req.only.is_some() {
        spec.runtime.clone()
    } else {
        spec::packages(&spec)
    };
    for (name, req) in packages {
        let Ok(pkg) = runtime::select(&name, &req) else {
            issues.push(json!({"code":"RUNTIME_UNAVAILABLE","runtime":name,"hint":"Choose a pinned version from esfumo schema"}));
            continue;
        };
        if let Some(constraint) = constraints.get(&name)
            && !runtime::matches(&pkg.version, constraint)
        {
            issues.push(
                json!({"code":"RUNTIME_MISMATCH","runtime":name,"version":pkg.version,
                "hint":"Align the runtime pin with the project manifest"}),
            );
        }
        resolved.insert(name, pkg.version);
    }
    if issues.is_empty() {
        for manager in managers {
            let dir = manager.inputs().0;
            match prepare_manager(home, root, &spec, req, manager) {
                Ok(status) => actions[dir] = json!({"manager":manager,"status":status}),
                Err(e) => {
                    let message = e.to_string();
                    let code = message
                        .split(':')
                        .next()
                        .filter(|s| s.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
                        .unwrap_or("PREPARE_FAILED");
                    let hint = match code {
                        "DEPENDENCY_MISS" => {
                            "Choose a matching trusted checkout with --from or permit locked downloads with --install"
                        }
                        "LOCKFILE_REQUIRED" => "Supply a lockfile or install manually",
                        "RESTRICTED" => "Dependency downloads are disabled in this environment",
                        "WORKSPACE_BUSY" => "Retry when the source checkout is idle",
                        _ => "Inspect dependencies and use the project's normal installer",
                    };
                    issues.push(json!({"code":code,"directory":dir,"hint":hint}));
                }
            }
        }
    }
    let ready = issues.is_empty()
        && actions
            .as_object()
            .unwrap()
            .values()
            .all(|v| v["status"] != "missing");
    let warnings = agent::warnings(root, &spec.env);
    let vars = agent::service_vars(root, &spec.env);
    let services = suggestions(&vars, &spec);
    Ok((
        json!({"ready":ready,"dependencies":actions,"runtimes":resolved,"suggested_services":services,
        "external_services":agent::external_services(root,&vars,&spec,&composer,&package),"issues":issues,"warnings":warnings}),
        i32::from(!ready),
    ))
}
