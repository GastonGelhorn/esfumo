use crate::*;
use semver::{Version, VersionReq};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;

#[derive(Clone, Deserialize, Serialize)]
pub struct Package {
    pub name: String,
    pub version: String,
    url: String,
    sha256: String,
}
pub fn catalog() -> Vec<Package> {
    serde_json::from_str(include_str!("../catalog.json")).unwrap()
}
pub fn matches(v: &str, req: &str) -> bool {
    let Ok(v) = Version::parse(v).or_else(|_| Version::parse(&format!("{v}.0"))) else {
        return false;
    };
    req.split('|').filter(|r| !r.trim().is_empty()).any(|r| {
        let r = r.trim().trim_start_matches('v');
        if r == "*" || r == "lts/*" {
            return true;
        }
        if r.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return v.to_string() == r || v.to_string().starts_with(&format!("{r}."));
        }
        let r = r
            .replace(" <", ", <")
            .replace(" >", ", >")
            .replace(",,", ",");
        VersionReq::parse(&r).is_ok_and(|constraint| constraint.matches(&v))
    })
}
pub fn select(name: &str, req: &str) -> Result<Package> {
    let all = catalog();
    let mut list = all
        .into_iter()
        .filter(|p| p.name == name && matches(&p.version, req))
        .collect::<Vec<_>>();
    list.sort_by_key(|p| Version::parse(&p.version).ok());
    if name == "php"
        && let Some(p) = list.iter().find(|p| p.version.starts_with("8.4."))
    {
        return Ok(p.clone());
    }
    list.into_iter()
        .next()
        .with_context(|| format!("RUNTIME_UNAVAILABLE: {name} {req}"))
}
pub fn free(home: &Path) -> Result<u64> {
    let path = std::ffi::CString::new(home.as_os_str().as_encoded_bytes())?;
    unsafe {
        let mut st = std::mem::zeroed::<libc::statvfs>();
        ensure!(
            libc::statvfs(path.as_ptr(), &mut st) == 0,
            "Cannot read disk space"
        );
        Ok(st.f_bavail as u64 * st.f_frsize)
    }
}
pub fn room(home: &Path) -> Result<()> {
    ensure!(
        free(home)? >= 10 * 1024 * 1024 * 1024,
        "LOW_DISK: Need 10 GiB of free space"
    );
    Ok(())
}
impl Package {
    pub fn path(&self, h: &Path) -> PathBuf {
        h.join("runtimes").join(format!(
            "{}-{}-{}",
            self.name,
            self.version,
            &self.sha256[..10]
        ))
    }
    fn install(&self, h: &Path) -> Result<()> {
        let dst = self.path(h);
        if dst.is_dir() {
            return Ok(());
        }
        let _lock = lock(h, &self.sha256)?;
        if dst.is_dir() {
            return Ok(());
        }
        room(h)?;
        let cache = h.join("cache").join(&self.sha256);
        let stage = tempfile::Builder::new()
            .prefix("staging-")
            .tempdir_in(h.join("runtimes"))?;
        let verify = |path: &Path| -> Result<bool> {
            let mut sha = Sha256::new();
            std::io::copy(&mut File::open(path)?, &mut sha)?;
            Ok(format!("{:x}", sha.finalize()) == self.sha256)
        };
        if !cache.is_file() || !verify(&cache)? {
            let tmp = tempfile::NamedTempFile::new_in(h.join("cache"))?;
            let status = Command::new("/usr/bin/curl")
                .args([
                    "-q",
                    "--proto",
                    "=https",
                    "--proto-redir",
                    "=https",
                    "-fsSL",
                    "--retry",
                    "2",
                    "--max-time",
                    "240",
                    "-o",
                ])
                .arg(tmp.path())
                .arg(&self.url)
                .status()?;
            ensure!(status.success(), "DOWNLOAD_FAILED: {}", self.name);
            ensure!(verify(tmp.path())?, "HASH_MISMATCH: {}", self.name);
            tmp.persist(&cache)?;
        }
        let path = stage.path();
        if self.url.ends_with(".phar") {
            fs::create_dir(path.join("bin"))?;
            let f = path.join("bin").join(if self.name == "composer" {
                "composer"
            } else {
                "wp"
            });
            fs::copy(&cache, &f)?;
            fs::set_permissions(f, fs::Permissions::from_mode(0o700))?;
        } else {
            let mut tar = Command::new("/usr/bin/tar");
            tar.arg("-xf").arg(&cache).arg("-C").arg(path);
            if self.name != "pnpm" {
                tar.arg("--strip-components=1");
            }
            ensure!(tar.status()?.success(), "UNPACK_FAILED: {}", self.name);
        }
        if self.name == "sqlite-src" {
            checked(Command::new("/usr/bin/clang").current_dir(path).args([
                "-arch",
                "arm64",
                "-O1",
                "-dynamiclib",
                "-compatibility_version",
                "9.0.0",
                "-current_version",
                "406.0.0",
                "-DSQLITE_ENABLE_FTS5",
                "-DSQLITE_ENABLE_RTREE",
                "-DSQLITE_ENABLE_COLUMN_METADATA",
                "sqlite3.c",
                "-o",
                "libsqlite3.dylib",
            ]))?;
        }
        if self.name == "php" {
            let ext = fs::read_dir(path.join("lib/php/extensions"))?
                .next()
                .context("Missing extensions")??
                .file_name();
            let dir = dst.join("lib/php/extensions").join(ext);
            let mut ini = format!(
                "variables_order=EGPCS\nmemory_limit=512M\nextension_dir=\"{}\"\n",
                dir.display()
            );
            for module in [
                "pdo_pgsql",
                "pgsql",
                "igbinary",
                "redis",
                "imagick",
                "gmp",
                "yaml",
                "apcu",
                "memcached",
            ] {
                if path
                    .join("lib/php/extensions")
                    .join(dir.file_name().unwrap())
                    .join(format!("{module}.so"))
                    .exists()
                {
                    ini += &format!("extension={module}.so\n");
                }
            }
            fs::write(path.join("php.ini"), ini)?;
        }
        fs::rename(path, &dst)?;
        Ok(())
    }
}
pub fn prepare(home: &Path, s: &Spec) -> Result<Vars> {
    let packages = spec::packages(s)
        .into_iter()
        .map(|(n, v)| select(&n, &v))
        .collect::<Result<Vec<_>>>()?;
    let missing: Vec<_> = packages.iter().filter(|p| !p.path(home).exists()).collect();
    if !missing.is_empty() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(4)
            .build()?;
        rt.block_on(async {
            let mut set = tokio::task::JoinSet::new();
            for p in missing {
                let (p, h) = (p.clone(), home.to_owned());
                set.spawn_blocking(move || p.install(&h));
            }
            while let Some(done) = set.join_next().await {
                done??;
            }
            Ok::<_, anyhow::Error>(())
        })?;
    }
    Ok(packages.into_iter().map(|p| (p.name, p.version)).collect())
}
pub fn path(home: &Path, versions: &Vars, n: &str) -> Result<PathBuf> {
    Ok(select(n, versions.get(n).with_context(|| format!("Missing {n}"))?)?.path(home))
}
pub fn environment(h: &Path, dir: &Path, root: &Path, v: &Vars) -> Result<Vars> {
    let mut env = Vars::new();
    let mut paths = Vec::new();
    for name in v.keys() {
        let base = path(h, v, name)?;
        if name == "php" {
            env.insert("PHPRC".into(), strpath(&php_ini(h, v, &base)?));
            env.insert("PHP_INI_SCAN_DIR".into(), strpath(&dir.join("ini")));
        }
        paths.push(if matches!(name.as_str(), "uv" | "pnpm") {
            base
        } else {
            base.join("bin")
        });
    }
    paths.extend(
        [
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
            "/opt/homebrew/bin",
            "/usr/local/bin",
        ]
        .map(PathBuf::from),
    );
    env.insert(
        "PATH".into(),
        std::env::join_paths(paths)?.to_string_lossy().into(),
    );
    for name in ["tmp", "home", "cache"] {
        fs::create_dir_all(dir.join(name))?;
    }
    for (k, p) in [
        ("HOME", dir.join("home")),
        ("TMPDIR", dir.join("tmp")),
        ("PWD", root.into()),
        ("XDG_CACHE_HOME", h.join("cache/tools")),
        ("UV_CACHE_DIR", h.join("cache/uv")),
        ("COMPOSER_CACHE_DIR", h.join("cache/composer")),
        ("npm_config_cache", h.join("cache/npm")),
    ] {
        env.insert(k.into(), strpath(&p));
    }
    env.insert("LANG".into(), "en_US.UTF-8".into());
    env.insert(
        "ESFUMO_SESSION".into(),
        dir.file_name().unwrap().to_string_lossy().into(),
    );
    if v.contains_key("python") {
        let venv = dir.join("venv");
        if !venv.join("bin/python").is_file() {
            checked(
                Command::new(path(h, v, "uv")?.join("uv"))
                    .env_clear()
                    .envs(&env)
                    .args(["venv", "--no-project", "--no-python-downloads", "--python"])
                    .arg(path(h, v, "python")?.join("bin/python3"))
                    .arg(&venv),
            )?;
        }
        env.insert("VIRTUAL_ENV".into(), strpath(&venv));
        env.insert("UV_PROJECT_ENVIRONMENT".into(), strpath(&venv));
        env.insert(
            "PATH".into(),
            format!("{}/bin:{}", venv.display(), env["PATH"]),
        );
    }
    Ok(env)
}
pub fn prune(h: &Path) -> Result<u64> {
    let mut blobs = Vec::new();
    for entry in fs::read_dir(h.join("cache"))? {
        let e = entry?;
        if e.file_name().len() == 64 && e.file_type()?.is_file() {
            let m = e.metadata()?;
            blobs.push((m.accessed()?, m.len(), e.path()));
        }
    }
    blobs.sort();
    let mut bytes = blobs.iter().map(|x| x.1).sum::<u64>();
    let mut removed = 0;
    for (_, size, path) in blobs {
        if bytes <= 5 * 1024 * 1024 * 1024 {
            break;
        }
        if let Ok(_guard) = try_lock(h, path.file_name().unwrap().to_str().unwrap()) {
            fs::remove_file(path)?;
            bytes -= size;
            removed += size;
        }
    }
    Ok(removed)
}

