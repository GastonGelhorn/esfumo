//! Tenant-scoped logical checkpoints. Never run a dump or restore as admin.
//! A replacement and its digest share a single atomically published file.
use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

fn digest(file: &mut File, user: &str) -> Result<String> {
    let mut sha = Sha256::new();
    sha.update(user.as_bytes());
    let mut block = [0; 65536];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        sha.update(&block[..n]);
    }
    Ok(format!("{:x}", sha.finalize()))
}

fn open(path: &Path, user: &str) -> Result<File> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("MISSING_SNAPSHOT: No private checkpoint in this session")?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.mode() & 0o077 == 0 && m.len() > 64,
        "INVALID_SNAPSHOT: Expected a private checkpoint"
    );
    let mut expected = [0; 64];
    f.read_exact(&mut expected)?;
    ensure!(
        digest(&mut f, user)?.as_bytes() == expected,
        "INVALID_SNAPSHOT: Checkpoint does not match"
    );
    f.seek(SeekFrom::Start(64))?;
    Ok(f)
}

struct Client<'a> {
    pool: &'a Pool,
    user: &'a str,
    password: &'a str,
}
impl Client<'_> {
    fn command(&self, dump: bool) -> Command {
        let name = match (self.pool.kind.as_str(), dump) {
            ("postgresql", true) => "pg_dump",
            ("postgresql", false) => "psql",
            ("mysql", true) => "mysqldump",
            ("mysql", false) => "mysql",
            (_, true) => "mariadb-dump",
            _ => "mariadb",
        };
        let mut c = Command::new(self.pool.base.join("bin").join(name));
        c.env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if self.pool.pg() {
            c.env("PGPASSWORD", self.password)
                .env("PGCONNECT_TIMEOUT", "5");
            if dump {
                c.args(["--no-owner", "--no-acl", "--lock-wait-timeout=5000"]);
            } else {
                c.args([
                    "-X",
                    "--set=ON_ERROR_STOP=on",
                    "--single-transaction",
                    "-f",
                    "-",
                ]);
            }
            c.args([
                "-h",
                "127.0.0.1",
                "-p",
                &self.pool.port.to_string(),
                "-U",
                self.user,
            ]);
        } else {
            c.env("MYSQL_PWD", self.password).args([
                "--no-defaults",
                "--protocol=tcp",
                "-h",
                "127.0.0.1",
                "-P",
                &self.pool.port.to_string(),
                "-u",
                self.user,
            ]);
            if dump {
                c.args([
                    "--single-transaction",
                    "--quick",
                    "--hex-blob",
                    "--routines",
                    "--events",
                    "--triggers",
                ]);
                if self.pool.kind == "mysql" {
                    c.args(["--no-tablespaces", "--set-gtid-purged=OFF"]);
                }
            } else {
                c.args(["--connect-timeout=5", "--binary-mode", "--local-infile=0"]);
            }
        }
        c.arg(self.user);
        c
    }

    fn run(command: &mut Command) -> Result<bool> {
        let start = Instant::now();
        let mut child = command.spawn()?;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status.success());
            }
            if start.elapsed() >= Duration::from_secs(300) {
                let _ = child.kill();
                child.wait()?;
                bail!("TIMEOUT: Checkpoint client exceeded five minutes");
            }
            pause(10);
        }
    }

    fn dump(&self, target: &Path) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(target.parent().unwrap())?;
        tmp.write_all(&[0; 64])?;
        ensure!(
            Self::run(self.command(true).stdout(tmp.as_file().try_clone()?))?
                && tmp.as_file().metadata()?.len() > 64,
            "SNAPSHOT_FAILED: Database export failed"
        );
        tmp.seek(SeekFrom::Start(64))?;
        let checksum = digest(tmp.as_file_mut(), self.user)?;
        tmp.rewind()?;
        tmp.write_all(checksum.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(target)?;
        Ok(())
    }

    fn replace(&self, dir: &Path, source: Option<File>) -> Result<()> {
        let name = self.user;
        let sql = if self.pool.pg() {
            format!(
                "DROP DATABASE IF EXISTS {name} WITH (FORCE);\n{}",
                pg_database(name)
            )
        } else {
            format!("DROP DATABASE IF EXISTS {name}; CREATE DATABASE {name};")
        };
        self.pool.admin(dir, &sql)?;
        if let Some(file) = source {
            ensure!(
                Self::run(self.command(false).stdin(file))?,
                "RESTORE_FAILED: Database import failed"
            );
        }
        Ok(())
    }
}

