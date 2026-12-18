use serde_json::Value;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use tempfile::{Builder, TempDir};

struct Project(TempDir);

impl Project {
    fn new() -> Self {
        let p = Builder::new().prefix("es-").tempdir_in("/tmp").unwrap();
        fs::create_dir(p.path().join("private-checkout")).unwrap();
        Self(p)
    }

    fn home(&self) -> PathBuf {
        self.0.path().join("state")
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_esfumo"));
        cmd.current_dir(self.0.path().join("private-checkout"))
            .env("ESFUMO_HOME", self.home())
            .env("ESFUMO_CLIENT", "codex")
            .env_remove("CI")
            .env_remove("ESFUMO_STATS")
            .env_remove("ESFUMO_FEEDBACK");
        cmd
    }

    fn run(&self, args: &[&str]) -> Value {
        success(self.cli().args(args).output().unwrap())
    }

    fn marker(&self) -> PathBuf {
        self.home().join("feedback.offered")
    }
}

fn success(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

const INVITE: &[&str] = &["feedback", "--invite"];

#[test]
fn feedback_is_offline_and_discovery_cannot_trigger_an_invitation() {
    let p = Project::new();
    let info = success(
        p.cli()
            .env_clear()
            .env("ESFUMO_HOME", p.home())
            .env("PATH", "")
            .arg("feedback")
            .output()
            .unwrap(),
    );
    assert_eq!(info["repository"], "GastonGelhorn/esfumo");
    assert_eq!(info["version_cli"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info["public"], true);
    assert_eq!(info["requires_approval"], true);
    assert_eq!(info["published"], false);
    assert_eq!(info["invite"], false);
    p.run(&["context"]);
    assert_eq!(p.run(INVITE)["invite"], false);
    for args in [
        &["feedback", "--publish"][..],
        &["feedback", "--rating", "5"],
        &["feedback", "--comment", "test"],
    ] {
        assert!(!p.cli().args(args).output().unwrap().status.success());
    }
    assert!(!p.home().exists());
}

#[test]
fn normal_work_never_solicits_records_or_sends_feedback() {
    let p = Project::new();
    for _ in 0..11 {
        let result = p.run(&["prepare"]);
        assert!(!result.to_string().contains("feedback"));
    }
    let fail = p
        .cli()
        .args(["run", "--json", "--", "/bin/sh", "-c", "exit 7"])
        .output()
        .unwrap();
    assert_eq!(fail.status.code(), Some(7));
    let v: Value = serde_json::from_slice(&fail.stdout).unwrap();
    assert_eq!(v["exit_code"], 7);
    assert!(!v.to_string().contains("feedback"));
    assert_eq!(p.run(&["feedback"])["invite"], false);
    assert!(!p.run(&["context"]).to_string().contains("feedback"));
    assert!(fs::read_dir(p.home()).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .contains("feedback")
    }));
}

#[test]
fn invitation_needs_recent_use_here_and_respects_opt_out() {
    let p = Project::new();
    p.run(&["prepare"]);
    for (name, value) in [
        ("CI", "1"),
        ("ESFUMO_STATS", "0"),
        ("ESFUMO_FEEDBACK", "off"),
        ("ESFUMO_CLIENT", "local"),
        ("ESFUMO_CLIENT", "claude"),
    ] {
        assert_eq!(
            success(p.cli().env(name, value).args(INVITE).output().unwrap())["invite"],
            false
        );
    }
    assert_eq!(
        success(
            p.cli()
                .current_dir(p.0.path())
                .args(INVITE)
                .output()
                .unwrap()
        )["invite"],
        false
    );
    assert!(!p.marker().exists());
    let file = p.home().join("usage.jsonl");
    let mut event: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    event["at"] = Value::from(1);
    fs::write(file, format!("{event}\n")).unwrap();
    assert_eq!(p.run(INVITE)["invite"], false);
    assert!(!p.marker().exists());
}

