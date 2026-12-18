mod checkpoint;
use crate::*;
pub use checkpoint::execute as checkpoint;
use spec::Service;
use std::io::Write;
#[derive(Serialize, Deserialize)]
struct Pool {
    kind: String,
    base: PathBuf,
    port: u16,
    admin: String,
    tenants: Vec<String>,
    #[serde(default)]
    owners: BTreeMap<String, String>,
    idle: u64,
    dedicated: bool,
}
impl Pool {
    fn pg(&self) -> bool {
        self.kind == "postgresql"
    }
    fn admin(&self, dir: &Path, sql: &str) -> Result<()> {
        self.admin_query(dir, sql).map(|_| ())
    }
    fn admin_query(&self, dir: &Path, sql: &str) -> Result<Vec<u8>> {
        let mut c = if self.pg() {
            let mut c = Command::new(self.base.join("bin/psql"));
            c.env_clear()
                .env("PGPASSWORD", &self.admin)
                .env("PGCONNECT_TIMEOUT", "5")
                .env("PGOPTIONS", "-c lock_timeout=5000")
                .args([
                    "-XAtq",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-h",
                    &strpath(dir),
                    "-p",
                    &self.port.to_string(),
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                ]);
            c
        } else {
            let mut c = Command::new(self.base.join("bin").join(if self.kind == "mysql" {
                "mysql"
            } else {
                "mariadb"
            }));
            c.env_clear()
                .env("MYSQL_PWD", &self.admin)
                .args([
                    "--no-defaults",
                    "--protocol=socket",
                    "--connect-timeout=5",
                    "--init-command=SET SESSION lock_wait_timeout=5",
                    "-NB",
                    "-u",
                    "root",
                    "-S",
                ])
                .arg(dir.join("db.sock"));
            c
        };
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(sql.as_bytes())?;
        let out = child.wait_with_output()?;
        ensure!(
            out.status.success(),
            "DB_FAILED: {}",
            String::from_utf8_lossy(&out.stderr).replace(&self.admin, "***")
        );
        Ok(out.stdout)
    }
    fn start(&self, d: &Path) -> Result<()> {
        let data = d.join("data");
        let mut env = Vars::new();
        env.insert("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into());
        env.insert("LC_ALL".into(), "C".into());
        env.insert("HOME".into(), strpath(d));
        let base = &self.base;
        let argv = if self.pg() {
            let pw = d.join("pw");
            fs::write(&pw, &self.admin)?;
            checked(
                Command::new(base.join("bin/initdb"))
                    .env_clear()
                    .envs(&env)
                    .args([
                        "-A",
                        "scram-sha-256",
                        "-U",
                        "postgres",
                        "-E",
                        "UTF8",
                        "--no-sync",
                        "--pwfile",
                    ])
                    .arg(&pw)
                    .arg("-D")
                    .arg(&data),
            )?;
            fs::remove_file(pw)?;
            vec![
                strpath(&base.join("bin/postgres")),
                "-D".into(),
                strpath(&data),
                "-k".into(),
                strpath(d),
                "-h".into(),
                "127.0.0.1".into(),
                "-p".into(),
                self.port.to_string(),
                "-c".into(),
                "shared_buffers=32MB".into(),
            ]
        } else {
            let mysql = self.kind == "mysql";
            let server = base.join(if mysql { "bin/mysqld" } else { "bin/mariadbd" });
            let init = if mysql {
                server.clone()
            } else {
                base.join("scripts/mariadb-install-db")
            };
            let home = d
                .parent()
                .and_then(Path::parent)
                .context("Invalid pool directory")?;
            let seed_id = format!("seed-{}", key(&base.canonicalize()?));
            let _guard = lock(home, &seed_id)?;
            let seed = home.join("templates").join(format!(".{seed_id}"));
            // Only clone a pristine catalog produced by a completed installer. Never clone a live datadir.
            if !seed.is_dir() {
                let temp = tempfile::Builder::new()
                    .prefix(".seed-")
                    .tempdir_in(home.join("templates"))?;
                let mut c = Command::new(init);
                c.current_dir(base)
                    .env_clear()
                    .envs(&env)
                    .args(["--no-defaults", "--basedir=."])
                    .arg(format!("--datadir={}", temp.path().display()));
                if mysql {
                    c.arg("--initialize-insecure");
                } else {
                    c.args(["--auth-root-authentication-method=normal", "--skip-test-db"]);
                }
                checked(&mut c)?;
                fs::rename(temp.path(), &seed)?;
            }
            ensure!(
                !seed.is_symlink(),
                "INVALID_TEMPLATE: Expected managed seed directory"
            );
            checked(Command::new("/bin/cp").arg("-cR").arg(&seed).arg(&data))?;
            if mysql && data.join("auto.cnf").is_file() {
                fs::remove_file(data.join("auto.cnf"))?;
            }
            let bootstrap = d.join("init.sql");
            fs::write(
                &bootstrap,
                format!(
                    "DROP USER IF EXISTS 'root'@'127.0.0.1', 'root'@'::1', ''@'localhost';\nALTER USER 'root'@'localhost' IDENTIFIED BY '{}';\n",
                    self.admin
                ),
            )?;
            let mut args = vec![
                strpath(&server),
                "--no-defaults".into(),
                format!("--basedir={}", base.display()),
                format!("--datadir={}", data.display()),
                format!("--socket={}", d.join("db.sock").display()),
                format!("--pid-file={}", d.join("server.pid").display()),
                format!("--init-file={}", bootstrap.display()),
                "--bind-address=127.0.0.1".into(),
                format!("--port={}", self.port),
                "--innodb-buffer-pool-size=64M".into(),
                "--skip-log-bin".into(),
                "--performance-schema=OFF".into(),
            ];
            if mysql {
                args.push("--mysqlx=OFF".into())
            }
            args
        };
        let id = Unit::new(d, &env, argv).launch(d, "engine")?;
        ready(id, || {
            probe(self.port, None) && self.admin(d, "SELECT 1;").is_ok()
        })?;
        if self.pg() {
            self.admin(
                d,
                "REVOKE CONNECT ON DATABASE postgres, template1 FROM PUBLIC;",
            )?;
        }
        Ok(())
    }
    fn issue(&mut self, dir: &Path, user: &str, password: &str, owner: &str) -> Result<()> {
        self.tenants.push(user.into());
        self.owners.insert(user.into(), owner.into());
        atomic(&dir.join("pool"), self)?;
        let sql = if self.pg() {
            format!(
                "CREATE ROLE {user} LOGIN PASSWORD '{password}';\n{}",
                pg_database(user)
            )
        } else {
            format!(
                "CREATE DATABASE {user}; CREATE USER '{user}'@'127.0.0.1' IDENTIFIED BY '{password}'; GRANT ALL ON {user}.* TO '{user}'@'127.0.0.1';"
            )
        };
        self.admin(dir, &sql)
            .map_err(|e| anyhow::anyhow!("{}", e.to_string().replace(password, "***")))
    }
}
fn pg_database(user: &str) -> String {
    format!(
        "CREATE DATABASE {user} OWNER {user} ALLOW_CONNECTIONS false;\n\
        REVOKE CONNECT ON DATABASE {user} FROM PUBLIC;\n\
        ALTER DATABASE {user} WITH ALLOW_CONNECTIONS true;\n"
    )
}
fn tenant_name(s: &str) -> bool {
    s.len() == 20 && s.starts_with("ef") && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn pool_dir(home: &Path, key: &str) -> PathBuf {
    home.join("pools").join(key)
}
pub fn attach(h: &Path, d: &Path, s: &Service, name: &str, env: &mut Vars) -> Result<()> {
    let user = format!("ef{}", &token()[..18]);
    let password = token();
    let prefix = if name == "db" || name == "redis" || name == "cache" {
        if s.kind == "redis" {
            "REDIS".into()
        } else {
            "DB".into()
        }
    } else {
        format!("{}_DB", name.to_uppercase())
    };
    let mut set = |k: &str, v: &str| {
        env.insert(format!("{prefix}_{k}"), v.into());
    };
    let template = s.template.as_ref().map(|t| h.join("templates").join(t));
    if let Some(t) = &template {
        runtime::room(h)?;
        ensure!(t.is_file(), "MISSING_TEMPLATE: {}", t.display());
    }
    if s.kind == "sqlite" {
        let f = d.join(format!("{name}.sqlite"));
        if let Some(t) = template {
            fs::copy(t, &f)?;
            if name == "db" {
                fs::copy(&f, d.join("initial.sqlite"))?;
            }
        } else {
            File::create(&f)?;
        }
        set("CONNECTION", "sqlite");
        set("DATABASE", &strpath(&f));
        return Ok(());
    }
    let pkg = runtime::select(&s.kind, &s.line())?;
    let base = pkg.path(h);
    if s.kind == "redis" {
        let p = port()?;
        let cfg = d.join(format!("{name}.conf"));
        fs::write(
            &cfg,
            format!("bind 127.0.0.1\nport {p}\nrequirepass {password}\nsave \"\"\nappendonly no\n"),
        )?;
        let id = Unit::new(
            d,
            &Vars::new(),
            vec![strpath(&base.join("bin/redis-server")), strpath(&cfg)],
        )
        .launch(d, &format!("redis-{name}"))?;
        ready(id, || probe(p, None))?;
        set("HOST", "127.0.0.1");
        set("PORT", &p.to_string());
        set("PASSWORD", &password);
        return Ok(());
    }
    let mut k = key(&base);
    if s.dedicated {
        k += &user[..8]
    }
    let _guard = lock(h, &k)?;
    let dir = pool_dir(h, &k);
    let meta = dir.join("pool");
    let mut pool = if meta.exists() {
        ensure!(
            dir.join(".owned").is_file() && !dir.is_symlink(),
            "FOREIGN_DIRECTORY"
        );
        let pool: Pool = read_json(&meta)?;
        ensure!(
            identity(&dir.join("engine.unit")).is_some_and(|id| id.alive()),
            "DB_UNAVAILABLE: Engine stopped"
        );
        pool
    } else {
        runtime::room(h)?;
        if dir.exists() {
            ensure!(
                dir.join(".owned").is_file(),
                "FOREIGN_DIRECTORY: Refusing to remove unrelated data"
            );
            stop_all(&dir)?;
            fs::remove_dir_all(&dir)?;
        }
        fs::create_dir(&dir)?;
        File::create(dir.join(".owned"))?;
        let pool = Pool {
            kind: s.kind.clone(),
            base,
            port: port()?,
            admin: token(),
            tenants: vec![],
            owners: BTreeMap::new(),
            idle: now(),
            dedicated: s.dedicated,
        };
        if let Err(e) = pool.start(&dir) {
            let _ = stop_all(&dir);
            return Err(e.context(format!("DB_START: See {}/engine.log", dir.display())));
        }
        pool
    };
    atomic(&d.join(format!("{name}.dbref")), &(&k, &user))?;
    let session_id = d.file_name().unwrap().to_string_lossy();
    pool.issue(&dir, &user, &password, &session_id)?;
    set("CONNECTION", if pool.pg() { "pgsql" } else { "mysql" });
    set("HOST", "127.0.0.1");
    set("PORT", &pool.port.to_string());
    set("NAME", &user);
    set("DATABASE", &user);
    set("USER", &user);
    set("USERNAME", &user);
    set("PASSWORD", &password);
    if let Some(t) = template {
        let mut c = Command::new(pool.base.join("bin").join(match s.kind.as_str() {
            "postgresql" => "psql",
            "mysql" => "mysql",
            _ => "mariadb",
        }));
        c.env_clear().stdin(File::open(t)?);
        if pool.pg() {
            c.env("PGPASSWORD", &password).args([
                "-X",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                "127.0.0.1",
                "-p",
                &pool.port.to_string(),
                "-U",
                &user,
                &user,
            ]);
        } else {
            c.env("MYSQL_PWD", &password).args([
                "--no-defaults",
                "-h",
                "127.0.0.1",
                "-P",
                &pool.port.to_string(),
                "-u",
                &user,
                &user,
            ]);
        }
        checked(&mut c)?;
        if name == "db" {
            checkpoint::initial(&pool, d, &user, &password)?;
        }
    }
    Ok(())
}
pub fn release(h: &Path, d: &Path) -> Result<usize> {
    let mut verified = 0;
    for entry in fs::read_dir(d)? {
        let f = entry?.path();
        if f.extension().is_none_or(|e| e != "dbref") {
            continue;
        }
        use std::os::unix::fs::MetadataExt;
        ensure!(
            f.symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.nlink() == 1),
            "UNMANAGED_DATABASE: Invalid lease file"
        );
        let (k, user): (String, String) = read_json(&f)?;
        ensure!(spec::name_ok(&k) && tenant_name(&user), "Invalid lease");
        let _guard = lock(h, &k)?;
        let dir = pool_dir(h, &k);
        let meta = dir.join("pool");
        if !meta.try_exists()? {
            continue;
        }
        ensure!(
            !dir.is_symlink() && !meta.is_symlink() && dir.join(".owned").is_file(),
            "FOREIGN_DIRECTORY: Invalid database pool"
        );
        let mut pool: Pool = read_json(&meta)?;
        if !pool.tenants.contains(&user) {
            continue;
        }
        let owner = d.file_name().unwrap().to_string_lossy();
        ensure!(
            match pool.owners.get(&user) {
                Some(id) => id == &owner,
                // Prior releases recorded the generated local user only in the session.
                None => read_json::<Session>(&d.join("session.json")).is_ok_and(|s| s.id == owner
                    && s.env
                        .iter()
                        .any(|(k, v)| (k == "DB_USERNAME" || k.ends_with("_DB_USERNAME"))
                            && v == &user)),
            },
            "UNMANAGED_DATABASE: Invalid session lease"
        );
        if !identity(&dir.join("engine.unit")).is_some_and(|i| i.alive()) {
            if pool.tenants.len() == 1 {
                stop_all(&dir)?;
                fs::remove_dir_all(&dir)?;
                verified += 1;
                continue;
            }
            supervise(&dir)?;
            let id =
                identity(&dir.join("engine.unit")).context("DB_UNAVAILABLE: Engine stopped")?;
            ready(id, || pool.admin(&dir, "SELECT 1;").is_ok())?;
        }
        let sql = if pool.pg() {
            format!(
                "DROP DATABASE IF EXISTS {user} WITH (FORCE);\nDROP ROLE IF EXISTS {user};\n\
                SELECT (SELECT COUNT(*) FROM pg_database WHERE datname='{user}') + (SELECT COUNT(*) FROM pg_roles WHERE rolname='{user}');"
            )
        } else {
            format!(
                "DROP DATABASE IF EXISTS {user}; DROP USER IF EXISTS '{user}'@'127.0.0.1'; \
                    SELECT (SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='{user}') + (SELECT COUNT(*) FROM mysql.user WHERE user='{user}');"
            )
        };
        let remaining = pool.admin_query(&dir, &sql)?;
        ensure!(
            remaining.trim_ascii() == b"0",
            "DB_CLEANUP_FAILED: Database or role remains"
        );
        verified += 1;
        pool.owners.remove(&user);
        pool.tenants.retain(|u| u != &user);
        pool.idle = now();
        atomic(&meta, &pool)?;
        if pool.tenants.is_empty() && pool.dedicated {
            stop_all(&dir)?;
            fs::remove_dir_all(dir)?;
        }
    }
    Ok(verified)
}
pub fn collect(h: &Path, force: bool) -> Result<bool> {
    let mut active = false;
    for entry in fs::read_dir(h.join("pools"))? {
        let dir = entry?.path();
        let k = dir.file_name().unwrap().to_string_lossy();
        let Ok(_guard) = try_lock(h, &k) else {
            active = true;
            continue;
        };
        if !dir.is_dir() || dir.is_symlink() || !dir.join(".owned").is_file() {
            continue;
        }
        if dir.join("pool").exists() {
            let p: Pool = read_json(&dir.join("pool"))?;
            if !p.tenants.is_empty() || (!force && now().saturating_sub(p.idle) < 60) {
                active = true;
                supervise(&dir)?;
                continue;
            }
        }
        stop_all(&dir)?;
        fs::remove_dir_all(&dir)?;
    }
    Ok(active)
}
