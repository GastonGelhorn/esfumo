//! Choose PHP defaults without inspecting application code at request time.
use crate::*;

pub fn name(spec: &Spec, root: &Path) -> &'static str {
    match spec.web.as_ref().map(|w| w.kind.as_str()) {
        Some("php-fpm") if spec.runtime.contains_key("wp-cli") => "wordpress",
        Some("php-fpm") if root.join("artisan").is_file() => "laravel",
        Some("php-fpm") => "php",
        Some("static") => "static",
        Some("proxy") => "proxy",
        _ => "task",
    }
}

fn memory_mib() -> u64 {
    let mut ram = 0u64;
    let mut size = std::mem::size_of_val(&ram);
    unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut ram as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        );
    }
    ram / 1048576
}

fn limit(ram: u64, pools: u64, cost: u64, cap: u16, pressure: i32) -> u64 {
    // Budget one quarter of RAM across registered PHP sites. Allow nested
    // requests even on constrained Macs unless the recipe explicitly caps at one.
    let budget = ram / 4 / pools.max(1) / cost;
    let cap = u64::from(cap);
    if pressure >= 2 {
        cap.min(2)
    } else {
        budget.max(2).min(cap)
    }
}

pub fn configure(home: &Path, dir: &Path, session: &Session) -> Result<()> {
    let web = session.spec.web.as_ref().context("Missing PHP recipe")?;
    if web.opcache_file_only == Some(true) {
        let path = dir.join("opcache");
        if !path.try_exists()? {
            fs::create_dir(&path)?;
        }
        ensure!(
            path.symlink_metadata()?.is_dir(),
            "INVALID_PATH: Unsafe OPcache directory"
        );
    }
    let (cost, default_cap, idle) = match name(&session.spec, &session.root) {
        "laravel" => (128, 4, 4),
        "wordpress" => (96, 4, 4),
        _ => (64, 2, 2),
    };
    let pools = fs::read_dir(home.join("sessions"))?
        .flatten()
        .filter(|e| e.path().join("fpm-ini").is_dir())
        .count() as u64;
    let pressure = state::pressure();
    let workers = limit(
        memory_mib(),
        pools,
        cost,
        web.max_children.unwrap_or(default_cap),
        pressure,
    );
    let timeout = if pressure >= 2 { 1 } else { idle };
    let prefix = strpath(dir);
    fs::write(
        dir.join("fpm.conf"),
        format!(
            r#"[global]
daemonize = no
error_log = {prefix}/fpm.log
[esfumo]
listen = {prefix}/php.sock
listen.mode = 0600
pm = ondemand
pm.max_children = {workers}
pm.process_idle_timeout = {timeout}s
pm.max_requests = 200
clear_env = no
catch_workers_output = yes
"#
        ),
    )?;
    atomic(&dir.join("workers.json"), &workers)
}

/// Limit HTTP workers to optional modules declared by Composer and the recipe.
/// An incomplete manifest keeps the catalog configuration intact.
pub fn extensions(session: &Session, dir: &Path, env: &mut Vars) -> Result<()> {
    let web = session.spec.web.as_ref().unwrap();
    let extra = web.extensions.as_deref().unwrap_or_default();
    if extra.iter().any(|e| e == "all") || session.spec.env.contains_key("PHPRC") {
        return Ok(());
    }
    let root = &session.root;
    #[derive(Deserialize)]
    struct Requirements {
        #[serde(default)]
        require: Vars,
        #[serde(default, rename = "require-dev")]
        dev: Vars,
    }
    #[derive(Deserialize)]
    struct Lockfile {
        packages: Vec<Requirements>,
        #[serde(default, rename = "packages-dev")]
        dev: Vec<Requirements>,
    }
    let (Ok(manifest), Ok(lockfile)) = (
        read_json::<Requirements>(&root.join("composer.json")),
        fs::read(root.join("composer.lock"))
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice::<Lockfile>(&bytes)?)),
    ) else {
        return Ok(());
    };
    let mut needed = std::collections::BTreeSet::<String>::from_iter(extra.iter().cloned());
    let packages = lockfile.packages.iter().chain(&lockfile.dev);
    for name in manifest
        .require
        .keys()
        .chain(manifest.dev.keys())
        .chain(packages.flat_map(|p| p.require.keys()))
    {
        if let Some(module) = name.strip_prefix("ext-") {
            needed.insert(module.replace('-', "_"));
        }
    }
    let db = fs::read_to_string(root.join("config/database.php")).unwrap_or_default();
    if db.contains("Redis::")
        || session.versions.contains_key("phpredis-src")
        || session.spec.services.values().any(|s| s.kind == "redis")
        || [
            "CACHE_STORE",
            "REDIS_CLIENT",
            "QUEUE_CONNECTION",
            "SESSION_DRIVER",
        ]
        .iter()
        .any(|k| env.get(*k).is_some_and(|v| v.contains("redis")))
    {
        needed.insert("redis".into());
    }
    if session
        .spec
        .services
        .values()
        .any(|s| s.kind == "postgresql")
        || env
            .iter()
            .any(|(k, v)| k.ends_with("DB_CONNECTION") && v == "pgsql")
    {
        needed.extend(["pgsql".into(), "pdo_pgsql".into()]);
    }
    if env.get("CACHE_STORE").is_some_and(|s| s == "memcached") {
        needed.insert("memcached".into());
    }
    if needed.contains("redis") || needed.contains("memcached") {
        needed.insert("igbinary".into());
    }
    let original = fs::read_to_string(&env["PHPRC"])?;
    let mut output = String::new();
    for line in original.lines() {
        if let Some(path) = line.strip_prefix("extension=") {
            let name = Path::new(path.trim_matches('"'))
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if !needed.contains(name) {
                continue;
            }
        }
        output.push_str(line);
        output.push('\n');
    }
    let ini = dir.join("web.ini");
    fs::write(&ini, output)?;
    env.insert("PHPRC".into(), strpath(&ini));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workers_adapt_to_memory_load_and_overrides() {
        assert_eq!(limit(8192, 10, 128, 4, 1), 2);
        assert_eq!(limit(16384, 10, 128, 4, 1), 3);
        assert_eq!(limit(49152, 10, 128, 4, 1), 4);
        assert_eq!(limit(49152, 10, 128, 4, 2), 2);
        assert_eq!(limit(49152, 1, 128, 1, 1), 1);
    }
}
