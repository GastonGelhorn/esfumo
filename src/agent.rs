//! Cheap, local project discovery and concise diagnostics for automation.
use crate::*;

fn dotenv(root: &Path) -> Vec<(String, String)> {
    read_env(root, &[".env", ".env.testing"])
}

pub fn read_env(root: &Path, files: &[&str]) -> Vec<(String, String)> {
    let mut values = Vec::new();
    for file in files {
        let p = root.join(file);
        if p.symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 1_048_576)
            && let Ok(text) = fs::read_to_string(p)
        {
            for line in text.lines() {
                let line = line.trim();
                if let Some((k, v)) = line.strip_prefix("export ").unwrap_or(line).split_once('=')
                    && !k.starts_with('#')
                {
                    values.push((
                        k.trim().to_ascii_uppercase(),
                        v.split(" #")
                            .next()
                            .unwrap_or("")
                            .trim()
                            .trim_matches(['\'', '"'])
                            .to_string(),
                    ));
                }
            }
        }
    }
    values
}

fn sensitive(k: &str) -> bool {
    state::secret(k)
        || k.ends_with("_URL")
        || k.contains("DSN")
        || k.contains("PASSWD")
        || k.contains("PRIVATE")
}

pub fn redact(root: &Path, env: &Vars, mut text: String) -> String {
    let mut secrets: Vec<_> = dotenv(root)
        .into_iter()
        .chain(env.clone())
        .filter(|(k, v)| sensitive(k) && !v.is_empty() && (!k.ends_with("_URL") || v.contains('@')))
        .map(|(_, v)| v)
        .collect();
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    for value in secrets {
        if text.contains(&value) {
            text = text.replace(&value, "***");
        }
    }
    text
}

// Advisory only. A client dependency or example config cannot establish that
// a service is running, or that a given test actually needs it.
pub fn service_vars(root: &Path, env: &Vars) -> Vars {
    let mut vars: Vars = read_env(root, &[".env.example", ".env", ".env.testing"])
        .into_iter()
        .collect();
    vars.extend(env.clone());
    vars
}

pub fn external_services(
    root: &Path,
    vars: &Vars,
    spec: &Spec,
    composer: &Value,
    package: &Value,
) -> Vec<&'static str> {
    let mut found = Vec::new();
    for (name, prefix, php, js) in [
        (
            "elasticsearch",
            "ELASTICSEARCH_",
            "elasticsearch/elasticsearch",
            "@elastic/elasticsearch",
        ),
        ("kafka", "KAFKA_", "mateusjunges/laravel-kafka", "kafkajs"),
        (
            "meilisearch",
            "MEILISEARCH_",
            "meilisearch/meilisearch-php",
            "meilisearch",
        ),
        (
            "opensearch",
            "OPENSEARCH_",
            "opensearch-project/opensearch-php",
            "@opensearch-project/opensearch",
        ),
        (
            "rabbitmq",
            "RABBITMQ_",
            "php-amqplib/php-amqplib",
            "amqplib",
        ),
        ("solr", "SOLR_", "solarium/solarium", "solr-client"),
        (
            "typesense",
            "TYPESENSE_",
            "typesense/typesense-php",
            "typesense",
        ),
    ] {
        if spec.services.values().any(|svc| svc.kind == name)
            || vars
                .get(&format!("{prefix}ENABLED"))
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "off"))
        {
            continue;
        }
        if ["require", "require-dev"]
            .iter()
            .any(|k| composer[*k][php].is_string())
            || ["dependencies", "devDependencies"]
                .iter()
                .any(|k| package[*k][js].is_string())
            || root.join(format!("config/{name}.php")).is_file()
            || vars.keys().any(|k| k.starts_with(prefix))
            || ["SCOUT_DRIVER", "SEARCH_DRIVER", "QUEUE_CONNECTION"]
                .iter()
                .any(|k| vars.get(*k).is_some_and(|v| v.eq_ignore_ascii_case(name)))
        {
            found.push(name);
        }
    }
    found
}

pub fn warnings(root: &Path, env: &Vars) -> Vec<&'static str> {
    let mut production = false;
    let mut external = false;
    for (k, v) in dotenv(root).into_iter().chain(env.clone()) {
        let val = v.to_ascii_lowercase();
        if matches!(k.as_str(), "APP_ENV" | "NODE_ENV" | "RAILS_ENV")
            && matches!(val.as_str(), "production" | "prod")
        {
            production = true;
        }
        if !val.is_empty()
            && (k.ends_with("DB_HOST") || k.ends_with("DB_URL") || k.ends_with("DATABASE_URL"))
        {
            if val.starts_with("sqlite:") {
                continue;
            }
            let host = val
                .split_once("://")
                .map_or(val.as_str(), |x| x.1)
                .split('/')
                .next()
                .unwrap_or("")
                .rsplit('@')
                .next()
                .unwrap_or("");
            external |= !(host == "::1"
                || host == "[::1]"
                || host.starts_with("[::1]:")
                || matches!(host.split(':').next(), Some("localhost" | "127.0.0.1")));
        }
    }
    let mut warnings = vec![];
    if production {
        warnings.push("PRODUCTION_ENV");
    }
    if external {
        warnings.push("EXTERNAL_DATABASE");
    }
    warnings
}

