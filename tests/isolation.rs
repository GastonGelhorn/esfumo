//! All fixtures run with independent stores, local addresses and synthetic data.
use serde_json::{Value, json};
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::{Builder, TempDir};

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        let temp = Builder::new().prefix("es7-").tempdir_in("/tmp").unwrap();
        let runtimes = std::env::var_os("ESFUMO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".esfumo"))
            .join("runtimes");
        fs::create_dir(temp.path().join("store")).unwrap();
        if runtimes.is_dir() {
            symlink(runtimes, temp.path().join("store/runtimes")).unwrap();
        }
        for name in ["one", "two", "personal"] {
            fs::create_dir(temp.path().join(name)).unwrap();
        }
        Self(temp)
    }
    fn dir(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }
    fn command(&self, name: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_esfumo"));
        c.env("ESFUMO_HOME", self.dir("store"))
            .env("HOME", self.dir("personal"))
            .env("ESFUMO_AGENT", name)
            .current_dir(self.dir(name));
        c
    }
    fn ok(&self, name: &str, args: &[&str]) -> Value {
        let out = self.command(name).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{name} {args:?}: {} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn err(&self, name: &str, args: &[&str], expected: &str) {
        let out = self.command(name).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        let result: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(result["error"]["code"], expected, "{result}");
    }
    fn up(&self, name: &str, spec: Value) -> PathBuf {
        fs::write(self.dir(name).join("spec.json"), spec.to_string()).unwrap();
        let result = self.ok(name, &["up", "--spec", "spec.json"]);
        self.dir("store/sessions")
            .join(result["id"].as_str().unwrap())
    }
    fn php(&self, name: &str, code: &str) -> String {
        self.ok(name, &["run", "--json", "--", "php", "-r", code])["stdout"]
            .as_str()
            .unwrap()
            .trim()
            .to_owned()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for name in ["one", "two"] {
            let _ = self.command(name).arg("down").output();
        }
        let _ = self.command("one").arg("gc").output();
    }
}

#[test]
fn explicit_ids_do_not_transfer_ownership() {
    let f = Fixture::new();
    let dir = f.up("one", json!({"services":{"db":{"type":"sqlite"}}}));
    let id = dir.file_name().unwrap().to_str().unwrap();
    for cmd in ["up", "down", "snapshot", "restore", "reset", "logs"] {
        f.err("two", &["--session", id, cmd], "WORKSPACE_BUSY");
    }
    f.err(
        "two",
        &["--session", id, "run", "--", "/usr/bin/true"],
        "WORKSPACE_BUSY",
    );
    assert_eq!(
        f.ok("two", &["--session", id, "context"])["session"],
        "busy"
    );
    f.ok("one", &["--session", id, "down"]);
    assert!(!dir.exists());
}

#[test]
fn restricted_refuses_unsafe_settings_and_downgrades() {
    let f = Fixture::new();
    let env = f.dir("one/.env");
    fs::write(
        f.dir("one/spec.json"),
        r#"{"restricted":true,"processes":{"db":{"command":["sleep","5"],"port":8000}}}"#,
    )
    .unwrap();
    f.err("one", &["up", "--spec", "spec.json"], "RESTRICTED");
    for line in ["APP_ENV=production", "DB_HOST=external.invalid"] {
        fs::write(&env, line).unwrap();
        f.err("one", &["up", "--restricted"], "UNSAFE_DATABASE");
    }
    fs::remove_file(&env).unwrap();
    fs::write(
        f.dir("one/spec.json"),
        r#"{"restricted":true,"env":{"DB_PORT":"8900"}}"#,
    )
    .unwrap();
    f.err("one", &["up", "--spec", "spec.json"], "UNSAFE_DATABASE");
    f.ok("one", &["up"]);
    f.err(
        "one",
        &["--restricted", "run", "--", "/usr/bin/true"],
        "SPEC_CONFLICT",
    );
    f.ok("one", &["down"]);
    f.ok("one", &["up", "--restricted"]);
    fs::write(env, "APP_ENV=production").unwrap();
    f.err("one", &["run", "--", "/usr/bin/true"], "UNSAFE_DATABASE");
    f.ok("one", &["down"]);
}