pub(super) fn initial(pool: &Pool, dir: &Path, user: &str, password: &str) -> Result<()> {
    Client {
        pool,
        user,
        password,
    }
    .dump(&dir.join("initial.dump"))
}

pub fn execute(dir: &Path, s: &Session, action: &Action) -> Result<Value> {
    let home = dir
        .parent()
        .and_then(Path::parent)
        .context("Invalid session directory")?;
    let file = dir.join("db.dbref");
    let unmanaged = "UNMANAGED_DATABASE: Expected the session's managed database";
    ensure!(
        s.spec.backend == "native"
            && file
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.nlink() == 1),
        "{unmanaged}"
    );
    let (key, user): (String, String) = read_json(&file)?;
    ensure!(spec::name_ok(&key) && tenant_name(&user), "{unmanaged}");
    let _guard = lock(home, &key)?;
    let pool_path = pool_dir(home, &key);
    let meta = pool_path.join("pool");
    ensure!(
        !pool_path.is_symlink() && pool_path.join(".owned").is_file() && !meta.is_symlink(),
        "{unmanaged}"
    );
    let pool: Pool = read_json(&meta)?;
    let service = &s.spec.services["db"];
    let env = |name: &str| s.env.get(name).map(String::as_str).unwrap_or("");
    ensure!(
        pool.kind == service.kind
            && pool.base == runtime::path(home, &s.versions, &service.kind)?
            && pool.owners.get(&user) == Some(&s.id)
            && pool.tenants.contains(&user)
            && env("DB_HOST") == "127.0.0.1"
            && env("DB_PORT") == pool.port.to_string()
            && env("DB_CONNECTION") == if pool.pg() { "pgsql" } else { "mysql" }
            && ["DB_USERNAME", "DB_USER", "DB_DATABASE", "DB_NAME"]
                .iter()
                .all(|v| env(v) == user)
            && ["DATABASE_URL", "DB_URL", "DB_SOCKET"]
                .iter()
                .all(|v| env(v).is_empty())
            && !env("DB_PASSWORD").is_empty(),
        "{unmanaged}"
    );
    ensure!(
        identity(&pool_path.join("engine.unit")).is_some_and(|id| id.alive()),
        "DB_UNAVAILABLE: Engine stopped"
    );
    let client = Client {
        pool: &pool,
        user: &user,
        password: env("DB_PASSWORD"),
    };
    let checkpoint = dir.join("snapshot.dump");
    let rescue = dir.join("rollback.dump");
    let op = match action {
        Action::Snapshot => {
            client.dump(&checkpoint)?;
            "snapshot"
        }
        Action::Restore { rollback: true } => {
            let previous = open(&rescue, &user)?;
            client
                .replace(&pool_path, Some(previous))
                .context("RECOVERY_REQUIRED: Rollback failed. Keep the session open")?;
            fs::remove_file(rescue)?;
            "rollback"
        }
        Action::Restore { rollback: false } | Action::Reset => {
            let restore = matches!(action, Action::Restore { .. });
            let source = if restore {
                Some(open(&checkpoint, &user)?)
            } else if service.template.is_some() {
                Some(open(&dir.join("initial.dump"), &user)?)
            } else {
                None
            };
            ensure!(
                !rescue.try_exists()?,
                "RECOVERY_REQUIRED: Inspect previous rollback.dump before replacing data"
            );
            client.dump(&rescue)?;
            let previous = open(&rescue, &user)?;
            if client.replace(&pool_path, source).is_err() {
                client.replace(&pool_path,Some(previous))
                    .context("RECOVERY_REQUIRED: Restore failed. Preserve rollback.dump before closing this session")?;
                fs::remove_file(rescue)?;
                bail!("RESTORE_FAILED: Previous data restored")
            }
            fs::remove_file(rescue)?;
            if restore { "restore" } else { "reset" }
        }
        _ => unreachable!(),
    };
    Ok(json!({"operation":op,"id":s.id,"database":pool.kind}))
}