#[test]
fn simultaneous_clients_share_one_empty_marker_and_no_transcript() {
    let p = Project::new();
    let clients = ["codex", "claude"];
    for agent in clients {
        success(
            p.cli()
                .env("ESFUMO_CLIENT", agent)
                .arg("prepare")
                .output()
                .unwrap(),
        );
    }
    let prior = fs::read(p.home().join("usage.jsonl")).unwrap();
    let mut jobs = vec![];
    for agent in clients {
        jobs.push(
            p.cli()
                .env("ESFUMO_CLIENT", agent)
                .args(INVITE)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    let replies: Vec<_> = jobs
        .into_iter()
        .map(|j| success(j.wait_with_output().unwrap()))
        .collect();
    assert_eq!(replies.iter().filter(|v| v["invite"] == true).count(), 1);
    for reply in replies {
        assert_eq!(reply["published"], false);
        for key in [
            "agent",
            "project",
            "command",
            "comment",
            "private-checkout",
            "codex",
            "claude",
        ] {
            assert!(!reply.to_string().contains(key));
        }
    }
    let meta = fs::metadata(p.marker()).unwrap();
    assert_eq!(meta.len(), 0);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(p.run(INVITE)["invite"], false);
    assert_eq!(fs::read(p.home().join("usage.jsonl")).unwrap(), prior);
    success(
        p.cli()
            .current_dir(p.0.path())
            .arg("prepare")
            .output()
            .unwrap(),
    );
    assert_eq!(
        success(
            p.cli()
                .current_dir(p.0.path())
                .args(INVITE)
                .output()
                .unwrap()
        )["invite"],
        false
    );
}

#[test]
fn broken_usage_or_marker_silently_suppresses_the_offer() {
    let p = Project::new();
    p.run(&["prepare"]);
    let outside = p.0.path().join("outside");
    fs::write(&outside, "untouched").unwrap();
    symlink(&outside, p.marker()).unwrap();
    assert_eq!(p.run(INVITE)["invite"], false);
    assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    fs::remove_file(p.marker()).unwrap();
    fs::write(p.home().join("usage.jsonl"), "malformed\n").unwrap();
    assert_eq!(p.run(INVITE)["invite"], false);
    assert!(!p.marker().exists());
    assert!(p.run(&["prepare"])["ready"] == true);
}

const START: &[&str] = &["context", "--invite"];

#[test]
fn ask_on_first_use_and_treat_no_or_silence_as_permanent() {
    let p = Project::new();
    for (name, value) in [
        ("CI", "1"),
        ("ESFUMO_STATS", "0"),
        ("ESFUMO_FEEDBACK", "0"),
        ("ESFUMO_CLIENT", "local"),
    ] {
        assert!(
            success(p.cli().env(name, value).args(START).output().unwrap())["feedback"].is_null()
        );
    }
    assert!(p.run(&["context"])["feedback"].is_null());
    assert!(!p.home().exists());
    assert_eq!(p.run(START)["feedback"], "ask");
    assert_eq!(fs::read_dir(p.home()).unwrap().count(), 1);
    assert_eq!(fs::metadata(p.marker()).unwrap().len(), 0);
    age_marker(&p, 365);
    let next = success(
        p.cli()
            .env("ESFUMO_CLIENT", "claude")
            .current_dir(p.0.path())
            .args(START)
            .output()
            .unwrap(),
    );
    assert!(next["feedback"].is_null());
    p.run(&["prepare"]);
    let blocked = p.run(INVITE);
    assert_eq!(blocked["invite"], false);
    assert_eq!(blocked["suggest"], false);
    assert!(p.run(START)["feedback"].is_null());
}

fn age_marker(p: &Project, days: u64) {
    fs::File::options()
        .write(true)
        .open(p.marker())
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86400))
        .unwrap();
}

#[test]
fn participation_is_shared_revocable_and_limited_to_one_suggestion_per_month() {
    let p = Project::new();
    assert_eq!(p.run(START)["feedback"], "ask");
    assert!(
        !p.cli()
            .args(["feedback", "--join", "--leave"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(p.run(&["feedback", "--join"])["participating"], true);
    let stamp = fs::read_to_string(p.marker())
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let claude = |args: &[&str]| {
        success(
            p.cli()
                .env("ESFUMO_CLIENT", "claude")
                .args(args)
                .output()
                .unwrap(),
        )
    };
    fs::write(p.marker(), (stamp - 29 * 86400).to_string()).unwrap();
    assert!(claude(START)["feedback"].is_null());
    assert_eq!(claude(INVITE)["suggest"], false);
    fs::write(p.marker(), (stamp - 30 * 86400).to_string()).unwrap();
    assert_eq!(claude(START)["feedback"], "ready");
    assert_eq!(claude(INVITE)["suggest"], false);
    assert_eq!(p.run(START)["feedback"], "ready");
    claude(&["prepare"]);
    p.run(&["prepare"]);
    let jobs: Vec<_> = ["codex", "claude"]
        .iter()
        .map(|name| {
            p.cli()
                .env("ESFUMO_CLIENT", name)
                .args(INVITE)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let results: Vec<_> = jobs
        .into_iter()
        .map(|j| success(j.wait_with_output().unwrap()))
        .collect();
    assert_eq!(results.iter().filter(|v| v["suggest"] == true).count(), 1);
    assert!(results.iter().all(|v| v["invite"] == false
        && v["published"] == false
        && v["requires_approval"] == true));
    assert!(p.run(START)["feedback"].is_null());
    assert_eq!(p.run(&["feedback", "--leave"])["participating"], false);
    assert_eq!(fs::metadata(p.marker()).unwrap().len(), 0);
    age_marker(&p, 365);
    assert!(claude(START)["feedback"].is_null());
    assert_eq!(claude(INVITE)["suggest"], false);
}

#[test]
fn concurrent_context_calls_send_exactly_one_question() {
    let p = Project::new();
    let jobs: Vec<_> = ["codex", "claude"]
        .iter()
        .map(|name| {
            p.cli()
                .env("ESFUMO_CLIENT", name)
                .args(START)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let replies: Vec<_> = jobs
        .into_iter()
        .map(|j| success(j.wait_with_output().unwrap()))
        .collect();
    assert_eq!(replies.iter().filter(|r| r["feedback"] == "ask").count(), 1);
    for text in ["invalid", "-1", "0", "9999999999999999999"] {
        fs::write(p.marker(), text).unwrap();
        assert!(p.run(START)["feedback"].is_null());
    }
}