#[test]
fn restricted_commands_block_unmanaged_network_and_sensitive_paths() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(f.dir("one/.env"), "PRIVATE_TOKEN=example").unwrap();
    fs::write(f.dir("personal/private"), "forbidden").unwrap();
    fs::write(f.dir("one/regular"), "allowed").unwrap();
    let other = f.up("two", json!({}));
    let script = format!(
        r#"set -e
        /bin/cat regular > result
        /bin/cat .env && exit 1
        /bin/cat ../personal/private && exit 2
        /bin/cat '{}/session.json' && exit 3
        /usr/bin/touch ../two/escaped && exit 4
        /usr/bin/nc -z -w 1 127.0.0.1 {port} && exit 5
        /bin/cat result"#,
        other.display()
    );
    let v = f.ok(
        "one",
        &[
            "--restricted",
            "run",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            &script,
        ],
    );
    assert_eq!(v["stdout"], "allowed");
    assert!(!f.dir("two/escaped").exists());
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "native macOS downloads"]
fn restricted_http_and_test_runner() {
    let f = Fixture::new();
    fs::write(f.dir("one/.env"), "TEST_SECRET=no").unwrap();
    fs::write(
        f.dir("one/index.php"),
        r#"<?php echo @file_get_contents(__DIR__.'/.env') === false ? 'protected' : 'error';"#,
    )
    .unwrap();
    fs::create_dir_all(f.dir("one/vendor/bin")).unwrap();
    fs::write(
        f.dir("one/vendor/bin/phpunit"),
        r#"<?php
        if(@file_get_contents('.env')!==false)exit(12);
        if(!is_dir(dirname($argv[3])) || @scandir(dirname($argv[3]))!==false)exit(13);
        file_put_contents($argv[3],'<testsuite><testcase name="isolated"/></testsuite>');
    "#,
    )
    .unwrap();
    fs::write(f.dir("one/auth.json"), "example").unwrap();
    symlink(f.dir("one/.env"), f.dir("one/link.txt")).unwrap();
    f.up("one", json!({"restricted":true}));
    let url = f.ok("one", &["up"])["url"].as_str().unwrap().to_owned();
    let response = Command::new("/usr/bin/curl")
        .args(["-q", "--noproxy", "*", "-fsS", "--max-time", "6", &url])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&response.stdout),
        "protected",
        "{}",
        f.ok("one", &["logs"])
    );
    for path in ["/auth.json", "/link.txt", "/.env"] {
        let response = Command::new("/usr/bin/curl")
            .args([
                "-q",
                "--noproxy",
                "*",
                "-sS",
                "--max-time",
                "6",
                "-w",
                "\n%{http_code}",
                &format!("{url}{path}"),
            ])
            .output()
            .unwrap();
        assert!(response.status.success());
        let text = String::from_utf8(response.stdout).unwrap();
        let (body, code) = text.rsplit_once('\n').unwrap();
        assert!(
            matches!(code, "403" | "404")
                || (path == "/link.txt" && code == "200" && body == "protected"),
            "{path} {text}"
        );
        assert!(!body.contains("TEST_SECRET") && !body.contains("example"));
    }
    assert_eq!(f.ok("one", &["test"])["passed"], 1);
}

