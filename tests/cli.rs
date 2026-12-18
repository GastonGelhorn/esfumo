use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};
use tempfile::{Builder, TempDir};
fn fixture() -> TempDir {
    let t = Builder::new().prefix("es-").tempdir_in("/tmp").unwrap();
    fs::create_dir(t.path().join("project")).unwrap();
    t
}
fn cli(t: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_esfumo"));
    c.current_dir(t.join("project"))
        .env("ESFUMO_HOME", t.join("state"))
        .env("ESFUMO_AGENT", "test");
    c
}
fn ok(c: &mut Command) -> Value {
    let r = c.output().unwrap();
    assert!(
        r.status.success(),
        "{:?}: {}",
        c,
        String::from_utf8_lossy(&r.stderr)
    );
    serde_json::from_slice(&r.stdout).unwrap()
}
fn err(c: &mut Command) -> String {
    let r = c.output().unwrap();
    assert!(!r.status.success());
    serde_json::from_slice::<Value>(&r.stderr).unwrap()["error"]["code"]
        .as_str()
        .unwrap()
        .into()
}
fn recipe(t: &Path, data: Value) {
    fs::write(t.join("project/test.json"), data.to_string()).unwrap();
}
fn sleep(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}
#[test]
fn detect_plan_schema_and_precedence() {
    let t = fixture();
    let t = t.path();
    fs::write(
        t.join("project/composer.json"),
        r#"{"require":{"php":"^8.5"},"scripts":{"pre-install-cmd":"touch touched"}}"#,
    )
    .unwrap();
    let inspected = ok(cli(t).arg("inspect"));
    assert_eq!(inspected["detected"]["runtime"]["php"], "^8.5");
    assert!(!t.join("state").exists());
    let recipe_path = Path::new(inspected["recipe"].as_str().unwrap());
    fs::create_dir_all(recipe_path.parent().unwrap()).unwrap();
    fs::write(
        recipe_path,
        r#"{"idle_timeout":30,"runtime":{"php":"8.3"}}"#,
    )
    .unwrap();
    recipe(
        t,
        json!({"idle_timeout":20,"runtime":{"php":"8.4"},"env":{"TOKEN":"do_not_leak_test_secret"}}),
    );
    let out = ok(cli(t).args(["plan", "--spec", "test.json", "--idle-timeout", "10"]));
    assert_eq!(out["idle_timeout"], 10);
    assert!(out.to_string().contains("8.4."));
    assert!(!out.to_string().contains("do_not_leak_test_secret"));
    assert!(!t.join("project/touched").exists());
    assert!(ok(cli(t).arg("schema"))["spec"]["properties"]["web"].is_object());
}
#[test]
fn task_output_exit_and_cleanup() {
    let t = fixture();
    let t = t.path();
    let r = cli(t)
        .args([
            "run",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "echo ok; echo failure >&2; exit 42",
        ])
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(42));
    let out = serde_json::from_slice::<Value>(&r.stdout).unwrap();
    assert_eq!(out["stdout"], "ok\n");
    assert_eq!(out["stderr"], "failure\n");
    assert_eq!(out["exit_code"], 42);
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
    let raw = cli(t)
        .args(["run", "--", "/bin/echo", "--agent", "quoted arg"])
        .output()
        .unwrap();
    assert_eq!(raw.stdout, b"--agent quoted arg\n");
}
#[test]
fn ownership_consistency_and_stable_id() {
    let t = fixture();
    let t = t.path();
    let s = ok(cli(t).arg("up"));
    assert_eq!(ok(cli(t).arg("up"))["id"], s["id"]);
    assert_eq!(
        err(cli(t).args(["down", "--agent", "different"])),
        "WORKSPACE_BUSY"
    );
    assert_eq!(
        err(cli(t).args(["up", "--idle-timeout", "50"])),
        "SPEC_CONFLICT"
    );
    assert_eq!(
        ok(cli(t).args([
            "run",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "printf %s \"$ESFUMO_SESSION\""
        ]))["stdout"],
        s["id"]
    );
    assert_eq!(ok(cli(t).arg("down"))["removed"], true);
    assert_eq!(ok(cli(t).arg("down"))["removed"], false);
}
#[test]
fn invalid_inputs_and_startup_rollback() {
    let t = fixture();
    let t = t.path();
    for (spec, code) in [
        (json!({"runtime":{"php":"7.4"}}), "RUNTIME_UNAVAILABLE"),
        (json!({"processes":{"x":{"command":[]}}}), "INVALID_SPEC"),
        (
            json!({"processes":{"x":{"cwd":"..","command":["ls"]}}}),
            "INVALID_SPEC",
        ),
        (
            json!({"processes":{"x":{"command":["/usr/bin/false"]}}}),
            "PROCESS_FAILED",
        ),
        (
            json!({"services":{"db":{"type":"sqlite","template":"../data"}}}),
            "INVALID_SPEC",
        ),
        (json!({"backend":"container"}), "IMAGE_REQUIRED"),
    ] {
        recipe(t, spec);
        assert_eq!(err(cli(t).args(["up", "--spec", "test.json"])), code);
        assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
    }
}
#[test]
fn sqlite_template_is_copied_and_discarded() {
    let t = fixture();
    let t = t.path();
    fs::create_dir_all(t.join("state/templates")).unwrap();
    let template = t.join("state/templates/fixture");
    let db = rusqlite::Connection::open(&template).unwrap();
    db.execute("create table a(n)", []).unwrap();
    recipe(
        t,
        json!({"services":{"db":{"type":"sqlite","template":"fixture"}}}),
    );
    ok(cli(t).args(["up", "--spec", "test.json"]));
    let f = ok(cli(t).args([
        "run",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        "printf %s \"$DB_DATABASE\"",
    ]));
    let f = Path::new(f["stdout"].as_str().unwrap());
    rusqlite::Connection::open(f)
        .unwrap()
        .execute("insert into a values(1)", [])
        .unwrap();
    ok(cli(t).arg("down"));
    assert!(!f.exists());
    assert_eq!(
        db.query_row("select count(*) from a", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
}
#[test]
fn background_processes_release_inherited_caller_pipes() {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    let temp = fixture();
    let t = temp.path();
    recipe(
        t,
        json!({"processes":{"worker":{"command":["/bin/sleep","30"]}}}),
    );
    let (reader, writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    let mut launch = cli(t);
    // Reproduce an unrelated writer inherited during concurrent launches.
    // Only change the child descriptor, never the test runner's copy.
    unsafe {
        launch.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ok(launch.args(["up", "--spec", "test.json"]));
    drop(writer);
    let mut poll = libc::pollfd {
        fd: reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut poll, 1, 1500) };
    ok(cli(t).arg("down"));
    ok(cli(t).arg("gc"));
    assert_eq!(ready, 1, "a background process held a caller's pipe open");
    assert_ne!(poll.revents & libc::POLLHUP, 0);
}

#[test]
fn twenty_worktrees_then_one_hundred_cycles() {
    let t = fixture();
    let t = t.path();
    ok(cli(t).arg("status"));
    thread::scope(|scope| {
        for n in 0..20 {
            scope.spawn(move || {
                let p = t.join(format!("project{n}"));
                fs::create_dir(&p).unwrap();
                ok(cli(t).current_dir(p).arg("up"));
            });
        }
    });
    let count = ok(cli(t).arg("status"))["sessions"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(count, 20);
    for n in 0..20 {
        ok(cli(t)
            .current_dir(t.join(format!("project{n}")))
            .arg("down"));
    }
    for _ in 0..100 {
        ok(cli(t).arg("up"));
        ok(cli(t).arg("down"));
    }
    assert_eq!(ok(cli(t).arg("gc"))["ok"], true);
    assert_eq!(fs::read_dir(t.join("state/sessions")).unwrap().count(), 0);
}
#[test]
fn active_tasks_are_protected_then_expire() {
    let t = fixture();
    let t = t.path();
    ok(cli(t).args(["up", "--idle-timeout", "1"]));
    let mut child = cli(t)
        .args(["run", "--", "/bin/sleep", "2"])
        .spawn()
        .unwrap();
    sleep(1200);
    ok(cli(t).arg("gc"));
    assert_eq!(err(cli(t).arg("down")), "WORKSPACE_BUSY");
    assert!(child.wait().unwrap().success());
    sleep(1350);
    ok(cli(t).arg("gc"));
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
}
#[test]
fn redacted_logs_and_worker_restart() {
    let t = fixture();
    let t = t.path();
    recipe(
        t,
        json!({"env":{"APP_SECRET":"nevervisible"},"processes":{"worker":{"command":["/bin/sh","-c","echo $APP_SECRET; exec /bin/sleep 120"]}}}),
    );
    let up = ok(cli(t).args(["up", "--spec", "test.json"]));
    let d = t.join("state/sessions").join(up["id"].as_str().unwrap());
    let pid = || {
        serde_json::from_slice::<Value>(&fs::read(d.join("proc-worker.pid")).unwrap()).unwrap()["pid"].as_i64().unwrap() as i32
    };
    let before = pid();
    let logs = ok(cli(t).arg("logs")).to_string();
    assert!(!logs.contains("nevervisible"));
    assert!(logs.contains("***"));
    unsafe {
        libc::kill(before, libc::SIGKILL);
    }
    sleep(100);
    ok(cli(t).arg("gc"));
    let after = pid();
    assert_ne!(before, after);
    ok(cli(t).arg("down"));
    sleep(100);
    assert_eq!(unsafe { libc::kill(after, 0) }, -1);
}
#[test]
fn abandoned_task_is_reclaimed() {
    let t = fixture();
    let t = t.path();
    let mut child = cli(t)
        .args([
            "run",
            "--",
            "/bin/sh",
            "-c",
            "echo $$ > child; exec /bin/sleep 60",
        ])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let file = t.join("project/child");
    for _ in 0..100 {
        if file.exists() {
            break;
        }
        sleep(20)
    }
    let pid = fs::read_to_string(file)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    sleep(100);
    ok(cli(t).arg("gc"));
    sleep(100);
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
}
#[test]
fn gc_preserves_unmanaged_directories_and_files() {
    let t = fixture();
    let t = t.path();
    let dir = t.join("state/pools/foreign");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("owner"), b"foreign").unwrap();
    ok(cli(t).arg("gc"));
    assert_eq!(fs::read(dir.join("owner")).unwrap(), b"foreign");
}
#[test]
fn busy_port_rolls_back_without_touching_listener() {
    let t = fixture();
    let t = t.path();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    recipe(
        t,
        json!({"processes":{"worker":{"command":["sleep","5"],"port":port}}}),
    );
    assert_eq!(err(cli(t).args(["up", "--spec", "test.json"])), "PORT_BUSY");
    assert!(std::net::TcpStream::connect(listener.local_addr().unwrap()).is_ok());
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
}
#[test]
fn offline_backend_does_not_reserve_or_block_a_workspace() {
    let t = fixture();
    let t = t.path();
    recipe(t, json!({"backend":"container","image":"python:3.14-slim"}));
    assert_eq!(
        err(cli(t).env("HOME", t).args(["up", "--spec", "test.json"])),
        "CONTAINER_UNAVAILABLE"
    );
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
    let up = ok(cli(t).arg("up"));
    let id = up["id"].as_str().unwrap();
    let name = format!("{id}_test");
    let dir = t.join("state/sessions").join(id);
    fs::write(dir.join("test.container"), json!(name).to_string()).unwrap();
    ok(cli(t).env("HOME", t).arg("down"));
    assert!(!dir.exists());
    assert!(t.join("state/pending-containers").join(name).is_file());
    assert_eq!(ok(cli(t).env("HOME", t).arg("gc"))["ok"], true);
}

#[test]
fn mcp_routes_project_tools_and_preserves_task_errors() {
    use std::io::Write;
    let t = fixture();
    let dir = t.path();
    let other = dir.join("other");
    fs::create_dir(&other).unwrap();
    ok(cli(dir).current_dir(&other).arg("up"));
    let mut server = cli(dir)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    writeln!(input, "broken").unwrap();
    for req in [
        json!({"method":"initialize","params":{"protocolVersion":"2025-03-26"},"id":1}),
        json!({"method":"notifications/initialized"}),
        json!({"method":"tools/list","id":2}),
        json!({"method":"tools/call","id":3,"params":{"name":"up"}}),
        json!({"method":"tools/call","id":4,"params":{"name":"status"}}),
        json!({"method":"tools/call","id":5,"params":{"name":"run","arguments":{"argv":["/bin/sh","-c","echo ok; echo err >&2; exit 17"]}}}),
        json!({"method":"tools/call","id":6,"params":{"name":"down","arguments":{"session":"other"}}}),
        json!({"method":"tools/call","id":7,"params":{"name":"internal-watch"}}),
        json!({"method":"tools/call","id":10,"params":{"name":"metrics"}}),
        json!({"method":"tools/call","id":8,"params":{"name":"down"}}),
        json!({"method":"tools/call","id":9,"params":{"name":"run","arguments":{"argv":[]}}}),
    ] {
        let mut req = req;
        req["jsonrpc"] = json!("2.0");
        writeln!(input, "{req}").unwrap();
    }
    drop(input);
    let response = server.wait_with_output().unwrap();
    assert!(response.status.success());
    let replies: Vec<Value> = String::from_utf8(response.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 11);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(replies[2]["result"]["tools"].as_array().unwrap().len(), 17);
    assert_eq!(replies[3]["result"]["isError"], false);
    assert_eq!(
        replies[4]["result"]["structuredContent"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let task = &replies[5]["result"];
    assert_eq!(task["isError"], true);
    assert_eq!(task["structuredContent"]["exit_code"], 17);
    assert_eq!(task["structuredContent"]["stdout"], "ok\n");
    assert_eq!(task["structuredContent"]["stderr"], "err\n");
    let metrics = &replies[8]["result"]["structuredContent"];
    assert_eq!(metrics["sessions"].as_array().unwrap().len(), 1);
    assert!(metrics.get("shared").is_none());
    assert_eq!(
        metrics["sessions"][0]["root"],
        dir.join("project")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    for n in [6, 7, 10] {
        assert_eq!(replies[n]["error"]["code"], -32602);
    }
    assert_eq!(replies[9]["result"]["structuredContent"]["removed"], true);
    assert_eq!(
        ok(cli(dir).current_dir(&other).arg("down"))["removed"],
        true
    );
}

#[test]
fn watcher_restarts_a_crashed_process_without_gc() {
    let t = fixture();
    let dir = t.path();
    recipe(
        dir,
        json!({"processes":{"worker":{"command":["/bin/sleep","60"]}}}),
    );
    let up = ok(cli(dir).args(["up", "--spec", "test.json"]));
    let file = dir
        .join("state/sessions")
        .join(up["id"].as_str().unwrap())
        .join("proc-worker.pid");
    let pid = || {
        serde_json::from_slice::<Value>(&fs::read(&file).unwrap()).unwrap()["pid"]
            .as_i64()
            .unwrap() as i32
    };
    sleep(1200);
    let old = pid();
    unsafe {
        libc::kill(old, libc::SIGKILL);
    }
    for _ in 0..60 {
        if pid() != old {
            break;
        }
        sleep(50);
    }
    assert_ne!(pid(), old);
    ok(cli(dir).arg("down"));
}

#[test]
fn metrics_include_descendants_and_leave_the_session_idle() {
    let dir = fixture();
    let t = dir.path();
    recipe(
        t,
        json!({"processes":{"worker":{"command":["/bin/sh","-c","sleep 30 & sleep 30 & wait"]}}}),
    );
    let up = ok(cli(t).args(["up", "--spec", "test.json"]));
    let id = up["id"].as_str().unwrap();
    let touch = t.join("state/sessions").join(id).join("touch");
    let modified = fs::metadata(&touch).unwrap().modified().unwrap();
    let m = ok(cli(t).args(["metrics", "--sample-ms", "40"]));
    assert_eq!(m["active"], 1);
    assert_eq!(m["sessions"][0]["usage"]["processes"], 3);
    assert_eq!(m["shared"]["processes"], 1);
    assert_eq!(m["total"]["processes"], 4);
    assert!(m["total"]["memory_bytes"].as_u64().unwrap() > 0);
    assert!(m["total"]["cpu_percent"].is_number());
    let scoped = ok(cli(t).args(["metrics", "--session", id]));
    assert_eq!(scoped["total"]["processes"], 3);
    assert!(scoped["total"].get("cpu_percent").is_none());
    assert!(scoped.get("shared").is_none());
    assert_eq!(modified, fs::metadata(touch).unwrap().modified().unwrap());
    ok(cli(t).arg("down"));
}

#[test]
fn explicit_agent_lifetime_and_deleted_worktrees_are_reclaimed() {
    let dir = fixture();
    let t = dir.path();
    let mut agent = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let pid = agent.id().to_string();
    ok(cli(t).args(["up", "--owner-pid", &pid]));
    let mut task = cli(t)
        .args(["run", "--", "/bin/sleep", "0.5"])
        .spawn()
        .unwrap();
    for _ in 0..50 {
        if ok(cli(t).arg("metrics"))["active"] == 1 {
            break;
        }
        sleep(5);
    }
    agent.kill().unwrap();
    agent.wait().unwrap();
    assert!(task.wait().unwrap().success());
    for _ in 0..60 {
        if ok(cli(t).arg("status"))["sessions"] == json!([]) {
            break;
        }
        sleep(50);
    }
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
    assert_eq!(
        err(cli(t).args(["up", "--owner-pid", &pid])),
        "INVALID_ARGUMENT"
    );
    ok(cli(t).arg("up"));
    fs::remove_dir(t.join("project")).unwrap();
    ok(cli(t).current_dir(t).arg("gc"));
    assert_eq!(
        ok(cli(t).current_dir(t).arg("status"))["sessions"],
        json!([])
    );
}

#[test]
fn dependency_clones_are_isolated_and_fail_closed() {
    let dir = fixture();
    let t = dir.path();
    let source = t.join("src");
    let root = t.join("project");
    fs::create_dir_all(source.join("vendor")).unwrap();
    fs::write(source.join("vendor/lib.php"), "source").unwrap();
    for project in [&root, &source] {
        fs::write(project.join("composer.json"), "{}").unwrap();
        fs::write(project.join("composer.lock"), "{}").unwrap();
    }
    let deps = || {
        let mut c = cli(t);
        c.args(["deps", "--from", "../src"]);
        c
    };
    fs::write(root.join("composer.lock"), "changed").unwrap();
    assert_eq!(err(&mut deps()), "DEPENDENCY_MISS");
    fs::write(root.join("composer.lock"), "{}").unwrap();
    std::os::unix::fs::symlink(source.join("vendor/lib.php"), source.join("vendor/other")).unwrap();
    assert_eq!(err(&mut deps()), "UNSAFE_DEPENDENCIES");
    assert!(!root.join("vendor").exists());
    fs::remove_file(source.join("vendor/other")).unwrap();
    std::os::unix::fs::symlink("lib.php", source.join("vendor/other")).unwrap();
    assert_eq!(ok(&mut deps())["method"], "apfs");
    fs::write(root.join("vendor/other"), "copy").unwrap();
    assert_eq!(
        fs::read_to_string(source.join("vendor/lib.php")).unwrap(),
        "source"
    );
    assert_eq!(err(&mut deps()), "DEPENDENCIES_EXIST");
    assert_eq!(
        fs::read_to_string(root.join("vendor/lib.php")).unwrap(),
        "copy"
    );
    for project in [&root, &source] {
        fs::write(project.join("package.json"), "{}").unwrap();
        fs::write(project.join("package-lock.json"), "{}").unwrap();
    }
    fs::create_dir(source.join("node_modules")).unwrap();
    ok(deps().args(["--manager", "npm"]));
    assert!(root.join("node_modules").is_dir());
}

#[test]
fn web_options_reject_incompatible_settings() {
    let dir = fixture();
    let t = dir.path();
    fs::write(t.join("project/index.php"), "<?php echo 1;").unwrap();
    for web in [
        json!({"pool_group":"../outside"}),
        json!({"pool_group":"shared","suspend_after":0}),
        json!({"revalidate_after":61}),
        json!({"opcache":false,"revalidate_after":1}),
        json!({"extensions":["/tmp/plugin.so"]}),
        json!({"type":"static","pool_group":"shared"}),
    ] {
        recipe(t, json!({"web":web}));
        assert_eq!(
            err(cli(t).args(["plan", "--spec", "test.json"])),
            "INVALID_SPEC"
        );
    }
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
}

#[test]
fn context_reads_manifests_and_reports_risks_without_running_code() {
    let dir = fixture();
    let t = dir.path();
    let p = t.join("project");
    fs::write(p.join("artisan"), "ignored").unwrap();
    fs::write(p.join("composer.json"), "{}").unwrap();
    fs::write(
        p.join("package.json"),
        r#"{"scripts":{"build":"touch ran"}}"#,
    )
    .unwrap();
    fs::write(p.join("vite.config.js"), "").unwrap();
    fs::write(
        p.join(".env"),
        "APP_ENV='production'\nDB_HOST=remote.example\nAPP_SECRET=hidden-value\n",
    )
    .unwrap();
    let result = ok(cli(t).arg("context"));
    assert_eq!(result["framework"], "laravel");
    assert_eq!(result["commands"]["build"], "npm run build");
    assert_eq!(
        result["warnings"],
        json!(["PRODUCTION_ENV", "EXTERNAL_DATABASE", "MISSING_VITE_ASSETS"])
    );
    assert!(!result.to_string().contains("hidden-value"));
    assert!(!p.join("ran").exists());
    assert!(!t.join("state/watcher.pid").exists());
}

#[test]
fn guarded_commands_and_bounded_output_preserve_exit_codes() {
    let dir = fixture();
    let t = dir.path();
    let args = ["run", "--json", "--", "/bin/echo", "db:wipe"];
    assert_eq!(err(cli(t).args(args)), "DESTRUCTIVE_COMMAND");
    let explicit = [
        "run",
        "--json",
        "--allow-destructive",
        "--",
        "/bin/echo",
        "db:wipe",
    ];
    assert_eq!(ok(cli(t).args(explicit))["stdout"], "db:wipe\n");
    fs::write(
        t.join("project/.env"),
        "DB_URL=mysql://name:password@remote.example/db\nAPI_TOKEN=never-print\n",
    )
    .unwrap();
    assert_eq!(err(cli(t).args(explicit)), "UNSAFE_DATABASE");
    let out=cli(t).args(["run","--json","--max-output","64","--","/bin/sh","-c","echo never-print; echo 'connection refused' >&2; /usr/bin/yes noisy | /usr/bin/head -n 90000; exit 9"]).output().unwrap();
    assert_eq!(out.status.code(), Some(9));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["truncated"], true);
    assert_eq!(body["error"]["code"], "SERVICE_UNAVAILABLE");
    assert!(!body.to_string().contains("never-print"));
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
}

#[test]
fn timeout_reaps_the_task_group_and_frees_capacity() {
    let dir = fixture();
    let t = dir.path();
    let out = cli(t)
        .args([
            "run",
            "--timeout",
            "1",
            "--json",
            "--heavy",
            "--",
            "/bin/sh",
            "-c",
            "(trap '' TERM; sleep 2; touch escaped) & wait",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["error"]["code"], "TIMEOUT");
    assert_eq!(ok(cli(t).arg("capacity"))["running"], 0);
    sleep(1200);
    assert!(!t.join("project/escaped").exists());
}

#[test]
fn queue_limits_work_and_owner_can_cancel_a_task() {
    let dir = fixture();
    let t = dir.path();
    fs::create_dir(t.join("state")).unwrap();
    fs::create_dir(t.join("second")).unwrap();
    fs::write(t.join("state/limits.toml"), "max_tasks=1\n").unwrap();
    let process = cli(t)
        .args([
            "run",
            "--json",
            "--heavy",
            "--",
            "/bin/sh",
            "-c",
            "touch started; sleep 12",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if t.join("project/started").exists() {
            break;
        }
        sleep(10);
    }
    assert_eq!(ok(cli(t).arg("capacity"))["available_slots"], 0);
    assert_eq!(
        err(cli(t).current_dir(t.join("second")).args([
            "run",
            "--heavy",
            "--wait",
            "0",
            "--",
            "/usr/bin/true"
        ])),
        "CAPACITY_BUSY"
    );
    assert_eq!(
        err(cli(t).env("ESFUMO_AGENT", "someone").arg("cancel")),
        "WORKSPACE_BUSY"
    );
    let queued = cli(t)
        .current_dir(t.join("second"))
        .args(["run", "--heavy", "--json", "--", "/bin/echo", "next"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if ok(cli(t).arg("capacity"))["waiting"] == 1 {
            break;
        }
        sleep(10);
    }
    assert_eq!(ok(cli(t).arg("capacity"))["waiting"], 1);
    ok(cli(t).arg("cancel"));
    let out = process.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["code"],
        "CANCELLED"
    );
    let out = queued.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["stdout"],
        "next\n"
    );
    assert_eq!(ok(cli(t).arg("capacity"))["available_slots"], 1);
}

#[test]
fn checkpoints_roundtrip_wal_and_never_target_a_custom_database() {
    let dir = fixture();
    let t = dir.path();
    recipe(t, json!({"services":{"db":{"type":"sqlite"}}}));
    let up = ok(cli(t).args(["up", "--spec", "test.json"]));
    let file = t
        .join("state/sessions")
        .join(up["id"].as_str().unwrap())
        .join("db.sqlite");
    let db = rusqlite::Connection::open(file).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;CREATE TABLE things(id); INSERT INTO things VALUES (7);",
    )
    .unwrap();
    assert_eq!(err(cli(t).arg("restore")), "MISSING_SNAPSHOT");
    ok(cli(t).arg("snapshot"));
    db.execute_batch("DELETE FROM things").unwrap();
    ok(cli(t).arg("restore"));
    assert_eq!(
        db.query_row("SELECT id FROM things", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        7
    );
    ok(cli(t).arg("reset"));
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='things'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    ok(cli(t).arg("restore"));
    drop(db);
    ok(cli(t).arg("down"));
    let external = t.join("actual.sqlite");
    fs::write(&external, b"leave this alone").unwrap();
    recipe(
        t,
        json!({"services":{"db":{"type":"sqlite"}},"env":{"DB_DATABASE":external}}),
    );
    ok(cli(t).args(["up", "--spec", "test.json"]));
    for action in ["snapshot", "restore", "reset"] {
        assert_eq!(err(cli(t).arg(action)), "UNMANAGED_DATABASE");
    }
    assert_eq!(fs::read(external).unwrap(), b"leave this alone");
    ok(cli(t).arg("down"));
}

#[test]
fn checks_validate_paths_and_require_an_existing_site() {
    let dir = fixture();
    let t = dir.path();
    assert_eq!(err(cli(t).arg("check")), "SESSION_NOT_FOUND");
    ok(cli(t).arg("up"));
    assert_eq!(err(cli(t).arg("check")), "NO_WEB");
    ok(cli(t).arg("down"));
}

#[test]
fn memory_budget_and_priority_respect_an_existing_project() {
    let dir = fixture();
    let t = dir.path();
    ok(cli(t).arg("up"));
    fs::write(t.join("state/limits.toml"), "memory_mib=1\nmax_tasks=2\n").unwrap();
    assert_eq!(ok(cli(t).arg("capacity"))["available_slots"], 0);
    assert_eq!(
        err(cli(t).args(["run", "--heavy", "--wait", "0", "--", "/usr/bin/true"])),
        "CAPACITY_BUSY"
    );
    ok(cli(t).args(["run", "--json", "--", "/usr/bin/true"]));
    ok(cli(t).arg("down"));
    fs::write(t.join("state/limits.toml"), "max_tasks=0\n").unwrap();
    assert_eq!(err(cli(t).arg("capacity")), "INVALID_LIMITS");
}

#[test]
fn agent_tools_validate_arguments_and_scope_mutations() {
    use std::io::Write;
    let dir = fixture();
    let t = dir.path();
    let mut server = cli(t)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})).unwrap();
    for (i, (tool, args)) in [
        ("context", json!({})),
        ("capacity", json!({})),
        ("reset", json!({})),
        ("restore", json!({"confirm":false})),
        ("test", json!({"path":"tests","selection":"failed"})),
        ("check", json!({"path":"--help"})),
        ("run", json!({"argv":["/bin/echo","hello"],"timeout":5})),
        ("run", json!({"argv":["/usr/bin/true"],"timeout":0})),
    ]
    .iter()
    .enumerate()
    {
        writeln!(input,"{}",json!({"jsonrpc":"2.0","id":i+1,"method":"tools/call","params":{"name":tool,"arguments":args}})).unwrap();
    }
    drop(input);
    let r = server.wait_with_output().unwrap();
    let rows: Vec<Value> = String::from_utf8(r.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows[1]["result"]["structuredContent"]["session"], "absent");
    assert_eq!(rows[2]["result"]["structuredContent"]["sessions"], 0);
    for i in [3, 4, 5, 8] {
        assert_eq!(rows[i]["error"]["code"], -32602);
    }
    assert_eq!(
        rows[6]["result"]["structuredContent"]["error"]["code"],
        "SESSION_NOT_FOUND"
    );
    assert_eq!(rows[7]["result"]["structuredContent"]["stdout"], "hello\n");
}

fn eventually(mut condition: impl FnMut() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        sleep(25);
    }
    assert!(condition(), "condition not met within five seconds");
}

fn pid_from(path: &Path) -> i32 {
    let v: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    i32::try_from(v["pid"].as_i64().unwrap()).unwrap()
}

fn exited(pid: i32) -> bool {
    unsafe {
        libc::kill(pid, 0) < 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

#[test]
fn restart_reclaims_orphaned_workers() {
    let tmp = fixture();
    let t = tmp.path();
    recipe(
        t,
        json!({"processes":{"worker":{"command":["/bin/sh","-c",
        "trap '' HUP TERM; /bin/sleep 15 & echo $! > child; trap - TERM; wait"]}}}),
    );
    let up = ok(cli(t).args(["up", "--spec", "test.json"]));
    let dir = t.join("state/sessions").join(up["id"].as_str().unwrap());
    let file = dir.join("proc-worker.pid");
    let old = pid_from(&file);
    let worker = || {
        fs::read_to_string(t.join("project/child"))
            .unwrap_or_default()
            .trim()
            .parse::<i32>()
            .ok()
    };
    eventually(|| worker().is_some());
    let orphan = worker().unwrap();
    assert_eq!(unsafe { libc::getpgid(orphan) }, old);
    assert_eq!(unsafe { libc::kill(old, libc::SIGKILL) }, 0);
    eventually(|| pid_from(&file) != old && worker().is_some_and(|p| p != orphan));
    let replacement = worker().unwrap();
    ok(cli(t).arg("down"));
    eventually(|| exited(orphan) && exited(replacement));
}

#[test]
fn disk_watermark_refuses_work_but_allows_cleanup_and_recovery() {
    let dir = fixture();
    let t = dir.path();
    ok(cli(t).arg("up"));
    let file = t.join("state/limits.toml");
    fs::write(&file, "min_free_mib=999999999").unwrap();
    assert_eq!(
        err(cli(t).args(["run", "--", "/usr/bin/touch", "bad"])),
        "LOW_DISK"
    );
    assert!(!t.join("project/bad").exists());
    ok(cli(t).arg("down"));
    assert_eq!(err(cli(t).arg("up")), "LOW_DISK");
    ok(cli(t).arg("gc"));
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
    fs::remove_file(file).unwrap();
    ok(cli(t).arg("up"));
    ok(cli(t).arg("down"));
}

#[test]
fn duplicated_ports_are_rejected_before_workers_start() {
    let dir = fixture();
    let t = dir.path();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let p = json!({"command":["/usr/bin/touch","bad"],"port":port});
    recipe(t, json!({"processes":{"one":p,"two":p}}));
    assert_eq!(err(cli(t).args(["up", "--spec", "test.json"])), "PORT_BUSY");
    assert!(!t.join("project/bad").exists());
    assert_eq!(ok(cli(t).arg("status"))["sessions"], json!([]));
}

#[test]
fn owner_loss_cancels_long_task_after_grace_period() {
    let dir = fixture();
    let t = dir.path();
    let mut owner = Command::new("/bin/sleep").arg("25").spawn().unwrap();
    ok(cli(t).args(["up", "--owner-pid", &owner.id().to_string()]));
    let mut task = cli(t)
        .args([
            "run",
            "--heavy",
            "--",
            "/bin/sh",
            "-c",
            "echo $$ > child; exec /bin/sleep 15",
        ])
        .spawn()
        .unwrap();
    eventually(|| t.join("project/child").is_file());
    owner.kill().unwrap();
    owner.wait().unwrap();
    eventually(|| task.try_wait().unwrap().is_some());
    assert_eq!(task.wait().unwrap().code(), Some(130));
    eventually(|| ok(cli(t).arg("status"))["sessions"] == json!([]));
    assert_eq!(ok(cli(t).arg("capacity"))["running"], 0);
    let worker = fs::read_to_string(t.join("project/child"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(exited(worker));
}

#[test]
fn resume_expires_only_overdue_sessions() {
    let dir = fixture();
    let t = dir.path();
    let a = ok(cli(t).args(["up", "--idle-timeout", "1"]));
    let b = ok(cli(t).current_dir(t).args(["up", "--idle-timeout", "90"]));
    let f = t.join("state/watcher.pid");
    eventually(|| f.is_file());
    let pid = pid_from(&f);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    sleep(1450);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    let session_dir = |s: &Value| t.join("state/sessions").join(s["id"].as_str().unwrap());
    eventually(|| !session_dir(&a).exists());
    assert!(session_dir(&b).exists());
    assert_eq!(ok(cli(t).current_dir(t).arg("up"))["id"], b["id"]);
    ok(cli(t).current_dir(t).arg("down"));
}

#[test]
fn interrupted_client_cannot_leave_a_task_for_the_next_client() {
    let dir = fixture();
    let t = dir.path();
    let up = ok(cli(t).arg("up"));
    let f = t.join("state/watcher.pid");
    eventually(|| f.is_file());
    let mut client = cli(t)
        .args([
            "run",
            "--",
            "/bin/sh",
            "-c",
            "echo $$ > child; exec /bin/sleep 15",
        ])
        .spawn()
        .unwrap();
    eventually(|| t.join("project/child").is_file());
    let pid = pid_from(&f);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    client.kill().unwrap();
    client.wait().unwrap();
    eventually(|| exited(pid));
    let worker = fs::read_to_string(t.join("project/child"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(ok(cli(t).arg("doctor"))["recovery"]["abandoned_tasks"], 1);
    let second = ok(cli(t).args(["run", "--json", "--", "/usr/bin/true"]));
    assert_eq!(second["id"], up["id"]);
    eventually(|| exited(worker));
    assert_eq!(ok(cli(t).arg("doctor"))["recovery"]["abandoned_tasks"], 0);
    ok(cli(t).arg("down"));
}

#[test]
fn gc_preserves_ready_data_when_metadata_becomes_unreadable() {
    let dir = fixture();
    let t = dir.path();
    recipe(t, json!({"services":{"db":{"type":"sqlite"}}}));
    let up = ok(cli(t).args(["up", "--spec", "test.json"]));
    let path = t.join("state/sessions").join(up["id"].as_str().unwrap());
    let file = path.join("session.json");
    let bytes = fs::read(&file).unwrap();
    let db = path.join("db.sqlite");
    fs::write(&db, b"preserve").unwrap();
    fs::write(&file, b"{").unwrap();
    ok(cli(t).arg("gc"));
    assert_eq!(
        ok(cli(t).arg("doctor"))["recovery"]["unreadable_sessions"],
        1
    );
    assert_eq!(
        ok(cli(t).arg("status"))["sessions"][0]["status"],
        "unreadable"
    );
    assert_eq!(fs::read(&db).unwrap(), b"preserve");
    fs::write(file, bytes).unwrap();
    ok(cli(t).arg("down"));
    assert!(!db.exists());
}

fn stats_cli(t: &Path) -> Command {
    let mut cmd = cli(t);
    for name in [
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CLAUDECODE",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
        "ESFUMO_CLIENT",
        "ESFUMO_STATS",
    ] {
        cmd.env_remove(name);
    }
    cmd
}

#[test]
fn stats_attribute_real_jobs_to_clients_and_original_session_without_secrets() {
    let dir = fixture();
    let t = dir.path();
    let report = || ok(stats_cli(t).args(["stats", "--last", "5"]));
    assert_eq!(report()["total"]["calls"], 0);
    assert!(!t.join("state").exists());
    let active = ok(stats_cli(t)
        .env("CODEX_THREAD_ID", "private-thread")
        .arg("up"));
    let run = stats_cli(t)
        .current_dir(t)
        .env("CLAUDECODE", "1")
        .args([
            "--session",
            active["id"].as_str().unwrap(),
            "run",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "echo sensitive-value; exit 7",
        ])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(7));
    assert!(String::from_utf8_lossy(&run.stdout).contains("sensitive-value"));
    ok(stats_cli(t).arg("down"));
    ok(stats_cli(t).arg("down"));
    ok(stats_cli(t).arg("context"));
    assert!(
        stats_cli(t)
            .arg("internal-recover")
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        err(stats_cli(t).current_dir(t).args(["check", "/private-url"])),
        "SESSION_NOT_FOUND"
    );
    let summary = report();
    assert_eq!(summary["projects"], 2);
    assert_eq!(summary["total"]["calls"], 4);
    assert_eq!(summary["total"]["failures"], 2);
    assert_eq!(summary["agents"]["codex"]["calls"], 1);
    assert_eq!(summary["agents"]["claude"]["failures"], 1);
    assert_eq!(summary["agents"]["custom"]["calls"], 2);
    assert!(summary["total"]["cpu_us"].as_u64().unwrap() > 0);
    assert!(summary["total"]["peak_rss_bytes"].as_u64().unwrap() > 0);
    let output = ok(stats_cli(t).args(["stats", "--project", "--days", "1", "--last", "2"]));
    assert_eq!(output["total"]["calls"], 3);
    assert_eq!(output["commands"]["run"]["failures"], 1);
    assert_eq!(output["last"].as_array().unwrap().len(), 2);
    assert_eq!(output["last"][0]["command"], "down");
    assert_eq!(output["last"][1]["exit_code"], 7);
    assert_eq!(output["last"][1]["project"], output["project"]);
    assert_eq!(report(), summary);
    let raw = fs::read_to_string(t.join("state/usage.jsonl")).unwrap();
    for secret in [
        "sensitive-value",
        "private-url",
        "private-thread",
        "/bin/sh",
        t.to_str().unwrap(),
        active["id"].as_str().unwrap(),
    ] {
        assert!(!raw.contains(secret));
    }
}

#[test]
fn stats_disabled_or_unwritable_preserves_task_semantics() {
    let dir = fixture();
    let t = dir.path();
    let off = |cmd: &str| ok(stats_cli(t).env("ESFUMO_STATS", "0").arg(cmd));
    off("up");
    off("down");
    assert_eq!(off("stats")["recording"], false);
    assert!(!t.join("state/usage.jsonl").exists());
    let target = t.join("protected");
    fs::write(&target, "preserved").unwrap();
    std::os::unix::fs::symlink(&target, t.join("state/usage.jsonl")).unwrap();
    let task = stats_cli(t)
        .args(["run", "--", "/bin/echo", "plain"])
        .output()
        .unwrap();
    assert!(task.status.success());
    assert_eq!(task.stdout, b"plain\n");
    assert!(task.stderr.is_empty());
    assert_eq!(fs::read_to_string(target).unwrap(), "preserved");
}

#[test]
fn stats_rotate_and_handle_corrupt_lines_and_rolling_time_filter() {
    let dir = fixture();
    let t = dir.path();
    let record = || assert_eq!(err(stats_cli(t).arg("check")), "SESSION_NOT_FOUND");
    record();
    let file = t.join("state/usage.jsonl");
    let mut old: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    old["at"] = json!(1);
    old.as_object_mut().unwrap().remove("failure_kind");
    let mut data = format!("{old}\nbad data\n");
    data.push_str(&" ".repeat(512 * 1024 - data.len() - 1));
    data.push('\n');
    fs::write(&file, &data).unwrap();
    record();
    let all = ok(stats_cli(t).arg("stats"));
    assert_eq!(all["total"]["calls"], 2);
    assert_eq!(all["total"]["environment_failures"], 1);
    assert_eq!(all["total"]["unclassified_failures"], 1);
    assert_eq!(all["skipped"], 2);
    assert_eq!(
        ok(stats_cli(t).args(["stats", "--days", "1"]))["total"]["calls"],
        1
    );
    fs::write(&file, data).unwrap();
    record();
    assert_eq!(ok(stats_cli(t).arg("stats"))["total"]["calls"], 2);
    assert!(fs::metadata(file).unwrap().len() < 512);
}

#[test]
fn stats_parallel_clients_do_not_interleave_records() {
    let dir = fixture();
    let t = dir.path();
    let jobs: Vec<_> = (0..12)
        .map(|i| {
            let path = t.join(format!("project-{i}"));
            fs::create_dir(&path).unwrap();
            stats_cli(t)
                .current_dir(path)
                .arg("check")
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut job in jobs {
        assert_eq!(job.wait().unwrap().code(), Some(1));
    }
    let report = ok(stats_cli(t).arg("stats"));
    assert_eq!(report["skipped"], 0);
    assert_eq!(report["total"]["calls"], 12);
    assert_eq!(report["projects"], 12);
}
