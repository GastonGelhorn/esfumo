//! Performance-sensitive behavior without hardware-specific timing assertions.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::symlink,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, SystemTime},
};
use tempfile::{Builder, TempDir};

struct Project(TempDir);

impl Project {
    fn new() -> Self {
        let p = Builder::new().prefix("es-").tempdir_in("/tmp").unwrap();
        fs::create_dir(p.path().join("app")).unwrap();
        Self(p)
    }

    fn home(&self) -> PathBuf {
        self.0.path().join("state")
    }

    fn file(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.path().join("app").join(name);
        fs::write(&path, body).unwrap();
        path
    }

    fn cli(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_esfumo"));
        c.current_dir(self.0.path().join("app"))
            .env("ESFUMO_HOME", self.home())
            .env("ESFUMO_AGENT", "owner");
        c
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self.cli().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if self.home().join("state.sqlite").is_file() {
            let _ = self.cli().arg("down").output();
            let _ = self.cli().arg("gc").output();
        }
    }
}

#[test]
fn fresh_context_uses_platform_hints_without_initializing_store() {
    let p = Project::new();
    p.file("package.json", r#"{"engines":{"node":"20"}}"#);
    p.file(".node-version", "v22\n");
    assert_eq!(p.run(&["inspect"])["detected"]["runtime"]["node"], "22");
    p.file(".nvmrc", "v24\n");
    assert_eq!(p.run(&["inspect"])["detected"]["runtime"]["node"], "24");
    p.file("composer.json", r#"{"require":{"php":"8.4"}}"#);
    p.file(
        "composer.lock",
        r#"{"packages":[{"name":"unrelated/php","php":"8.4"}],"platform-overrides":{"php":"8.5"}}"#,
    );
    let ctx = p.run(&["context"]);
    assert!(ctx["php"].as_str().unwrap().starts_with("8.5."));
    assert_eq!(ctx["session"], "absent");
    p.file(".php-version", "8.4");
    assert!(
        p.run(&["context"])["php"]
            .as_str()
            .unwrap()
            .starts_with("8.4.")
    );
    assert!(!p.home().exists());
}

#[test]
fn context_respects_agent_identity_and_reads_live_state_over_mcp() {
    let p = Project::new();
    let mut server = p
        .cli()
        .args(["--agent", "visitor", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut rpc = |method: &str, params: Value| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].take()
    };
    rpc("initialize", json!({"protocolVersion":"2025-03-26"}));
    let mut context = || rpc("tools/call", json!({"name":"context"}))["structuredContent"].take();
    assert_eq!(context(), p.run(&["--agent", "visitor", "context"]));
    let s = p.run(&["up"]);
    assert_eq!(context()["session"], "busy");
    let existing = p.run(&["--session", s["id"].as_str().unwrap(), "context"]);
    assert_eq!(existing["session"], "ready");
    p.run(&["down"]);
    p.file("package.json", r#"{"scripts":{"test":"touch ran"}}"#);
    let updated = context();
    assert_eq!(updated["session"], "absent");
    assert_eq!(updated["commands"]["test"], "npm run test");
    assert!(!p.0.path().join("app/ran").exists());
    drop(input);
    assert!(server.wait().unwrap().success());
}

#[test]
fn file_cache_requires_a_private_suspendable_php_session() {
    let p = Project::new();
    p.file("index.php", "<?php echo 1;");
    for invalid in [
        json!({"pool_group":"shared"}),
        json!({"suspend_after":0}),
        json!({"opcache":false}),
        json!({"type":"static"}),
        json!({"revalidate_after":1}),
    ] {
        let mut web = invalid;
        web["opcache_file_only"] = json!(true);
        p.file("spec.json", &json!({"web":web}).to_string());
        let out = p
            .cli()
            .args(["plan", "--spec", "spec.json"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"]["code"],
            "INVALID_SPEC"
        );
    }
}

#[test]
#[ignore = "native macOS downloads"]
fn private_file_cache_tracks_edits_and_is_reclaimed_on_sleep() {
    exercise_file_cache(false);
}

#[test]
#[ignore = "native macOS downloads"]
fn restricted_file_cache_tracks_edits_and_is_reclaimed_on_sleep() {
    exercise_file_cache(true);
}

fn exercise_file_cache(restricted: bool) {
    let p = Project::new();
    let runtimes = std::env::var_os("ESFUMO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".esfumo"))
        .join("runtimes");
    if runtimes.is_dir() {
        fs::create_dir(p.home()).unwrap();
        symlink(runtimes, p.home().join("runtimes")).unwrap();
    }
    let script = p.file("index.php",r#"<?php echo ini_get("opcache.file_cache_only")," ",ini_get("opcache.validate_timestamps")," ",ini_get("opcache.file_cache_consistency_checks");"#);
    fs::File::open(&script)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(10))
        .unwrap();
    p.file(
        "spec.json",
        &json!({"restricted":restricted,"web":{"opcache_file_only":true,"suspend_after":1}})
            .to_string(),
    );
    let s = p.run(&["up", "--spec", "spec.json"]);
    let url = s["url"].as_str().unwrap();
    let dir = p.home().join("sessions").join(s["id"].as_str().unwrap());
    let cache = dir.join("opcache");
    assert!(!cache.exists());
    let get = || {
        let out = Command::new("/usr/bin/curl")
            .args(["-q", "--noproxy", "*", "-fsS", "--max-time", "5", url])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(get(), "1 1 1");
    assert!(fs::read_dir(&cache).unwrap().next().is_some());
    fs::write(&script, "<?php echo 'one';").unwrap();
    assert_eq!(get(), "one");
    fs::write(&script, "<?php echo 'two';").unwrap();
    assert_eq!(get(), "two");
    for _ in 0..100 {
        if !cache.exists() && dir.join("php.asleep").exists() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(dir.join("php.asleep").is_file());
    assert!(!cache.exists());
    assert_eq!(get(), "two");
    p.run(&["down"]);
    assert!(!dir.exists());
}

#[test]
fn the_supervisor_owns_its_lock_until_shutdown() {
    let p = Project::new();
    let forged = p
        .cli()
        .arg("internal-watch")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!forged.status.success());
    assert!(!p.home().join("watcher.pid").exists());
    p.run(&["up"]);
    let path = p.home().join("watcher.pid");
    for _ in 0..100 {
        if path.is_file() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let id = fs::read(&path).unwrap();
    let lock = fs::File::open(p.home().join("locks/watcher")).unwrap();
    assert!(matches!(
        lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    p.run(&["up"]);
    assert_eq!(fs::read(&path).unwrap(), id);
    p.run(&["down"]);
    for _ in 0..150 {
        if lock.try_lock().is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("supervisor did not release its lock");
}