fn case_database(kind: &str) {
    let f = Fixture::new();
    fs::create_dir_all(f.dir("store/templates")).unwrap();
    fs::write(
        f.dir("store/templates/seed"),
        "CREATE TABLE books(id INTEGER PRIMARY KEY); INSERT INTO books VALUES (1);\n",
    )
    .unwrap();
    let spec = json!({"restricted":true,"runtime":{"php":"8.4"},"services":{"db":{"type":kind,"template":"seed"}}});
    let a = f.up("one", spec.clone());
    let b = f.up("two", spec);
    let inspect = |dir: &Path| {
        serde_json::from_slice::<Value>(&fs::read(dir.join("session.json")).unwrap()).unwrap()
    };
    let b_info = inspect(&b);
    let other = b_info["env"]["DB_DATABASE"].as_str().unwrap();
    let info = inspect(&a);
    assert_eq!(info["env"]["DB_PORT"], b_info["env"]["DB_PORT"]);
    assert_ne!(info["env"]["DB_DATABASE"], other);
    let query = |name: &str, sql: &str| {
        let code = format!(
            r#"
            $conn = new PDO(getenv('DB_CONNECTION').':host=127.0.0.1;port='.getenv('DB_PORT').';dbname='.getenv('DB_DATABASE'),getenv('DB_USERNAME'),getenv('DB_PASSWORD'));
            if ("{sql}" !== "SELECT 1") $conn->exec("{sql}");
            echo $conn->query('SELECT SUM(id) FROM books')->fetchColumn();
        "#
        );
        f.php(name, &code)
    };
    let foreign_code = format!(
        r#"
        try {{
            new PDO(getenv('DB_CONNECTION').':host=127.0.0.1;port='.getenv('DB_PORT').';dbname={other}',getenv('DB_USERNAME'),getenv('DB_PASSWORD'));
        }} catch(Throwable $e) {{ echo 'denied'; }}
    "#
    );
    assert_eq!(f.php("one", &foreign_code), "denied");
    assert_eq!(query("one", "INSERT INTO books VALUES (4)"), "5");
    assert_eq!(query("two", "INSERT INTO books VALUES (8)"), "9");
    f.err("one", &["restore"], "MISSING_SNAPSHOT");
    assert_eq!(f.ok("one", &["snapshot"])["database"], kind);
    f.ok("two", &["snapshot"]);
    assert_eq!(query("one", "DELETE FROM books WHERE id = 1"), "4");
    let checkpoint = a.join("snapshot.dump");
    let saved = fs::read(&checkpoint).unwrap();
    fs::copy(b.join("snapshot.dump"), &checkpoint).unwrap();
    f.err("one", &["restore"], "INVALID_SNAPSHOT");
    assert_eq!(query("one", "SELECT 1"), "4");
    // A valid envelope with invalid SQL makes the import fail after replacement.
    use sha2::{Digest, Sha256};
    let mut sha = Sha256::new();
    sha.update(info["env"]["DB_DATABASE"].as_str().unwrap().as_bytes());
    let bad_sql = "INVALID STATEMENT;\n";
    sha.update(bad_sql.as_bytes());
    fs::write(&checkpoint, format!("{:x}{bad_sql}", sha.finalize())).unwrap();
    f.err("one", &["restore"], "RESTORE_FAILED");
    assert_eq!(query("one", "SELECT 1"), "4");
    assert!(!a.join("rollback.dump").exists());
    fs::write(&checkpoint, saved).unwrap();
    let lease = fs::read(a.join("db.dbref")).unwrap();
    fs::copy(b.join("db.dbref"), a.join("db.dbref")).unwrap();
    f.err("one", &["reset"], "UNMANAGED_DATABASE");
    fs::write(a.join("db.dbref"), lease).unwrap();
    let mut invalid = info.clone();
    invalid["env"]["DB_HOST"] = json!("external.invalid");
    fs::write(a.join("session.json"), invalid.to_string()).unwrap();
    for op in ["snapshot", "restore", "reset"] {
        f.err("one", &[op], "UNMANAGED_DATABASE");
    }
    fs::write(a.join("session.json"), info.to_string()).unwrap();
    f.ok("one", &["restore"]);
    assert_eq!(query("one", "SELECT 1"), "5");
    f.ok("one", &["reset"]);
    assert_eq!(query("one", "SELECT 1"), "1");
    assert_eq!(query("two", "SELECT 1"), "9");
    // Model an interruption after saving the old database and before cleanup.
    fs::copy(&checkpoint, a.join("rollback.dump")).unwrap();
    f.err("one", &["reset"], "RECOVERY_REQUIRED");
    assert_eq!(
        f.ok("one", &["restore", "--rollback"])["operation"],
        "rollback"
    );
    assert_eq!(query("one", "SELECT 1"), "5");
    assert_eq!(f.ok("one", &["down"])["verified_database_releases"], 1);
    assert!(!a.exists());
    assert_eq!(query("two", "SELECT 1"), "9");
    assert_eq!(f.ok("two", &["down"])["verified_database_releases"], 1);
    assert!(!b.exists());
    f.ok("two", &["gc"]);
    // Under memory pressure the supervisor may already hold the pool lock
    // and be shutting the engine down. Do not trigger another collection.
    let pools = f.dir("store/pools");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while fs::read_dir(&pools).unwrap().next().is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(fs::read_dir(pools).unwrap().count(), 0);
}

#[test]
#[ignore = "native macOS downloads"]
fn postgresql_isolation_and_checkpoints() {
    case_database("postgresql")
}

#[test]
#[ignore = "native macOS downloads"]
fn mariadb_isolation_and_checkpoints() {
    case_database("mariadb")
}

#[test]
#[ignore = "native macOS downloads"]
fn mysql_isolation_and_checkpoints() {
    case_database("mysql")
}

#[test]
fn restricted_workers_cannot_read_local_secrets() {
    let f = Fixture::new();
    fs::write(f.dir("one/.env"), "PRIVATE_TOKEN=example").unwrap();
    f.up("one",json!({
        "restricted":true,
        "processes":{"worker":{"command":["/bin/sh","-c",
            "if /bin/cat .env; then exit 1; fi; echo isolated > worker-result; exec /bin/sleep 15"]}}
    }));
    for _ in 0..50 {
        if f.dir("one/worker-result").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        fs::read_to_string(f.dir("one/worker-result"))
            .unwrap()
            .trim(),
        "isolated"
    );
}
