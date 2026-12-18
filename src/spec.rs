use crate::*;
use schemars::JsonSchema;

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub version: u8,
    pub runtime: Vars,
    pub env: Vars,
    pub services: BTreeMap<String, Service>,
    pub processes: BTreeMap<String, Process>,
    pub web: Option<Web>,
    pub backend: String,
    /// Apply a local-only sandbox to native project processes.
    pub restricted: bool,
    pub image: Option<String>,
    pub idle_timeout: u64,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Service {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: Option<String>,
    pub template: Option<String>,
    #[serde(default)]
    pub dedicated: bool,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Process {
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: Vars,
    pub port: Option<u16>,
    pub health: Option<String>,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Web {
    /// Enable OPcache in the session's PHP-FPM pool. Defaults to true.
    pub opcache: Option<bool>,
    /// Use a disposable on-disk OPcache instead of a shared-memory segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opcache_file_only: Option<bool>,
    /// Seconds between OPcache file checks. Zero (default) checks every request.
    pub revalidate_after: Option<u16>,
    /// Opt in to compatible FPM masters shared only within this owner's trust group.
    pub pool_group: Option<String>,
    /// Extra FPM modules for Composer projects. ["all"] preserves the full runtime.
    pub extensions: Option<Vec<String>>,
    /// Upper bound for concurrent PHP workers, subject to macOS memory pressure.
    pub max_children: Option<u16>,
    /// Seconds before a quiet PHP master sleeps. Zero keeps it running.
    pub suspend_after: Option<u64>,
    #[serde(rename = "type")]
    pub kind: String,
    pub root: Option<PathBuf>,
    pub process: Option<String>,
    pub health: Option<String>,
}

pub fn detect(root: &Path, task: Option<&str>) -> Value {
    let has = |p: &str| root.join(p).is_file();
    let read = |file: &str| {
        fs::read_to_string(root.join(file))
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let mut runtime = json!({});
    let mut services = json!({});
    let mut web = Value::Null;
    let mut processes = json!({});
    let composer = read("composer.json");
    let wp =
        composer.contains("johnpbloch/wordpress") || has("wp-config.php") || has("wp-settings.php");
    let php = has("artisan")
        || has("composer.json")
        || has("index.php")
        || has("public/index.php")
        || wp
        || matches!(task, Some("php" | "composer" | "wp"));
    if php {
        let c: Value = serde_json::from_str(&composer).unwrap_or_default();
        let mut v = read(".php-version");
        // Avoid materializing every package and distribution in a large lockfile.
        #[derive(Deserialize)]
        struct Platform {
            #[serde(rename = "platform-overrides")]
            overrides: Value,
        }
        if v.is_empty()
            && has("composer.lock")
            && let Ok(bytes) = fs::read(root.join("composer.lock"))
            && let Ok(lock) = serde_json::from_slice::<Platform>(&bytes)
            && let Some(version) = lock.overrides["php"].as_str()
        {
            v = version.into();
        }
        if v.is_empty() {
            v = c["config"]["platform"]["php"]
                .as_str()
                .or_else(|| c["require"]["php"].as_str())
                .unwrap_or("8.4")
                .into();
        }
        runtime["php"] = json!(v);
        runtime["composer"] = json!("2");
        if read("config/database.php").contains("Redis::COMPRESSION_LZ4") {
            runtime["phpredis-src"] = json!("6.3");
            runtime["lz4-src"] = json!("1");
        }
        if wp || task == Some("wp") {
            runtime["wp-cli"] = json!("2");
        }
        if wp {
            services["db"] = json!({"type":"mariadb"});
        }
        let doc = if has("public/index.php") {
            "public"
        } else {
            "."
        };
        if has(&format!("{doc}/index.php")) {
            web = json!({"type":"php-fpm","root":doc});
        }
    }
    let node_task = matches!(task, Some("node" | "pnpm" | "npm" | "npx"));
    if node_task || (!php && has("package.json")) {
        let p: Value = serde_json::from_str(&read("package.json")).unwrap_or_default();
        let mut node = read(".nvmrc");
        if node.is_empty() {
            node = read(".node-version");
        }
        if node.is_empty() {
            node = p["engines"]["node"].as_str().unwrap_or("22").into();
        }
        runtime["node"] = json!(node.trim_start_matches('v'));
        if task == Some("pnpm") || has("pnpm-lock.yaml") {
            runtime["pnpm"] = json!("12");
        }
        if !php && p["scripts"]["dev"].as_str() == Some("vite") {
            processes["vite"] = json!({"command":["node","node_modules/vite/bin/vite.js","--host","127.0.0.1","--port","$PORT","--strictPort"],"port":0});
            web = json!({"type":"proxy","process":"vite"});
        }
    }
    if has("pyproject.toml")
        || has("requirements.txt")
        || matches!(task, Some("python" | "python3" | "uv" | "pytest" | "pip"))
    {
        let mut v = read(".python-version");
        if v.is_empty()
            && let Ok(project) = toml::from_str::<toml::Value>(&read("pyproject.toml"))
            && let Some(req) = project
                .get("project")
                .and_then(|p| p.get("requires-python"))
                .and_then(|v| v.as_str())
        {
            v = req.into();
        }
        if v.is_empty() {
            v = "3.13".into();
        }
        runtime["python"] = json!(v);
        runtime["uv"] = json!("0");
    }
    if web.is_null() && has("index.html") {
        web = json!({"type":"static","root":"."})
    }
    json!({"version":1,"backend":"native","idle_timeout":1800,"runtime":runtime,"services":services,"web":web,"processes":processes})
}
fn merge(to: &mut Value, from: Value) {
    match (to, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                if v.is_null() {
                    a.remove(&k);
                } else {
                    merge(a.entry(k).or_insert(Value::Null), v);
                }
            }
        }
        (a, b) => *a = b,
    }
}
pub fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}
pub fn resolve(home: &Path, root: &Path, cli: &Cli, task: Option<&str>) -> Result<Spec> {
    let mut v = detect(root, task);
    let config = home.join("config.toml");
    if config.exists() {
        let c: toml::Value = toml::from_str(&fs::read_to_string(config)?)?;
        merge(&mut v, serde_json::to_value(c)?);
    }
    let local = home.join("recipes").join(format!("{}.json", key(root)));
    if local.exists() {
        merge(&mut v, read_json(&local)?);
    }
    if let Some(p) = &cli.spec {
        let spec: Value = if p == "-" {
            serde_json::from_reader(std::io::stdin().lock())?
        } else {
            read_json(Path::new(p))?
        };
        ensure!(spec.is_object(), "INVALID_SPEC: Expected a JSON object");
        merge(&mut v, spec);
    }
    if let Some(b) = &cli.backend {
        v["backend"] = json!(b)
    }
    if cli.restricted {
        v["restricted"] = json!(true);
    }
    if let Some(t) = cli.idle_timeout {
        v["idle_timeout"] = json!(t)
    }
    let mut s: Spec = serde_json::from_value(v).context("INVALID_SPEC: Check esfumo schema")?;
    if let Some(version) = &cli.elasticsearch {
        let service = s
            .services
            .entry("elasticsearch".into())
            .or_insert_with(|| Service {
                kind: "elasticsearch".into(),
                version: Some(version.clone()),
                template: None,
                dedicated: false,
            });
        ensure!(
            service.kind == "elasticsearch" && service.version.as_ref() == Some(version),
            "SPEC_CONFLICT: Conflicting Elasticsearch recipe"
        );
    }
    ensure!(
        s.version == 1 && s.idle_timeout > 0,
        "INVALID_SPEC: Expected version 1 and positive timeout"
    );
    ensure!(
        matches!(s.backend.as_str(), "native" | "container"),
        "INVALID_SPEC: Unknown backend"
    );
    if s.runtime.contains_key("python") {
        s.runtime.entry("uv".into()).or_insert("0".into());
    }
    if task.is_some() {
        s.web = None;
        s.processes.clear();
    }
    if s.backend == "container" {
        ensure!(
            s.image
                .as_ref()
                .is_some_and(|i| !i.starts_with('-') && !i.is_empty()),
            "IMAGE_REQUIRED: Supply image in --spec"
        );
        s.runtime.clear();
        ensure!(
            s.web.as_ref().is_none_or(|w| w.kind != "php-fpm"),
            "INVALID_SPEC: For container web apps supply a proxy process"
        );
        ensure!(
            s.services.is_empty(),
            "INVALID_SPEC: Container jobs require self-contained images"
        );
    }
    for (n, p) in &s.processes {
        ensure!(
            name_ok(n) && !p.command.is_empty(),
            "INVALID_SPEC: Invalid process"
        );
        if let Some(cwd) = &p.cwd {
            inside(root, cwd)?;
        }
    }
    let mut engines = Vars::new();
    for (name, service) in &s.services {
        if let Some(line) = engines.insert(service.kind.clone(), service.line()) {
            ensure!(
                line == service.line(),
                "INVALID_SPEC: Multiple versions of the same engine need separate sessions"
            );
        }
        if service.kind == "elasticsearch" {
            ensure!(
                name == "elasticsearch"
                    && service.version.as_deref() == Some("6.8.2")
                    && service.template.is_none()
                    && !service.dedicated
                    && !s.processes.keys().any(|k| k.eq_ignore_ascii_case(name)),
                "INVALID_SPEC: Use a single elasticsearch service with explicit version 6.8.2"
            );
            s.restricted = true;
            continue;
        }
        ensure!(
            name_ok(name)
                && matches!(
                    service.kind.as_str(),
                    "sqlite" | "mariadb" | "mysql" | "postgresql" | "redis"
                ),
            "INVALID_SPEC: Invalid service {name}"
        );
        if let Some(t) = &service.template {
            ensure!(name_ok(t), "INVALID_SPEC: Invalid template");
        }
    }
    for check in s
        .web
        .iter()
        .filter_map(|w| w.health.as_ref())
        .chain(s.processes.values().filter_map(|p| p.health.as_ref()))
    {
        ensure!(
            check.starts_with('/') && !check.chars().any(|c| c.is_control() || c.is_whitespace()),
            "INVALID_SPEC: Expected a local HTTP path"
        );
    }
    for p in s.processes.values() {
        ensure!(
            !p.env.contains_key("ESFUMO_SESSION"),
            "INVALID_SPEC: Reserved session variable"
        );
    }
    if let Some(w) = &s.web {
        ensure!(
            w.max_children
                .is_none_or(|n| w.kind == "php-fpm" && (1..=64).contains(&n)),
            "INVALID_SPEC: web.max_children requires PHP-FPM and a value from 1 to 64"
        );
        ensure!(
            w.pool_group
                .as_ref()
                .is_none_or(|g| w.kind == "php-fpm" && name_ok(g) && w.suspend_after != Some(0)),
            "INVALID_SPEC: pool_group requires a named group and suspendable PHP"
        );
        ensure!(
            w.extensions.as_ref().is_none_or(|v| w.kind == "php-fpm"
                && v.iter().all(|n| matches!(
                    n.as_str(),
                    "all"
                        | "pdo_pgsql"
                        | "pgsql"
                        | "redis"
                        | "igbinary"
                        | "apcu"
                        | "memcached"
                        | "imagick"
                        | "gmp"
                        | "yaml"
                ))),
            "INVALID_SPEC: Unknown PHP extension"
        );
        ensure!(
            w.opcache_file_only != Some(true)
                || (w.kind == "php-fpm"
                    && w.opcache != Some(false)
                    && w.pool_group.is_none()
                    && w.suspend_after != Some(0)
                    && w.revalidate_after.unwrap_or_default() == 0),
            "INVALID_SPEC: opcache_file_only requires a private suspendable PHP pool with OPcache and immediate timestamp checks"
        );
        ensure!(
            w.revalidate_after
                .is_none_or(|v| w.kind == "php-fpm" && w.opcache != Some(false) && v <= 60),
            "INVALID_SPEC: revalidate_after requires OPcache and 0 to 60 seconds"
        );
        match w.kind.as_str() {
            "php-fpm" | "static" => {
                inside(root, w.root.as_deref().unwrap_or(Path::new(".")))?;
                if w.kind == "php-fpm" {
                    s.runtime.entry("php".into()).or_insert("8.4".into());
                }
            }
            "proxy" => ensure!(
                w.process
                    .as_ref()
                    .and_then(|n| s.processes.get(n))
                    .and_then(|p| p.port)
                    .is_some(),
                "INVALID_SPEC: Proxy requires process with port"
            ),
            _ => bail!("INVALID_SPEC: Unknown web type"),
        }
    }
    if s.restricted {
        isolation::validate(root, &s)?;
    }
    Ok(s)
}
pub fn inside(root: &Path, rel: &Path) -> Result<PathBuf> {
    let p = root.join(rel).canonicalize()?;
    ensure!(
        p.starts_with(root) && p.is_dir(),
        "INVALID_SPEC: Path outside workspace"
    );
    Ok(p)
}
pub fn packages(s: &Spec) -> Vars {
    let mut pkgs = s.runtime.clone();
    if s.web.is_some() {
        pkgs.insert("nginx".into(), "1".into());
        if s.web.as_ref().is_some_and(|w| w.kind == "php-fpm") {
            pkgs.insert("sqlite-src".into(), "3".into());
        }
    }
    for service in s.services.values() {
        if service.kind != "sqlite" {
            pkgs.insert(service.kind.clone(), service.line());
        }
    }
    pkgs
}
impl Service {
    pub fn line(&self) -> String {
        self.version.clone().unwrap_or_else(|| {
            match self.kind.as_str() {
                "redis" => "7.2",
                "mysql" => "8.4",
                "postgresql" => "18",
                _ => "10.11",
            }
            .into()
        })
    }
}
