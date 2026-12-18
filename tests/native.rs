//! Opt-in tests for the pinned macOS packages. Accept a prewarmed runtime directory.
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::{Builder, TempDir};

struct Projects(TempDir);
impl Projects {
    fn new() -> Self {
        let dir = Builder::new().prefix("es-").tempdir_in("/tmp").unwrap();
        let runtimes = std::env::var_os("ESFUMO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".esfumo"))
            .join("runtimes");
        fs::create_dir(dir.path().join("state")).unwrap();
        if runtimes.is_dir() {
            symlink(runtimes, dir.path().join("state/runtimes")).unwrap();
        }
        Self(dir)
    }
    fn cmd(&self, dir: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_esfumo"));
        c.env("ESFUMO_HOME", self.0.path().join("state"))
            .current_dir(self.0.path().join(dir));
        c
    }
    fn run(&self, dir: &str, args: &[&str]) -> Value {
        let result = self.cmd(dir).args(args).output().unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice(&result.stdout).unwrap()
    }
    fn up(&self, dir: &str, spec: Value) -> Value {
        let root = self.0.path().join(dir);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("spec.json"), spec.to_string()).unwrap();
        self.run(dir, &["up", "--spec", "spec.json"])
    }
    fn task(&self, dir: &str, cmd: &[&str]) -> String {
        let result = self.run(dir, &[&["run", "--json", "--"][..], cmd].concat());
        result["stdout"].as_str().unwrap().trim().into()
    }
}
impl Drop for Projects {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(self.0.path()) {
            for entry in entries.flatten() {
                if entry.path().join("spec.json").exists() {
                    let _ = self
                        .cmd(entry.file_name().to_str().unwrap())
                        .arg("down")
                        .output();
                }
            }
        }
        let _ = self.cmd(".").arg("gc").output();
    }
}
fn get(url: &str) -> String {
    let response = Command::new("/usr/bin/curl")
        .args(["-fsS", "--max-time", "4", url])
        .output()
        .unwrap();
    assert!(response.status.success());
    String::from_utf8(response.stdout).unwrap()
}
#[test]
#[ignore = "native macOS downloads"]
fn shared_engines_grant_only_per_session_access() {
    let p = Projects::new();
    let spec = json!({"runtime":{"php":"8.4"},"services":{"db":{"type":"mariadb"},"cache":{"type":"redis"},"projection":{"type":"postgresql"}}});
    p.up("a", spec.clone());
    p.up("b", spec);
    let query = r#"
    $c = new PDO("mysql:host=127.0.0.1;port=".getenv("DB_PORT").";dbname=".getenv("DB_NAME"), getenv("DB_USER"), getenv("DB_PASSWORD"));
    $p = new PDO("pgsql:host=127.0.0.1;port=".getenv("PROJECTION_DB_PORT").";dbname=".getenv("PROJECTION_DB_NAME"), getenv("PROJECTION_DB_USER"), getenv("PROJECTION_DB_PASSWORD"));
    $r = new Redis;
    $r->connect("127.0.0.1", (int)getenv("REDIS_PORT"));
    $r->auth(getenv("REDIS_PASSWORD"));
    if (!$r->ping()) exit(2);
    echo json_encode([$c->query("SELECT DATABASE()")->fetchColumn(), $p->query("SELECT current_database()")->fetchColumn(),getenv("DB_PORT"),getenv("PROJECTION_DB_PORT"),getenv("REDIS_PORT")]);"#;
    let snapshot =
        |dir| serde_json::from_str::<Value>(&p.task(dir, &["php", "-r", query])).unwrap();
    let a = snapshot("a");
    let b = snapshot("b");
    assert_ne!(a[0], b[0]);
    assert_ne!(a[1], b[1]);
    assert_eq!(a[2], b[2]);
    assert_eq!(a[3], b[3]);
    assert_ne!(a[4], b[4]);
    let other = a[0].as_str().unwrap();
    let denied = format!(
        r#"{query} try {{ $c->exec('USE {other}'); exit(3); }} catch(PDOException $e) {{ if ($e->errorInfo[1] !== 1044) exit(4); }}"#
    );
    p.task("b", &["php", "-r", &denied]);
    p.run("a", &["down"]);
    assert_eq!(snapshot("b"), b);
    p.run("b", &["down"]);
    p.run(".", &["gc"]);
    assert_eq!(
        fs::read_dir(p.0.path().join("state/pools"))
            .unwrap()
            .count(),
        0
    );
}
#[test]
#[ignore = "native macOS downloads"]
fn php_sqlite_proxy_and_static_share_loopback_gateway() {
    let p = Projects::new();
    let app = p.0.path().join("php");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::write(app.join("public/index.php"),r#"<?php echo (new PDO("sqlite:".getenv("DB_DATABASE")))->query("select 42")->fetchColumn();"#).unwrap();
    let a = p.up("php", json!({"web":{"health":"/"}}));
    let b=p.up("proxy",json!({"runtime":{"node":"22"},"processes":{"api":{"command":["node","-e","require('http').createServer((req,res)=>res.end('api')).listen(+process.env.PORT,'127.0.0.1')"],"port":0,"health":"/"}},"web":{"type":"proxy","process":"api","health":"/"}}));
    fs::create_dir(p.0.path().join("html")).unwrap();
    fs::write(p.0.path().join("html/index.html"), "static").unwrap();
    let c = p.up("html", json!({"web":{"health":"/"}}));
    for (response, expected) in [(&a, "42"), (&b, "api"), (&c, "static")] {
        let url = response["url"].as_str().unwrap();
        assert!(url.starts_with("http://127.0.0.1:"));
        assert_eq!(get(url), expected);
    }
    p.run("php", &["down"]);
    assert_eq!(get(b["url"].as_str().unwrap()), "api");
    p.run("html", &["down"]);
    p.run("proxy", &["down"]);
    assert!(!Path::new(&p.0.path().join("state/gateway/gateway.unit")).exists());
}

#[test]
#[ignore = "native macOS downloads"]
fn fpm_cache_edits_sleep_and_post_wakeup() {
    use std::time::{Duration, SystemTime};
    let p = Projects::new();
    let dir = p.0.path().join("cached");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("index.php");
    fs::write(&file,r#"<?php echo json_encode([opcache_get_status(false)['opcache_enabled'],ini_get('opcache.revalidate_freq'),opcache_is_script_cached(__FILE__)]);"#).unwrap();
    fs::File::open(&file)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(10))
        .unwrap();
    let ready = p.up("cached", json!({"web":{"suspend_after":1,"health":"/"}}));
    let url = ready["url"].as_str().unwrap();
    assert_eq!(get(url), r#"[true,"0",true]"#);
    fs::write(&file, r#"<?php echo "first";"#).unwrap();
    assert_eq!(get(url), "first");
    fs::write(&file, r#"<?php echo "other";"#).unwrap();
    assert_eq!(get(url), "other");
    fs::write(&file,r#"<?php file_put_contents(__DIR__.'/count','x',FILE_APPEND); echo getenv('ESFUMO_SESSION').' '.file_get_contents('php://input');"#).unwrap();
    let suspended = || p.run("cached", &["status"])["sessions"][0]["php_suspended"] == true;
    for _ in 0..55 {
        if suspended() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(suspended());
    let body = "hello".repeat(4096);
    let response = Command::new("/usr/bin/curl")
        .args(["-fsS", "--max-time", "5", "--data-binary", &body, url])
        .output()
        .unwrap();
    assert!(response.status.success());
    assert_eq!(
        String::from_utf8(response.stdout).unwrap(),
        format!("{} {body}", ready["id"].as_str().unwrap())
    );
    assert_eq!(fs::read_to_string(dir.join("count")).unwrap(), "x");
    assert!(!suspended());
    assert_eq!(p.run("cached", &["up"])["url"], url);
    p.run("cached", &["down"]);
}

#[test]
#[ignore = "native macOS downloads"]
fn builtin_cache_can_be_disabled_and_slow_requests_are_logged() {
    let p = Projects::new();
    let dir = p.0.path().join("builtin");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("index.php");
    fs::write(
        &file,
        r#"<?php sleep(2); echo opcache_get_status(false) ? "enabled" : "off";"#,
    )
    .unwrap();
    let ready = p.up(
        "builtin",
        json!({"runtime":{"php":"8.5"},"web":{"opcache":false,"suspend_after":0}}),
    );
    assert_eq!(
        get(&format!(
            "{}/?secret=hidden",
            ready["url"].as_str().unwrap()
        )),
        "off"
    );
    let logs = p.run("builtin", &["logs"])["logs"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        logs.contains("requests.log") && !logs.contains("hidden"),
        "{logs}"
    );
    p.run("builtin", &["down"]);
    fs::write(
        file,
        r#"<?php echo opcache_get_status(false) ? "enabled" : "off";"#,
    )
    .unwrap();
    let ready = p.up("builtin", json!({"runtime":{"php":"8.5"}}));
    assert_eq!(get(ready["url"].as_str().unwrap()), "enabled");
    p.run("builtin", &["down"]);
}

#[test]
#[ignore = "native macOS downloads"]
fn parallel_gateway_updates_preserve_the_remaining_site() {
    let p = Projects::new();
    let mut sessions = vec![];
    for i in 0..10 {
        let name = format!("site-{i}");
        let dir = p.0.path().join(&name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("index.html"), &name).unwrap();
        sessions.push(p.up(&name, json!({"web":{"health":"/"}})));
    }
    std::thread::scope(|scope| {
        for i in 1..10 {
            let client = &p;
            scope.spawn(move || client.run(&format!("site-{i}"), &["down"]));
        }
    });
    let keep = sessions[0]["url"].as_str().unwrap();
    assert_eq!(get(keep), "site-0");
    let gateway = p.0.path().join("state/gateway");
    let config = fs::read_to_string(gateway.join("sites.conf")).unwrap();
    assert_eq!(config.matches("server {").count(), 1);
    assert!(
        !fs::read_to_string(gateway.join("error.log"))
            .unwrap()
            .contains("[emerg]")
    );
    p.run("site-0", &["down"]);
}

#[test]
#[ignore = "native macOS downloads"]
fn php_stays_parked_for_static_files_and_wakes_once_for_a_burst() {
    let p = Projects::new();
    let dir = p.0.path().join("lazy");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("index.php"), r#"<?php echo getmypid();"#).unwrap();
    fs::write(dir.join("file.txt"), "static").unwrap();
    let ready = p.up("lazy", json!({"web":{"max_children":2}}));
    assert_eq!(ready["profile"], "php");
    assert_eq!(ready["php_suspended"], true);
    let url = ready["url"].as_str().unwrap();
    let session =
        p.0.path()
            .join("state/sessions")
            .join(ready["id"].as_str().unwrap());
    assert_eq!(get(&format!("{url}/file.txt")), "static");
    let cold = p.run("lazy", &["metrics"]);
    assert_eq!(cold["php_suspended"], 1);
    assert_eq!(cold["active"], 0);
    assert!(!session.join("php.pid").exists());
    let pids = std::thread::scope(|scope| {
        let requests = (0..8).map(|_| scope.spawn(|| get(url))).collect::<Vec<_>>();
        requests
            .into_iter()
            .map(|r| r.join().unwrap().parse::<i32>().unwrap())
            .collect::<std::collections::BTreeSet<_>>()
    });
    assert!((1..=2).contains(&pids.len()));
    let m = p.run("lazy", &["metrics"]);
    assert_eq!(m["active"], 1);
    assert_eq!(m["php_suspended"], 0);
    assert_eq!(m["sessions"][0]["php_workers_limit"], 2);
    let processes = m["sessions"][0]["usage"]["processes"].as_u64().unwrap();
    assert!((2..=3).contains(&processes));
    assert_eq!(
        m["total"]["processes"],
        processes + m["shared"]["processes"].as_u64().unwrap()
    );
    p.run("lazy", &["down"]);
}

#[test]
#[ignore = "native macOS downloads"]
fn gateway_parks_and_preserves_simultaneous_first_posts() {
    use std::{thread, time::Duration};
    let p = Projects::new();
    let mut urls = vec![];
    for name in ["one", "two", "three"] {
        let d = p.0.path().join(name);
        fs::create_dir(&d).unwrap();
        fs::write(d.join("index.php"), r#"<?php $v=file_get_contents("php://input"); file_put_contents(__DIR__."/hits","x",FILE_APPEND|LOCK_EX); echo $v;"#).unwrap();
        let data = p.up(name, json!({"web":{"suspend_after":1}}));
        urls.push(data["url"].as_str().unwrap().to_string());
    }
    let post = || {
        thread::scope(|scope| {
            for u in &urls {
                scope.spawn(move || {
                    let body = format!("{u}{}", "xyz".repeat(8192));
                    let out = Command::new("/usr/bin/curl")
                        .args(["--max-time", "8", "-fsS", "--data-binary", &body, u])
                        .output()
                        .unwrap();
                    assert!(out.status.success());
                    assert_eq!(String::from_utf8(out.stdout).unwrap(), body);
                });
            }
        })
    };
    let count = || {
        p.run(".", &["metrics"])["total"]["processes"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(count(), 1);
    post();
    let pid_path = p.0.path().join("state/gateway/gateway.pid");
    let nginx = serde_json::from_slice::<Value>(&fs::read(pid_path).unwrap()).unwrap()["pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(count() > 3);
    for _ in 0..80 {
        if count() == 1 && unsafe { libc::kill(nginx, 0) } != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(count(), 1);
    assert_eq!(
        unsafe { libc::kill(nginx, 0) },
        -1,
        "nginx must be reaped while idle"
    );
    post();
    for name in ["one", "two", "three"] {
        assert_eq!(
            fs::read_to_string(p.0.path().join(name).join("hits")).unwrap(),
            "xx"
        );
        p.run(name, &["down"]);
    }
}

#[test]
#[ignore = "native macOS downloads"]
fn shared_fpm_separates_environment_and_releases_the_last_member() {
    let p = Projects::new();
    let mut urls = vec![];
    for name in ["alpha", "beta", "different", "private"] {
        let d = p.0.path().join(name);
        fs::create_dir(&d).unwrap();
        fs::write(d.join("index.php"),r#"<?php echo json_encode([getenv('TENANT'),getenv('EF0_TENANT'),basename(getcwd()),getenv('ESFUMO_SESSION'),getenv('EXCLUSIVE')]);"#).unwrap();
        let mut spec =
            json!({"web":{"pool_group":"trusted"},"env":{"TENANT":format!("{name} = ; $x \"")}});
        if name == "alpha" {
            spec["env"]["EXCLUSIVE"] = json!("only-a");
        }
        if name == "different" {
            spec["web"]["revalidate_after"] = json!(1);
        }
        if name == "private" {
            spec["web"] = json!({});
        }
        let up = p.up(name, spec);
        urls.push((name, up));
    }
    let check = |i: usize| {
        let (name, session) = &urls[i];
        let body: Value = serde_json::from_str(&get(session["url"].as_str().unwrap())).unwrap();
        assert_eq!(body[0], format!("{name} = ; $x \""));
        assert_eq!(body[1], false);
        assert_eq!(&body[2], name);
        assert_eq!(body[3], session["id"]);
        assert_eq!(
            body[4],
            if i == 0 {
                json!("only-a")
            } else {
                json!(false)
            }
        );
    };
    for i in 0..4 {
        check(i);
    }
    let report = p.run(".", &["metrics"]);
    assert_eq!(report["active"], 4);
    for s in report["sessions"].as_array().unwrap() {
        assert_eq!(
            s["php_shared"],
            s["id"] == urls[0].1["id"] || s["id"] == urls[1].1["id"]
        );
    }
    let groups = p.0.path().join("state/php-groups");
    assert_eq!(fs::read_dir(&groups).unwrap().count(), 1);
    p.run("alpha", &["down"]);
    check(1);
    p.run("beta", &["down"]);
    assert_eq!(fs::read_dir(&groups).unwrap().count(), 0);
    check(2);
    check(3);
}

#[test]
#[ignore = "native macOS downloads"]
fn composer_web_extensions_respect_direct_requirements_and_overrides() {
    let p = Projects::new();
    let d = p.0.path().join("modules");
    fs::create_dir(&d).unwrap();
    fs::write(d.join("index.php"),r#"<?php echo json_encode([extension_loaded("redis"),extension_loaded("gmp"),extension_loaded("imagick"),extension_loaded("yaml"),ini_get("opcache.revalidate_freq")]);"#).unwrap();
    fs::write(d.join("composer.json"), r#"{"require":{"ext-redis":"*"}}"#).unwrap();
    fs::write(
        d.join("composer.lock"),
        r#"{"packages":[{"require":{"ext-yaml":"*"},"require-dev":{"ext-imagick":"*"}}]}"#,
    )
    .unwrap();
    let a = p.up("modules", json!({"web":{"extensions":["gmp"]}}));
    assert_eq!(
        get(a["url"].as_str().unwrap()),
        r#"[true,true,false,true,"0"]"#
    );
    assert_eq!(
        p.task(
            "modules",
            &["php", "-r", "echo (int) extension_loaded('imagick');"]
        ),
        "1"
    );
    p.run("modules", &["down"]);
    let b = p.up(
        "modules",
        json!({"web":{"extensions":["all"],"revalidate_after":1}}),
    );
    assert_eq!(
        get(b["url"].as_str().unwrap()),
        r#"[true,true,true,true,"1"]"#
    );
}

#[test]
#[ignore = "native macOS downloads"]
fn local_http_check_discards_bodies_rejects_foreign_hosts_and_reports_errors() {
    let p = Projects::new();
    let dir = p.0.path().join("probe");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("index.php"),
        r#"<?php
if ($_SERVER['REQUEST_URI'] === '/missing') { http_response_code(404); }
if ($_SERVER['REQUEST_URI'] === '/redirect') { header('Location: /missing'); }
header('Content-Type: text/plain');
echo 'private-content';
"#,
    )
    .unwrap();
    p.up("probe", json!({}));
    let v = p.run("probe", &["check", "/"]);
    assert_eq!(v["status"], 200);
    assert_eq!(v["size_bytes"], 15);
    assert_eq!(v["content_type"], "text/plain");
    assert!(!v.to_string().contains("private-content"));
    assert_eq!(p.run("probe", &["check", "/redirect"])["status"], 302);
    let r = p.cmd("probe").args(["check", "/missing"]).output().unwrap();
    assert!(!r.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&r.stdout).unwrap()["status"],
        404
    );
    for path in ["https://example.test", "//outside", "/bad\nheader"] {
        let r = p.cmd("probe").args(["check", path]).output().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&r.stderr).unwrap()["error"]["code"],
            "INVALID_PATH"
        );
    }
}

#[test]
#[ignore = "native macOS downloads"]
fn junit_failures_rerun_across_sessions_and_changed_selection_is_conservative() {
    let p = Projects::new();
    let root = p.0.path().join("app");
    fs::create_dir_all(root.join("vendor/bin")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(root.join(".php-version"), "8.4").unwrap();
    fs::write(root.join("tests/OneTest.php"), "initial").unwrap();
    fs::write(root.join("vendor/bin/phpunit"),r#"<?php
$report = $argv[array_search('--log-junit', $argv) + 1];
$failure = in_array('--filter', $argv) || file_exists('fixed') ? '' : '<failure>Expected response status code [200] but received 503.</failure>';
file_put_contents($report, '<testsuite><testcase class="Example" name="test_home" file="tests/OneTest.php" line="17">'.$failure.'</testcase><testcase name="ignored"><skipped/></testcase></testsuite>');
exit((int) ($failure !== ''));
"#).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Esfumo",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(
            Command::new("/usr/bin/git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(root.join("tests/OneTest.php"), "changed").unwrap();
    let out = p.cmd("app").args(["test", "--changed"]).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["selection"], "changed");
    assert_eq!(v["failed"], 1);
    assert_eq!(v["skipped"], 1);
    assert_eq!(v["failures"][0]["actual"], 503);
    assert_eq!(v["failures"][0]["line"], 17);
    assert_eq!(p.run("app", &["test", "--failed"])["passed"], 1);
    assert!(
        !p.cmd("app")
            .args(["test", "--failed"])
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(root.join("fixed"), "yes").unwrap();
    assert_eq!(
        p.run("app", &["test", "--changed"])["selection"],
        "full_fallback"
    );
    assert!(
        !p.cmd("app")
            .args(["test", "../"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
#[ignore = "native macOS downloads"]
fn recovery_keeps_other_sites_available_during_a_port_conflict() {
    use std::{net::TcpListener, thread, time::Duration};
    let p = Projects::new();
    let site = |name: &str| {
        let root = p.0.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("index.html"), name).unwrap();
        p.up(name, json!({}))
    };
    let a = site("occupied");
    let b = site("survivor");
    let home = p.0.path().join("state");
    let watcher: Value =
        serde_json::from_slice(&fs::read(home.join("watcher.pid")).unwrap()).unwrap();
    let pid = watcher["pid"].as_i64().unwrap() as i32;
    assert!(!home.join("gateway/gateway.unit").exists());
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    let url = a["url"].as_str().unwrap();
    let addr = url.strip_prefix("http://").unwrap();
    let stolen = (0..100)
        .find_map(|_| {
            thread::sleep(Duration::from_millis(10));
            TcpListener::bind(addr).ok()
        })
        .unwrap();
    let error = home
        .join("sessions")
        .join(a["id"].as_str().unwrap())
        .join("bind.error");
    p.run("survivor", &["gc"]);
    for _ in 0..150 {
        if error.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(error.is_file());
    assert_eq!(get(b["url"].as_str().unwrap()), "survivor");
    assert_eq!(p.run("occupied", &["context"])["session"], "port_busy");
    let check = p.cmd("occupied").arg("check").output().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&check.stderr).unwrap()["error"]["code"],
        "PORT_BUSY"
    );
    stolen.set_nonblocking(true).unwrap();
    assert_eq!(
        stolen.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(stolen);
    for _ in 0..150 {
        if !error.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!error.exists());
    assert_eq!(get(url), "occupied");
    assert_eq!(get(b["url"].as_str().unwrap()), "survivor");
}