fn php_ini(h: &Path, v: &Vars, php: &Path) -> Result<PathBuf> {
    let ini = php.join("php.ini");
    if !v.contains_key("phpredis-src") {
        return Ok(ini);
    }
    let redis = path(h, v, "phpredis-src")?;
    let lz4 = path(h, v, "lz4-src")?.join("lib");
    let canonical = h.join("runtimes").canonicalize()?;
    let id = key(&php
        .canonicalize()?
        .join(key(&redis.canonicalize()?))
        .join(key(&lz4.canonicalize()?)));
    let out = canonical.join(format!("php-lz4-{id}"));
    let target = out.join("php.ini");
    if target.exists() {
        return Ok(target);
    }
    let _guard = lock(h, &id)?;
    if target.exists() {
        return Ok(target);
    }
    let stage = tempfile::tempdir_in(h.join("runtimes"))?;
    let mut cc = Command::new("/usr/bin/clang");
    cc.current_dir(&redis)
        .args([
            "-arch",
            "arm64",
            "-O1",
            "-bundle",
            "-undefined",
            "dynamic_lookup",
            "-DHAVE_REDIS_IGBINARY=1",
            "-DHAVE_REDIS_LZ4=1",
            "-DHAVE_REDIS_SESSION=1",
            "-DCOMPILE_DL_REDIS=1",
            "-I.",
            "-I",
        ])
        .arg(&lz4);
    for inc in ["", "main", "TSRM", "Zend", "ext", "ext/date/lib"] {
        cc.arg("-I").arg(php.join("include/php").join(inc));
    }
    for entry in fs::read_dir(&redis)? {
        let p = entry?.path();
        if p.extension().is_some_and(|x| x == "c") {
            cc.arg(p);
        }
    }
    cc.arg(lz4.join("lz4.c"))
        .arg(lz4.join("lz4hc.c"))
        .arg("-o")
        .arg(stage.path().join("redis.so"));
    checked(&mut cc).context("EXTENSION_BUILD: PHP Redis LZ4 requires Xcode Command Line Tools")?;
    fs::write(
        stage.path().join("php.ini"),
        fs::read_to_string(ini)?.replace(
            "extension=redis.so",
            &format!("extension=\"{}/redis.so\"", out.display()),
        ),
    )?;
    fs::rename(stage.path(), out)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn constraints_and_catalog() {
        for p in catalog() {
            assert!(p.url.starts_with("https://"));
            assert!(p.sha256.len() == 64 && p.sha256.bytes().all(|c| c.is_ascii_hexdigit()));
            assert_eq!(select(&p.name, &p.version).unwrap().sha256, p.sha256);
        }
        assert!(
            select("php", "^8.4|^8.5")
                .unwrap()
                .version
                .starts_with("8.4.")
        );
        assert!(
            select("php", ">=8.5 <8.6")
                .unwrap()
                .version
                .starts_with("8.5.")
        );
        assert!(
            select("node", "20 || 22")
                .unwrap()
                .version
                .starts_with("22.")
        );
        assert!(select("php", "8.4.0").is_err());
        assert!(select("php", "").is_err());
    }
    #[test]
    fn archive_eviction_leaves_unrelated_files_alone() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().into()).unwrap();
        let cache = store.home.join("cache");
        let archive = cache.join("b".repeat(64));
        File::create(&archive)
            .unwrap()
            .set_len(6 * 1024 * 1024 * 1024)
            .unwrap();
        fs::write(cache.join("keep"), "important").unwrap();
        assert_eq!(prune(&store.home).unwrap(), 6 * 1024 * 1024 * 1024);
        assert!(cache.join("keep").exists());
    }
}