pub fn guard(s: &Session, args: &[String], allow: bool) -> Result<()> {
    let destructive = args.iter().any(|a| {
        matches!(
            a.rsplit('/')
                .next()
                .unwrap_or(a)
                .to_ascii_lowercase()
                .as_str(),
            "migrate:fresh"
                | "migrate:reset"
                | "migrate:refresh"
                | "db:wipe"
                | "db:drop"
                | "db:reset"
                | "db:purge"
                | "dropdb"
                | "flushall"
                | "flushdb"
        )
    }) || args
        .windows(2)
        .any(|w| w == ["db", "reset"] || w == ["db", "drop"]);
    if destructive {
        ensure!(
            warnings(&s.root, &s.env).is_empty(),
            "UNSAFE_DATABASE: Production or external database settings detected"
        );
        ensure!(
            allow,
            "DESTRUCTIVE_COMMAND: Verify the disposable target before using --allow-destructive"
        );
    }
    Ok(())
}

pub fn context(home: &Path, root: &Path, cli: &Cli, owner: &str) -> Result<Value> {
    let store = Store::reader(home)?;
    let explicit = if let Some(id) = &cli.session {
        let store = store
            .as_ref()
            .context("SESSION_NOT_FOUND: Unknown session")?;
        Some(
            store
                .load(id)
                .context("SESSION_NOT_FOUND: Unknown session")?,
        )
    } else {
        None
    };
    let root = explicit.as_ref().map_or(root, |s| s.root.as_path());
    let mut state = "absent";
    let mut url = None;
    let mut php = None;
    let spec = if let Some(store) = store
        && let Some((ref id, status)) = store.lookup(root)?
    {
        ensure!(
            cli.session.as_ref().is_none_or(|selected| selected == id),
            "SESSION_NOT_FOUND: Unknown session"
        );
        let s = store.load(id)?;
        state = if s.owner != owner {
            "busy"
        } else if store.dir(id).join("bind.error").is_file() {
            "port_busy"
        } else if status != "ready" || s.transient {
            "starting"
        } else if store.dir(id).join("php.asleep").exists() {
            "sleeping"
        } else {
            "ready"
        };
        if !matches!(state, "busy" | "port_busy") {
            url = s.url;
        }
        php = s.versions.get("php").cloned();
        s.spec
    } else {
        ensure!(cli.session.is_none(), "SESSION_NOT_FOUND: Unknown session");
        spec::resolve(home, root, cli, None)?
    };
    let has = |p: &str| root.join(p).is_file();
    let mut commands = json!({});
    let framework = if has("artisan") {
        "laravel"
    } else if has("bin/console") {
        "symfony"
    } else if has("wp-config.php") {
        "wordpress"
    } else {
        profile::name(&spec, root)
    };
    let manifest = |file: &str| {
        let path = root.join(file);
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 1_048_576)
        {
            read_json::<Value>(&path).unwrap_or_default()
        } else {
            Value::Null
        }
    };
    let package = manifest("package.json");
    let manager = if has("pnpm-lock.yaml") {
        "pnpm"
    } else if has("yarn.lock") {
        "yarn"
    } else {
        "npm"
    };
    for script in ["test", "lint", "build"] {
        if package["scripts"][script].is_string() {
            commands[script] = json!(format!("{manager} run {script}"));
        }
    }
    if has("vendor/bin/phpunit")
        || has("vendor/bin/pest")
        || has("node_modules/vitest/vitest.mjs")
        || has("pytest.ini")
        || has("pyproject.toml")
    {
        commands["test"] = json!("esfumo test");
    } else if has("artisan") {
        commands["test"] = json!("php artisan test");
    }
    if has("vendor/bin/pint") {
        commands["lint"] = json!("php vendor/bin/pint --test");
    }
    let mut missing = Vec::new();
    if has("composer.json") && !has("vendor/autoload.php") {
        missing.push("vendor");
    }
    if has("package.json") && !root.join("node_modules").is_dir() {
        missing.push("node_modules");
    }
    let mut notices = warnings(root, &spec.env);
    if spec.restricted {
        notices.push("RESTRICTED");
    }
    if has("vite.config.js") && !has("public/build/manifest.json") && !has("public/hot") {
        notices.push("MISSING_VITE_ASSETS");
    }
    let db = spec
        .env
        .get("DB_CONNECTION")
        .map(String::as_str)
        .or_else(|| spec.services.get("db").map(|s| s.kind.as_str()))
        .or_else(|| spec.runtime.contains_key("php").then_some("sqlite"));
    if php.is_none()
        && let Some(v) = spec.runtime.get("php")
    {
        php = Some(runtime::select("php", v)?.version.clone());
    }
    Ok(
        json!({"framework":framework,"php":php,"database":db,"missing":missing,"commands":commands,
        "managed_services":spec.services.keys().collect::<Vec<_>>(),
        "external_services":external_services(root,&service_vars(root,&spec.env),&spec,&manifest("composer.json"),&package),"session":state,"url":url,"warnings":notices}),
    )
}

