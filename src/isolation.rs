//! Optional guardrails for trusted native jobs. The launcher applies the
//! profile before exec, including to descendants of web and worker processes.
use crate::*;

const LAUNCHER: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = r##"
(version 1)
(allow default)
(deny network-outbound)
(deny network-bind (local ip "*:*"))
(allow network-bind (local tcp "localhost:*"))
(deny file-read* (subpath (param "PERSONAL")) (subpath (param "STORE")))
(deny file-write*)
(allow file-read* (subpath (param "RUNTIMES")) (subpath (param "RT_LINK")))
(allow file-read* file-write* (subpath (param "ROOT")) (subpath (param "SESSION")))
(allow file-write* (literal "/dev/null") (literal "/dev/tty"))
(deny file-read* file-write* (regex #"/([.]env[^/]*$|[.]aws(/|$)|[.]ssh(/|$)|[.]gnupg(/|$)|[.]netrc$|[.]npmrc$|auth[.]json$|[.]git/config$)"))
(deny file-write* (regex #"/[.]git(/|$)") (regex #"/sessions/ef_[a-f0-9]+/(.*[.](unit|job|dbref|pid)|session[.]json|snapshot[.].*|initial[.].*|rollback[.]dump)$"))
"##;

pub fn validate(root: &Path, spec: &Spec) -> Result<()> {
    ensure!(
        spec.backend == "native" && spec.web.as_ref().is_none_or(|web| web.pool_group.is_none()),
        "RESTRICTED: Use the native backend and a private PHP pool"
    );
    ensure!(
        Path::new(LAUNCHER).is_file(),
        "RESTRICTED: macOS sandbox launcher unavailable"
    );
    for key in spec.processes.keys().map(|name| name.to_ascii_uppercase()) {
        ensure!(
            !matches!(key.as_str(), "DB" | "REDIS") && !key.ends_with("_DB"),
            "RESTRICTED: Reserved service port"
        );
    }
    for vars in std::iter::once(&spec.env).chain(spec.processes.values().map(|p| &p.env)) {
        ensure!(
            agent::warnings(root, vars).is_empty()
                && vars.keys().all(|key| {
                    let k = key.to_ascii_uppercase();
                    !k.starts_with("DB_")
                        && !k.contains("_DB_")
                        && !k.starts_with("REDIS_")
                        && !k.ends_with("DATABASE_URL")
                }),
            "UNSAFE_DATABASE: Restricted mode requires local settings and managed connections"
        );
    }
    Ok(())
}

pub fn wrap(s: &Session, dir: &Path, args: Vec<String>) -> Result<Vec<String>> {
    if !s.spec.restricted {
        return Ok(args);
    }
    let store = dir
        .parent()
        .and_then(Path::parent)
        .context("Invalid session directory")?
        .canonicalize()?;
    let personal =
        PathBuf::from(std::env::var_os("HOME").context("RESTRICTED: Missing home directory")?)
            .canonicalize()?;
    ensure!(
        !store.starts_with(&s.root)
            && !s.root.starts_with(&store)
            && !personal.starts_with(&s.root),
        "RESTRICTED: Choose a separate project directory"
    );
    // Pass paths as parameters. Only parsed port numbers enter policy text.
    let mut profile = PROFILE.to_string();
    for (name, value) in &s.env {
        if (name == "DB_PORT" || name.ends_with("_DB_PORT") || name == "REDIS_PORT")
            && let Ok(port) = value.parse::<u16>()
            && port != 0
        {
            profile.push_str(&format!(
                "(allow network-outbound (remote tcp \"localhost:{port}\"))\n"
            ));
        }
    }
    let mut cmd = vec![LAUNCHER.to_string()];
    // Only the ephemeral port reserved by Esfumo is reachable. Ignore
    // user-provided ELASTICSEARCH_PORT values and fixed process ports.
    if search::enabled(&s.spec)
        && let Some(port) = s.ports.get("elasticsearch")
    {
        profile.push_str(&format!(
            "(allow network-outbound (remote tcp \"localhost:{port}\"))\n"
        ));
        // Lucene resolves each ancestor of its session directory. Allow stat,
        // without granting directory listings or reads of sibling sessions.
        cmd.extend([
            "-D".into(),
            format!("SESSIONS={}", store.join("sessions").display()),
        ]);
        profile.push_str("(allow file-read-metadata (literal (param \"PERSONAL\")) (literal (param \"STORE\")) (literal (param \"SESSIONS\")))\n");
    }
    for (name, path) in [
        ("PERSONAL", personal),
        ("ROOT", s.root.clone()),
        ("SESSION", dir.canonicalize()?),
        ("RUNTIMES", store.join("runtimes").canonicalize()?),
        ("RT_LINK", store.join("runtimes")),
        ("STORE", store.clone()),
    ] {
        let path = path
            .to_str()
            .context("RESTRICTED: Unsupported path encoding")?;
        cmd.extend(["-D".into(), format!("{name}={path}")]);
    }
    // A structured test report is a private temporary file allocated by Esfumo.
    for path in args.iter().map(|arg| {
        Path::new(
            arg.strip_prefix("--junitxml=")
                .or_else(|| arg.strip_prefix("--outputFile="))
                .unwrap_or(arg),
        )
    }) {
        if path
            .file_name()
            .and_then(|p| p.to_str())
            .is_some_and(|p| p.starts_with("junit-") && p.ends_with(".xml"))
            && !path.is_symlink()
            && path.is_file()
            && let Ok(p) = path.canonicalize()
            && p.parent() == Some(store.join("cache").as_path())
        {
            // PHPUnit verifies the parent directory before opening its report.
            profile.push_str("(allow file-read-metadata (literal (param \"REPORT_DIR\")))\n(allow file-read* file-write* (literal (param \"REPORT\")))\n");
            cmd.extend([
                "-D".into(),
                format!("REPORT_DIR={}", store.join("cache").display()),
            ]);
            cmd.extend(["-D".into(), format!("REPORT={}", p.display())]);
            break;
        }
    }
    cmd.extend(["-p".into(), profile]);
    cmd.extend(args);
    Ok(cmd)
}
