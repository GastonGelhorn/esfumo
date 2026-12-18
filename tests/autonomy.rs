use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

struct Project {
    tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("es-a")
            .tempdir_in("/tmp")
            .unwrap();
        let root = tmp.path().join("project");
        fs::create_dir(&root).unwrap();
        Self { tmp, root }
    }

    fn local_runtimes(&self) {
        let runtimes = std::env::var_os("ESFUMO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".esfumo"))
            .join("runtimes");
        if runtimes.is_dir() {
            fs::create_dir_all(self.tmp.path().join("store")).unwrap();
            symlink(runtimes, self.tmp.path().join("store/runtimes")).unwrap();
        }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_esfumo"));
        cmd.current_dir(&self.root)
            .env("ESFUMO_HOME", self.tmp.path().join("store"))
            .env("ESFUMO_AGENT", "autonomy");
        cmd
    }

    fn run(&self, args: &[&str], code: i32) -> Value {
        let out = self.cmd().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        let bytes = if out.stdout.is_empty() {
            out.stderr
        } else {
            out.stdout
        };
        serde_json::from_slice(&bytes).unwrap()
    }

    fn write(&self, file: &str, data: &str) {
        let path = self.root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn commit(&self) {
        for args in [
            vec!["init", "-q"],
            vec!["add", "."],
            vec!["commit", "-qm", "fixture"],
        ] {
            assert!(
                Command::new("/usr/bin/git")
                    .current_dir(&self.root)
                    .args([
                        "-c",
                        "user.name=Esfumo",
                        "-c",
                        "user.email=test@example.test",
                        "-c",
                        "commit.gpgsign=false",
                        "-c",
                        "core.hooksPath=/dev/null"
                    ])
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
}

fn locked_projects(root: &Path) {
    fs::create_dir_all(root).unwrap();
    for manifest in ["composer.json", "package.json"] {
        fs::write(
            root.join(manifest),
            r#"{"scripts":{"postinstall":"touch ran"}}"#,
        )
        .unwrap();
    }
    fs::write(root.join("composer.lock"), "{}").unwrap();
    fs::write(root.join("package-lock.json"), "{}").unwrap();
}

#[test]
fn prepare_checks_then_recovers_missing_dependencies_for_both_managers() {
    let p = Project::new();
    let src = p.tmp.path().join("source");
    locked_projects(&p.root);
    locked_projects(&src);
    p.write("../source/vendor/autoload.php", "original");
    p.write("../source/node_modules/library/a.js", "unchanged");
    p.write(".env.example", "DB_CONNECTION=mysql\nSESSION_DRIVER=redis");
    p.write(
        ".env.testing",
        "DB_CONNECTION=pgsql\nDB_PASSWORD=private-value\nDB_HOST=remote.example",
    );
    let v = p.run(&["prepare", "--check"], 1);
    assert_eq!(v["dependencies"]["vendor"]["status"], "missing");
    assert_eq!(v["dependencies"]["node_modules"]["status"], "missing");
    assert!(!v.to_string().contains("remote.example"));
    assert!(!v.to_string().contains("private-value"));
    assert_eq!(v["warnings"], json!(["EXTERNAL_DATABASE"]));
    assert_eq!(
        v["suggested_services"],
        json!({"db":{"type":"postgresql"},"redis":{"type":"redis"}})
    );
    assert!(!p.root.join("vendor").exists());
    let v = p.run(&["prepare", "--from", "../source"], 0);
    assert_eq!(v["ready"], true);
    assert_eq!(v["dependencies"]["vendor"]["status"], "cloned");
    assert_eq!(v["dependencies"]["node_modules"]["status"], "cloned");
    p.write("vendor/autoload.php", "altered");
    assert_eq!(
        fs::read_to_string(src.join("vendor/autoload.php")).unwrap(),
        "original"
    );
    assert_eq!(
        p.run(&["prepare"], 0)["dependencies"]["vendor"]["status"],
        "present"
    );
    assert!(!p.root.join("ran").exists());
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
}

#[test]
fn prepare_scopes_ignore_unrelated_locks_manifests_and_pins() {
    let p = Project::new();
    assert_eq!(
        p.run(&["prepare", "--only", "php"], 1)["error"]["code"],
        "INVALID_MANIFEST"
    );
    locked_projects(&p.root);
    locked_projects(&p.tmp.path().join("source"));
    p.write("../source/vendor/autoload.php", "original");
    p.write("../source/node_modules/library/a.js", "unchanged");
    p.write("yarn.lock", "");
    p.write(".node-version", "99");
    assert_eq!(
        p.run(&["prepare", "--from", "../source"], 1)["issues"][0]["code"],
        "MANUAL_INSTALL"
    );
    let check = p.run(&["prepare", "--only", "php", "--check"], 1);
    assert_eq!(check["dependencies"]["vendor"]["status"], "missing");
    let php = p.run(&["prepare", "--only", "php", "--from", "../source"], 0);
    assert_eq!(php["dependencies"]["vendor"]["status"], "cloned");
    assert!(php["runtimes"]["node"].is_null());
    assert!(!p.root.join("node_modules").exists());
    assert_eq!(
        p.run(&["prepare", "--only", "node"], 1)["issues"][0]["code"],
        "MANUAL_INSTALL"
    );
    fs::remove_file(p.root.join("yarn.lock")).unwrap();
    fs::remove_file(p.root.join(".node-version")).unwrap();
    p.write("composer.json", "invalid");
    p.write(".php-version", "99");
    let node = p.run(&["prepare", "--only", "node", "--from", "../source"], 0);
    assert_eq!(node["dependencies"]["node_modules"]["status"], "cloned");
    assert!(node["runtimes"]["php"].is_null());
    assert_eq!(
        fs::read_to_string(p.root.join("vendor/autoload.php")).unwrap(),
        "original"
    );
}

#[test]
fn artisan_keeps_ansi_counts_and_exit_even_when_output_is_too_small() {
    let p = Project::new();
    p.write(".env", "API_TOKEN=never-print\n");
    p.write("bin/artisan", r#"echo 'Start never-print'
/usr/bin/yes noisy | /usr/bin/head -n 90000
echo 'never-print'
printf '\033[1m  Tests:\033[0m    2 failed, 1 skipped, 1000 passed (2048 assertions)\n  Duration: 5.1s\n'
exit 2
"#);
    for limit in ["1", "192"] {
        let out = p.run(
            &[
                "run",
                "--json",
                "--max-output",
                limit,
                "--",
                "/bin/sh",
                "bin/artisan",
                "test",
            ],
            2,
        );
        assert_eq!(
            out["tests"],
            json!({"passed":1000,"failed":2,"skipped":1,"total":1003,"assertions":2048})
        );
        assert_eq!(out["exit_code"], 2);
        assert_eq!(out["truncated"], true);
        assert!(!out.to_string().contains("never-print"));
        let stdout = out["stdout"].as_str().unwrap();
        assert!(stdout.len() <= limit.parse().unwrap());
        if limit == "192" {
            assert!(stdout.starts_with("Start ***\n"));
            assert!(stdout.ends_with("Duration: 5.1s\n"));
        }
    }
    p.write(
        "bin/artisan",
        "echo 'Tests:    1 warning, 2 passed (1 assertion)'",
    );
    let out = p.run(
        &["run", "--json", "--", "/bin/sh", "bin/artisan", "test"],
        0,
    );
    assert_eq!(out["tests"]["warnings"], 1);
    assert_eq!(out["tests"]["total"], 3);
    let stats = p.run(&["stats"], 0);
    assert_eq!(stats["total"]["project_failures"], 2);
    assert_eq!(stats["total"]["passed_with_warnings"], 1);
    for text in [
        "Tests: 42 nope (9 assertions)",
        "Tests: 3 passed, 1 passed (3 assertions)",
        "Tests: 4 passed (NaN assertions)",
    ] {
        p.write("bin/artisan", &format!("echo '{text}'"));
        assert!(
            p.run(
                &["run", "--json", "--", "/bin/sh", "bin/artisan", "test"],
                0
            )["tests"]
                .is_null()
        );
    }
}

#[test]
fn elasticsearch_is_explicit_versioned_and_never_uses_an_external_database() {
    let p = Project::new();
    p.write("config/elasticsearch.php", "<?php");
    let inspect = p.run(&["plan"], 0);
    assert_eq!(inspect["packages"], json!([]));
    let plan = p.run(&["plan", "--elasticsearch", "6.8.2"], 0);
    assert_eq!(plan["restricted"], true);
    assert_eq!(
        plan["packages"],
        json!([{"name":"elasticsearch","version":"6.8.2","installed":false}])
    );
    let ctx = p.run(&["context", "--elasticsearch", "6.8.2"], 0);
    assert_eq!(ctx["managed_services"], json!(["elasticsearch"]));
    assert_eq!(ctx["external_services"], json!([]));
    for spec in [
        json!({"services":{"elasticsearch":{"type":"elasticsearch"}}}),
        json!({"services":{"elasticsearch":{"type":"elasticsearch","version":"8"}}}),
        json!({"services":{"db":{"type":"elasticsearch","version":"6.8.2"}}}),
        json!({"services":{"elasticsearch":{"type":"elasticsearch","version":"6.8.2"}},"processes":{"elasticsearch":{"command":["sleep","1"],"port":9200}}}),
    ] {
        p.write("bad.json", &spec.to_string());
        assert_eq!(
            p.run(&["plan", "--spec", "bad.json"], 1)["error"]["code"],
            "INVALID_SPEC"
        );
    }
    p.write(".env", "DB_HOST=remote.example");
    assert_eq!(
        p.run(&["up", "--elasticsearch", "6.8.2"], 1)["error"]["code"],
        "UNSAFE_DATABASE"
    );
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
}

#[test]
#[ignore = "native macOS download and local JDK 21"]
fn ephemeral_elasticsearch_is_loopback_only_and_releases_the_index_and_port() {
    let p = Project::new();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = other.local_addr().unwrap().port();
    p.write("local.json",&json!({"env":{"ELASTICSEARCH_PORT":port.to_string(),"ELASTICSEARCH_HOST":"invalid.example"}}).to_string());
    let result = p.run(
        &[
            "run",
            "--json",
            "--spec",
            "local.json",
            "--elasticsearch",
            "6.8.2",
            "--",
            "/bin/sh",
            "-eu",
            "-c",
            &format!(
                r#"test "$ELASTICSEARCH_HOST" = 127.0.0.1
           test "$ELASTICSEARCH_PORT" != "{port}"
           /usr/bin/nc -z -w 1 127.0.0.1 {port} && exit 4
           /usr/bin/curl -q -fsS --noproxy '*' -X PUT "$ELASTICSEARCH_URL/example" >/dev/null
           /usr/bin/curl -q -fsS --noproxy '*' "$ELASTICSEARCH_URL/example" >/dev/null
           echo "$ELASTICSEARCH_PORT""#
            ),
        ],
        0,
    );
    let used = result["stdout"]
        .as_str()
        .unwrap()
        .trim()
        .parse::<u16>()
        .unwrap();
    assert!(std::net::TcpStream::connect(("127.0.0.1", used)).is_err());
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
    assert_eq!(
        fs::read_dir(p.tmp.path().join("store/sessions"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn service_hints_are_allowlisted_and_respect_testing_overrides() {
    let p = Project::new();
    p.write("config/elasticsearch.php", "<?php exit(1);");
    p.write(
        ".env.example",
        "OPENSEARCH_HOST=private.example\nRABBITMQ_PASSWORD=topsecret\nSCOUT_DRIVER=typesense",
    );
    p.write(".env.testing", "RABBITMQ_ENABLED=false");
    p.write(
        "composer.json",
        r#"{"require":{"solarium/solarium":"*","meilisearch/meilisearch-php":"^1"}}"#,
    );
    p.write(
        "package.json",
        r#"{"devDependencies":{"kafkajs":"*","@elastic/elasticsearch":"*"}}"#,
    );
    for v in [p.run(&["context"], 0), p.run(&["prepare", "--check"], 1)] {
        assert_eq!(
            v["external_services"],
            json!([
                "elasticsearch",
                "kafka",
                "meilisearch",
                "opensearch",
                "solr",
                "typesense"
            ])
        );
        assert!(!v.to_string().contains("private.example"));
        assert!(!v.to_string().contains("topsecret"));
    }
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
}

#[test]
fn prepare_reports_incompatible_manifest_pins_before_cloning() {
    let p = Project::new();
    p.write("composer.json", r#"{"require":{"php":"^8.5"}}"#);
    p.write(".php-version", "8.4");
    p.write("package.json", r#"{"engines":{"node":">=24"}}"#);
    p.write(".nvmrc", "22");
    let v = p.run(&["prepare"], 1);
    assert_eq!(v["issues"].as_array().unwrap().len(), 2);
    assert_eq!(v["issues"][0]["code"], "RUNTIME_MISMATCH");
    assert_eq!(v["issues"][1]["code"], "RUNTIME_MISMATCH");
    assert_eq!(v["dependencies"], json!({}));
    p.write(".php-version", "7.4");
    assert!(
        p.run(&["prepare"], 1)
            .to_string()
            .contains("RUNTIME_UNAVAILABLE")
    );
}

#[test]
fn prepare_requires_locked_inputs_and_never_replaces_invalid_targets() {
    let p = Project::new();
    p.write("package.json", "{}");
    assert_eq!(
        p.run(&["prepare", "--install"], 1)["issues"][0]["code"],
        "LOCKFILE_REQUIRED"
    );
    p.write("package-lock.json", "{}");
    p.write("profile.json", r#"{"restricted":true}"#);
    assert_eq!(
        p.run(&["prepare", "--install", "--spec", "profile.json"], 1)["issues"][0]["code"],
        "RESTRICTED"
    );
    symlink("../missing", p.root.join("node_modules")).unwrap();
    assert_eq!(
        p.run(&["prepare"], 1)["issues"][0]["code"],
        "UNSAFE_DEPENDENCIES"
    );
    assert!(p.root.join("node_modules").is_symlink());
}

#[test]
fn mcp_allows_local_checks_and_rejects_external_install_or_invalid_runner() {
    let p = Project::new();
    p.write("package.json", "{}");
    let mut mcp = p
        .cmd()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    writeln!(stdin,"{}",json!({"id":1,"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":"2025-11-25"}})).unwrap();
    for (i, (tool, args)) in [
        ("prepare", json!({"check":true})),
        ("prepare", json!({"install":true})),
        ("test", json!({"runner":"bogus"})),
        (
            "test",
            json!({"runner":"vitest","selection":"failed","strict_coverage":true}),
        ),
        ("prepare", json!({"check":true,"only":"node"})),
        ("prepare", json!({"check":true,"only":"all"})),
        ("test", json!({"strict_coverage":"true"})),
    ]
    .into_iter()
    .enumerate()
    {
        writeln!(stdin,"{}",json!({"id":i+2,"jsonrpc":"2.0","method":"tools/call","params":{"name":tool,"arguments":args}})).unwrap();
    }
    drop(stdin);
    let response = mcp.wait_with_output().unwrap();
    assert!(response.status.success());
    let replies: Vec<Value> = std::str::from_utf8(&response.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies[1]["result"]["structuredContent"]["issues"][0]["code"],
        "LOCKFILE_REQUIRED"
    );
    assert_eq!(replies[2]["error"]["code"], -32602);
    assert_eq!(replies[3]["error"]["code"], -32602);
    assert_eq!(
        replies[4]["result"]["structuredContent"]["error"]["code"],
        "NO_FAILED_TESTS"
    );
    assert_eq!(
        replies[5]["result"]["structuredContent"]["issues"][0]["code"],
        "LOCKFILE_REQUIRED"
    );
    assert_eq!(replies[6]["error"]["code"], -32602);
    assert_eq!(replies[7]["error"]["code"], -32602);
}

#[test]
#[ignore = "native macOS downloads"]
fn explicit_locked_install_disables_package_scripts_and_publishes_only_dependencies() {
    let p = Project::new();
    p.local_runtimes();
    let script = format!("touch {}", p.root.join("forbidden").display());
    p.write(
        "package.json",
        &json!({"name":"example","version":"1.0.0","scripts":{"postinstall":script}}).to_string(),
    );
    p.write("package-lock.json",r#"{"name":"example","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"example","version":"1.0.0"}}}"#);
    p.write(
        "composer.json",
        &json!({"name":"test/example","scripts":{"post-install-cmd":script}}).to_string(),
    );
    p.write("composer.lock",r#"{"content-hash":"8312cd84b3a375aeb014cae477e220f8","packages":[],"packages-dev":[],"platform":{},"platform-dev":{},"aliases":[],"minimum-stability":"stable","stability-flags":{},"prefer-stable":false,"prefer-lowest":false}"#);
    assert_eq!(
        p.run(&["prepare"], 1)["issues"][0]["code"],
        "DEPENDENCY_MISS"
    );
    let v = p.run(&["prepare", "--install"], 0);
    assert_eq!(v["dependencies"]["vendor"]["status"], "installed");
    assert_eq!(v["dependencies"]["node_modules"]["status"], "installed");
    assert!(p.root.join("vendor/autoload.php").is_file());
    assert!(p.root.join("node_modules").is_dir());
    assert!(!p.root.join("forbidden").exists());
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
}

#[test]
#[ignore = "native macOS downloads"]
fn phpunit_requires_a_complete_clean_report_to_relax_coverage() {
    let p = Project::new();
    p.local_runtimes();
    p.write("composer.json", "{}");
    p.write(
        "vendor/bin/phpunit",
        r#"<?php
$report = $argv[array_search('--log-junit', $argv) + 1];
file_put_contents($report, file_get_contents('report.xml'));
echo file_get_contents('runner.txt');
exit(1);
"#,
    );
    let warning = "There was 1 PHPUnit test runner warning:\n\n1) No code coverage driver available\n\nOK, but there were issues!\nTests: 1, Assertions: 2, PHPUnit Warnings: 1.\n";
    p.write("runner.txt", warning);
    p.write(
        "report.xml",
        r#"<testsuite><testcase name="a"/></testsuite>"#,
    );
    let out = p.run(&["test", "--restricted"], 0);
    assert_eq!(out["status"], "passed_with_warnings");
    assert_eq!(out["runner_exit_code"], 1);
    assert_eq!(out["exit_code"], 0);
    assert_eq!(out["warnings"], json!(["COVERAGE_DRIVER_UNAVAILABLE"]));
    let strict = p.run(&["test", "--strict-coverage"], 1);
    assert_eq!(strict["status"], "failed");
    assert_eq!(strict["error"]["code"], "COVERAGE_DRIVER_UNAVAILABLE");
    for bad in [
        warning.replace("Warnings: 1", "Warnings: 2"),
        warning.replace("Tests: 1", "Tests: 2"),
        format!("{}\n{warning}", "x".repeat(33000)),
    ] {
        p.write("runner.txt", &bad);
        assert_eq!(p.run(&["test"], 1)["status"], "failed");
    }
    p.write("runner.txt", warning);
    for report in [
        "",
        "<testcase name='a'/><testcase name='b'><skipped/></testcase>",
        "<testcase name='a'/><testcase name='b'><failure>wrong input</failure></testcase>",
    ] {
        p.write("report.xml", &format!("<testsuite>{report}</testsuite>"));
        assert_ne!(p.run(&["test"], 1)["status"], "passed_with_warnings");
    }
    let stats = p.run(&["stats"], 0);
    assert_eq!(stats["total"]["passed_with_warnings"], 1);
    assert_eq!(stats["total"]["project_failures"], 1);
}

#[test]
#[ignore = "native macOS downloads"]
fn search_diagnostics_keep_all_failures_and_distinguish_mixed_suites() {
    let p = Project::new();
    p.local_runtimes();
    p.write("composer.json", "{}");
    p.write(
        "vendor/bin/phpunit",
        r#"<?php
file_put_contents($argv[3], file_get_contents('report.xml'));
exit(2);
"#,
    );
    let service =
        "<testcase name='search'><error>No alive nodes found in your cluster</error></testcase>";
    for count in [0, 11] {
        let assertions = (0..count)
            .map(|i| format!("<testcase name='a{i}'><failure>different {i}</failure></testcase>"))
            .collect::<String>();
        p.write(
            "report.xml",
            &format!("<testsuite>{assertions}{service}</testsuite>"),
        );
        let v = p.run(&["test"], 2);
        assert_eq!(v["error"]["code"], "SEARCH_UNAVAILABLE");
        assert_eq!(v["search_failures"], 1);
        assert_eq!(v["failed"], count + 1);
        assert_eq!(v["exit_code"], 2);
    }
    let stats = p.run(&["stats"], 0);
    assert_eq!(stats["total"]["environment_failures"], 1);
    assert_eq!(stats["total"]["unclassified_failures"], 1);
}

#[test]
#[ignore = "native macOS downloads"]
fn changed_and_failed_work_across_php_and_vitest_in_one_checkout() {
    let p = Project::new();
    p.local_runtimes();
    p.write("composer.json", "{}");
    p.write("package.json", "{}");
    p.write("vendor/bin/phpunit",r#"<?php
$report = $argv[array_search('--log-junit', $argv) + 1];
$ok = in_array('--filter', $argv) || in_array('./tests/Unit/PriceTest.php',$argv);
file_put_contents($report, '<testsuite><testcase class="Price" name="test_price">'.($ok?'':'<failure>wrong input</failure>').'</testcase></testsuite>');
exit((int)!$ok);
"#);
    p.write(
        "node_modules/vitest/vitest.mjs",
        r#"import fs from 'node:fs';
const path = process.argv.find(a => a.startsWith('--outputFile=')).split('=')[1];
const failure = process.argv.includes('-t') ? '' : '<failure>synthetic</failure>';
fs.writeFileSync(path, '<testsuite><testcase name="price">'+ failure +'</testcase></testsuite>');
process.exitCode = Number(Boolean(failure));
"#,
    );
    for f in [
        "app/Price.php",
        "tests/Unit/PriceTest.php",
        "src/Price.ts",
        "src/Price.test.ts",
    ] {
        p.write(f, "initial");
    }
    p.commit();
    p.write("src/Price.test.ts", "changed");
    let js = p.run(&["test", "--changed"], 1);
    assert_eq!(js["runner"], "vitest");
    assert_eq!(js["selection"], "changed");
    p.write("src/Price.test.ts", "initial");
    p.write("src/Price.ts", "changed");
    p.write("app/Price.php", "changed");
    let v = p.run(&["test", "--changed"], 1);
    assert_eq!(v["selection"], "mixed");
    assert_eq!(v["passed"], 1);
    assert_eq!(v["failed"], 1);
    assert_eq!(v["runners"][0]["selection"], "related");
    assert_eq!(v["runners"][1]["selection"], "related");
    let retry = p.run(&["test", "--failed"], 0);
    assert_eq!(retry["runner"], "vitest");
    assert_eq!(retry["passed"], 1);
    p.write("src/unmapped.ts", "changed");
    assert_eq!(
        p.run(&["test", "--changed", "--runner", "vitest"], 1)["selection"],
        "full_fallback"
    );
    let explicit = p.run(&["test", "src/Price.test.ts"], 1);
    assert_eq!(explicit["runner"], "vitest");
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
}

#[test]
fn prepare_refuses_incomplete_sources_and_foreign_session_ownership() {
    let p = Project::new();
    for dir in ["", "../source/"] {
        p.write(&format!("{dir}composer.json"), "{}");
        p.write(&format!("{dir}composer.lock"), "{}");
    }
    p.write("../source/vendor/partial", "incomplete");
    let v = p.run(&["prepare", "--from", "../source"], 1);
    assert_eq!(v["issues"][0]["code"], "DEPENDENCY_MISS");
    assert!(!p.root.join("vendor").exists());
    p.write("empty.json", r#"{"runtime":null}"#);
    p.run(&["up", "--spec", "empty.json"], 0);
    assert_eq!(
        p.run(&["--agent", "another", "prepare", "--check"], 1)["error"]["code"],
        "WORKSPACE_BUSY"
    );
    assert_eq!(p.run(&["prepare"], 1)["error"]["code"], "SESSION_ACTIVE");
    assert_eq!(
        p.run(&["prepare", "--check"], 1)["dependencies"]["vendor"]["status"],
        "missing"
    );
    p.run(&["down"], 0);
}

#[test]
fn missing_runner_for_changed_language_never_uses_an_unrelated_tool() {
    let p = Project::new();
    p.write("vendor/bin/phpunit", "unused");
    p.commit();
    p.write("src/tax.test.ts", "untracked");
    assert_eq!(
        p.run(&["test", "--changed"], 1)["error"]["code"],
        "DEPENDENCY_MISS"
    );
    assert_eq!(
        p.run(&["test", "--changed", "--runner", "phpunit"], 1)["error"]["code"],
        "NO_MATCHING_TESTS"
    );
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
}

#[test]
#[ignore = "native macOS downloads"]
fn pnpm_install_skips_lifecycle_scripts_and_preserves_a_frozen_lock() {
    let p = Project::new();
    p.local_runtimes();
    let script = format!("touch {}", p.root.join("forbidden").display());
    p.write(
        "package.json",
        &json!({"name":"example","version":"1.0.0","scripts":{"postinstall":script}}).to_string(),
    );
    let lock = "lockfileVersion: '9.0'\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\nimporters:\n  .: {}\n";
    p.write("pnpm-lock.yaml", lock);
    let v = p.run(&["prepare", "--install"], 0);
    assert_eq!(v["dependencies"]["node_modules"]["manager"], "pnpm");
    assert_eq!(v["dependencies"]["node_modules"]["status"], "installed");
    assert_eq!(
        fs::read_to_string(p.root.join("pnpm-lock.yaml")).unwrap(),
        lock
    );
    assert!(!p.root.join("forbidden").exists());
    assert_eq!(p.run(&["status"], 0)["sessions"], json!([]));
}

#[test]
#[ignore = "native macOS downloads"]
fn pytest_reports_the_assertion_and_file_for_changed_python_modules() {
    let p = Project::new();
    p.local_runtimes();
    p.write("pytest.ini", "");
    p.write("src/shop/price.py", "initial");
    p.write("tests/shop/test_price.py", "initial");
    p.write(".gitignore", "__pycache__/\n");
    p.write("pytest.py",r#"from pathlib import Path
import sys
assert './tests/shop/test_price.py' in sys.argv
path=next(x.split('=',1)[1] for x in sys.argv if x.startswith('--junitxml='))
Path(path).write_text('''<testsuite><testcase name="test_price"><failure message="assert 101 == 100">def test_price():
tests/shop/test_price.py:4: AssertionError</failure></testcase></testsuite>''')
sys.exit(1)
"#);
    p.commit();
    p.write("src/shop/price.py", "changed");
    let v = p.run(&["test", "--changed"], 1);
    assert_eq!(v["selection"], "related");
    assert_eq!(v["runner"], "pytest");
    assert_eq!(v["failures"][0]["message"], "assert 101 == 100");
    assert_eq!(v["failures"][0]["file"], "tests/shop/test_price.py");
    assert_eq!(v["failures"][0]["line"], 4);
}