pub fn search_unavailable(lower: &str) -> bool {
    lower.contains("no alive nodes")
        || lower.contains("nonodesavailableexception")
        || lower.contains("no living connections")
        || ([
            "opensearch",
            "elasticsearch",
            "meilisearch",
            "typesense",
            "solr",
        ]
        .iter()
        .any(|n| lower.contains(n))
            && [
                "connection refused",
                "econnrefused",
                "failed to connect",
                "could not connect",
            ]
            .iter()
            .any(|e| lower.contains(e)))
}

pub fn search_diagnostic() -> Value {
    json!({"code":"SEARCH_UNAVAILABLE","retryable":false,
        "suggestion":"Verify the local search backend. For Elasticsearch 6.8.2 only, review esfumo plan --elasticsearch 6.8.2 before opting in."})
}

pub fn diagnose(text: &str, timed_out: bool, cancelled: bool) -> Value {
    let t = text.to_lowercase();
    let (code, hint, retry) = if timed_out {
        ("TIMEOUT", "Inspect the task or increase --timeout", true)
    } else if cancelled {
        ("CANCELLED", "The task was cancelled", false)
    } else if search_unavailable(&t) {
        return search_diagnostic();
    } else if t.contains("no code coverage driver available") || t.contains("xdebug_mode=coverage")
    {
        (
            "COVERAGE_DRIVER_UNAVAILABLE",
            "Enable a PHP coverage driver or use --no-coverage if coverage is optional",
            false,
        )
    } else if t.contains("vite manifest") {
        (
            "MISSING_VITE_ASSETS",
            "Run the project's build command",
            false,
        )
    } else if t.contains("no such table")
        || t.contains("base table or view not found")
        || t.contains("pending migrations")
    {
        (
            "DATABASE_SCHEMA",
            "Check the test database and migrations",
            false,
        )
    } else if t.contains("address already in use") || t.contains("eaddrinuse") {
        ("PORT_BUSY", "Use automatic port allocation", true)
    } else if t.contains("connection refused") || t.contains("econnrefused") {
        (
            "SERVICE_UNAVAILABLE",
            "Check service status and ports",
            true,
        )
    } else if t.contains("permission denied") || t.contains("eacces") {
        (
            "PERMISSION_DENIED",
            "Check the file and directory permissions",
            false,
        )
    } else if t.contains("requires a php version")
        || t.contains("unsupported engine")
        || t.contains("requires php ")
    {
        (
            "RUNTIME_MISMATCH",
            "Run esfumo prepare --check to compare runtime pins with manifests",
            false,
        )
    } else if t.contains("ext-")
        || t.contains("could not find driver")
        || t.contains("class \"imagick\" not found")
        || t.contains("unable to load dynamic library")
    {
        (
            "MISSING_EXTENSION",
            "Check PHP extensions in the failing runtime",
            false,
        )
    } else if t.contains("vendor/autoload")
        || t.contains("cannot find module")
        || t.contains("modulenotfounderror")
    {
        (
            "DEPENDENCY_MISS",
            "Run esfumo prepare to restore matching dependencies",
            false,
        )
    } else {
        (
            "TASK_FAILED",
            "Inspect the failure details or rerun with plain output",
            false,
        )
    };
    json!({"code":code,"suggestion":hint,"retryable":retry})
}

/// A fixed loopback origin, a fresh connection, no redirects and no response body in agent output.
pub fn check(s: &Session, path: &str) -> Result<(Value, i32)> {
    let url = s
        .url
        .as_deref()
        .context("NO_WEB: Configure a web session")?;
    ensure!(
        url.strip_prefix("http://127.0.0.1:")
            .and_then(|p| p.parse::<u16>().ok())
            .is_some()
            && path.starts_with('/')
            && !path.starts_with("//")
            && !path.contains(['#', '\\'])
            && path.len() <= 4096
            && !path.chars().any(|c| c.is_control() || c.is_whitespace()),
        "INVALID_PATH: Use a relative HTTP path beginning with /"
    );
    let out = Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "-q",
            "--silent",
            "--globoff",
            "--max-time",
            "15",
            "--max-filesize",
            "33554432",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}\n%{time_total}\n%{size_download}\n%{content_type}",
            "--",
        ])
        .arg(format!("{url}{path}"))
        .output()?;
    ensure!(
        out.status.success(),
        "HTTP_FAILED: Local request failed or exceeded its limits"
    );
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut lines = raw.lines();
    let status = lines.next().unwrap_or("").parse::<u16>()?;
    let duration = lines.next().unwrap_or("").parse::<f64>()? * 1000.;
    let bytes = lines.next().unwrap_or("").parse::<u64>()?;
    let mime = lines
        .next()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .chars()
        .take(100)
        .collect::<String>();
    let mut body = json!({"status":status,"duration_ms":(duration*100.).round()/100.,"size_bytes":bytes,"content_type":mime});
    let ok = (200..400).contains(&status);
    if !ok {
        body["error"] = json!({"code":"HTTP_STATUS","retryable":status>=500,"suggestion":"Inspect the session logs"});
    }
    Ok((body, i32::from(!ok)))
}
