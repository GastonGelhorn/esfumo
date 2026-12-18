//! Convert a bounded JUnit report to compact agent feedback. Keep only the
//! failed selectors between invocations, including after a transient run.
use crate::*;
use std::collections::BTreeSet;

#[derive(clap::Args)]
pub struct Request {
    /// Keep a nonzero PHPUnit exit even for an isolated coverage driver warning.
    #[arg(long)]
    pub strict_coverage: bool,
    #[arg(long,conflicts_with_all=["changed","paths"])]
    pub failed: bool,
    #[arg(long, conflicts_with = "paths")]
    pub changed: bool,
    #[arg(long, value_enum)]
    pub runner: Option<Runner>,
    #[arg(long,default_value_t=300,value_parser=clap::value_parser!(u64).range(1..=86400))]
    pub timeout: u64,
    #[command(flatten)]
    pub queue: admission::Options,
    /// Relative test files or directories.
    pub paths: Vec<PathBuf>,
}

#[derive(Clone, Copy, clap::ValueEnum, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Runner {
    Phpunit,
    Pest,
    Pytest,
    Vitest,
}

struct Plan {
    args: Vec<String>,
    report: tempfile::NamedTempFile,
    history: PathBuf,
    selection: &'static str,
    runner: Runner,
}

mod selection;

pub struct Suite(Vec<Plan>);

impl Suite {
    pub fn prepare(home: &Path, root: &Path, req: &Request) -> Result<Self> {
        selection::select(home, root, req)?
            .into_iter()
            .map(|s| Plan::prepare(home, root, s))
            .collect::<Result<Vec<_>>>()
            .map(Self)
    }

    pub fn command(&self) -> &str {
        &self.0[0].args[0]
    }

    pub fn include_runtimes(&self, root: &Path, spec: &mut Spec) -> Result<()> {
        if spec.backend == "native" && self.0.len() > 1 {
            for plan in &self.0 {
                let name = &plan.args[0];
                if !spec.runtime.contains_key(name) {
                    let add: Spec = serde_json::from_value(spec::detect(root, Some(name)))?;
                    for (tool, version) in add.runtime {
                        spec.runtime.entry(tool).or_insert(version);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn run(&self, store: &Store, session: &Session, req: &Request) -> Result<(Value, i32)> {
        let start = Instant::now();
        let mut results = Vec::new();
        let mut exit = 0;
        for plan in &self.0 {
            let remaining = req.timeout.saturating_sub(start.elapsed().as_secs());
            if remaining == 0 {
                exit = 124;
                break;
            }
            let (v, code) = task(store, session, &plan.args, true, remaining, 32768)?;
            let (mut value, code) = plan.finish(session, v, code, req.strict_coverage)?;
            value["runner"] = json!(plan.runner);
            if self.0.len() == 1 {
                return Ok((value, code));
            }
            results.push(value);
            if code != 0 {
                exit = code;
            }
            if matches!(code, 124 | 130) {
                break;
            }
        }
        let count = |k: &str| {
            results
                .iter()
                .map(|r| r[k].as_u64().unwrap_or_default())
                .sum::<u64>()
        };
        let warning = results
            .iter()
            .any(|r| r["status"] == "passed_with_warnings");
        Ok((
            json!({"selection":"mixed","passed":count("passed"),"failed":count("failed"),
            "status":status(exit,warning),
            "skipped":count("skipped"),"exit_code":exit,"duration_ms":start.elapsed().as_millis(),
            "remaining_runners":self.0.len() - results.len(),"runners":results}),
            exit,
        ))
    }
}

fn status(code: i32, warning: bool) -> &'static str {
    if code != 0 {
        "failed"
    } else if warning {
        "passed_with_warnings"
    } else {
        "passed"
    }
}

// Trust the actual runner's driver check. Require its exact sole warning and
// a matching, complete JUnit run before relaxing an exit. Never rerun tests.
fn coverage_only(task: &Value, passed: usize) -> bool {
    if passed == 0
        || task["truncated"] == true
        || !task["stderr"].as_str().unwrap_or("").trim().is_empty()
    {
        return false;
    }
    let mut lines = task["stdout"]
        .as_str()
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .rev()
        .filter(|l| !l.is_empty());
    let Some(summary) = lines.next() else {
        return false;
    };
    let Some(assertions) = summary
        .strip_prefix(&format!("Tests: {passed}, Assertions: "))
        .and_then(|s| s.strip_suffix(", PHPUnit Warnings: 1."))
    else {
        return false;
    };
    assertions.parse::<u64>().is_ok()
        && lines.next() == Some("OK, but there were issues!")
        && matches!(
            lines.next(),
            Some(
                "1) No code coverage driver available"
                    | "1) XDEBUG_MODE=coverage (environment variable) or xdebug.mode=coverage (PHP configuration setting) has to be set"
            )
        )
        && lines.next() == Some("There was 1 PHPUnit test runner warning:")
}

impl Plan {
    fn prepare(home: &Path, root: &Path, selected: selection::Selection) -> Result<Self> {
        let selection::Selection {
            runner,
            paths,
            mode: selection,
        } = selected;
        let report = tempfile::Builder::new()
            .prefix("junit-")
            .suffix(".xml")
            .tempfile_in(home.join("cache"))?;
        let log = strpath(report.path());
        let history = runner.history(home, root);
        let php = matches!(runner, Runner::Phpunit | Runner::Pest);
        let mut args: Vec<String> = match runner {
            Runner::Phpunit | Runner::Pest => vec![
                "php".into(),
                if matches!(runner, Runner::Phpunit) {
                    "vendor/bin/phpunit"
                } else {
                    "vendor/bin/pest"
                }
                .into(),
                "--colors=never".into(),
                "--log-junit".into(),
                log,
            ],
            Runner::Pytest => vec![
                "python".into(),
                "-m".into(),
                "pytest".into(),
                "-q".into(),
                format!("--junitxml={log}"),
            ],
            Runner::Vitest => vec![
                "node".into(),
                "node_modules/vitest/vitest.mjs".into(),
                "run".into(),
                "--reporter=junit".into(),
                format!("--outputFile={log}"),
            ],
        };
        if selection == "failed" {
            let failed: Vec<String> = read_json(&history).unwrap_or_default();
            ensure!(
                !failed.is_empty(),
                "NO_FAILED_TESTS: Run tests first or choose a test path"
            );
            if matches!(runner, Runner::Pytest) {
                let names: Vec<_> = failed
                    .iter()
                    .map(|n| n.split('[').next().unwrap_or(""))
                    .collect();
                ensure!(
                    names.iter().all(
                        |n| !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || c == '_')
                    ),
                    "UNSUPPORTED_SELECTOR: Select a file instead"
                );
                args.extend(["-k".into(), names.join(" or ")]);
            } else {
                let escaped = failed
                    .iter()
                    .map(|name| {
                        name.chars()
                            .map(|c| {
                                if r"\.^$|?*+()[]{}#".contains(c) {
                                    format!("\\{c}")
                                } else {
                                    c.to_string()
                                }
                            })
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("|");
                ensure!(
                    escaped.len() <= 65536,
                    "OUTPUT_LIMIT: Select a smaller test suite"
                );
                if php {
                    args.extend(["--filter".into(), format!("#(?:{escaped})$#")]);
                } else {
                    args.extend(["-t".into(), format!("(?:{escaped})$")]);
                }
            }
        }
        for path in paths {
            ensure!(
                path.is_relative()
                    && root
                        .join(&path)
                        .canonicalize()
                        .is_ok_and(|p| p.starts_with(root)),
                "INVALID_PATH: Select an existing test path inside this worktree"
            );
            args.push(format!("./{}", path.display()));
        }
        Ok(Self {
            args,
            report,
            history,
            selection,
            runner,
        })
    }

    fn finish(
        &self,
        s: &Session,
        mut task: Value,
        runner_exit: i32,
        strict: bool,
    ) -> Result<(Value, i32)> {
        let mut code = runner_exit;
        let path = self.report.path();
        ensure!(
            path.metadata()?.len() <= 16 * 1024 * 1024,
            "OUTPUT_LIMIT: JUnit report exceeds 16 MiB"
        );
        let text = fs::read_to_string(path)?;
        let Ok(doc) = roxmltree::Document::parse(&text) else {
            if code != 0 {
                return Ok((task, code));
            }
            bail!("INVALID_REPORT: Runner did not produce JUnit XML")
        };
        let mut passed = 0;
        let mut skipped = 0;
        let mut failed = Vec::new();
        let mut details: Vec<Value> = vec![];
        let mut search_failures = 0;
        for case in doc.descendants().filter(|n| n.has_tag_name("testcase")) {
            if case.children().any(|e| e.has_tag_name("skipped")) {
                skipped += 1;
                continue;
            }
            let Some(f) = case
                .children()
                .find(|e| e.has_tag_name("failure") || e.has_tag_name("error"))
            else {
                passed += 1;
                continue;
            };
            let name = case.attribute("name").unwrap_or("unknown");
            let class = case
                .attribute("class")
                .or_else(|| case.attribute("classname"))
                .unwrap_or("");
            let id = if matches!(self.runner, Runner::Phpunit | Runner::Pest) && !class.is_empty() {
                format!("{class}::{name}")
            } else {
                name.to_string()
            };
            failed.push(id.clone());
            if f.has_tag_name("error")
                && [f.attribute("type"), f.attribute("message"), f.text()]
                    .into_iter()
                    .flatten()
                    .any(|s| agent::search_unavailable(&s.to_ascii_lowercase()))
            {
                search_failures += 1;
            }
            if details.len() == 10 {
                continue;
            }
            let message = f
                .text()
                .or_else(|| f.attribute("message"))
                .unwrap_or("Test failed");
            let location = message.lines().rev().find_map(|line| {
                let mut line = line.trim();
                match self.runner {
                    Runner::Pytest => {
                        line = line.split_once(": ")?.0;
                    }
                    Runner::Vitest => {
                        line = line.strip_prefix("❯ ")?.rsplit_once(':')?.0;
                    }
                    _ => {}
                }
                let (name, n) = line.rsplit_once(':')?;
                let path = Path::new(name);
                let file = if matches!(self.runner, Runner::Pytest | Runner::Vitest)
                    && path.is_relative()
                {
                    if !path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                    {
                        return None;
                    }
                    path
                } else {
                    path.strip_prefix(&s.root).ok()?
                };
                (!file.starts_with("vendor") && !file.starts_with("node_modules"))
                    .then_some((strpath(file), n.parse::<u64>().ok()?))
            });
            let file = case
                .attribute("file")
                .map(Path::new)
                .map(|p| strpath(p.strip_prefix(&s.root).unwrap_or(p)));
            let line = case.attribute("line").and_then(|l| l.parse::<u64>().ok());
            let summary = if matches!(self.runner, Runner::Pytest) {
                f.attribute("message").unwrap_or(message)
            } else {
                message
            }
            .lines()
            .map(str::trim)
            .find(|line| {
                !line.is_empty()
                    && *line != id
                    && !line.starts_with('/')
                    && !line.starts_with("Stack trace")
            })
            .unwrap_or("Test failed");
            let mut item = json!({"name":agent::redact(&s.root,&s.env,name.to_owned()).chars().take(240).collect::<String>(),
                "file":location.as_ref().map(|l|l.0.clone()).or(file),"line":location.map(|l|l.1).or(line),
                "message":agent::redact(&s.root,&s.env,summary.to_owned()).chars().take(240).collect::<String>()});
            if let Some((expected, rest)) = message
                .split_once("Expected response status code [")
                .and_then(|(_, v)| v.split_once("] but received "))
            {
                let actual = rest
                    .trim_start_matches('[')
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap_or("");
                if let (Ok(a), Ok(b)) = (expected.parse::<u16>(), actual.parse::<u16>()) {
                    item["expected"] = json!(a);
                    item["actual"] = json!(b);
                }
            }
            // Group identical failures without losing the rerun selectors.
            if let Some(prev) = details.iter_mut().find(|prev| {
                prev["file"] == item["file"]
                    && prev["message"] == item["message"]
                    && prev["actual"] == item["actual"]
            }) {
                prev["occurrences"] = json!(prev["occurrences"].as_u64().unwrap_or(1) + 1);
            } else {
                details.push(item);
            }
        }
        if failed.is_empty() && passed == 0 && skipped == 0 {
            if code != 0 {
                return Ok((task, code));
            }
            bail!("NO_TESTS: Runner reported zero tests")
        }
        let warning = matches!(self.runner, Runner::Phpunit | Runner::Pest)
            && code == 1
            && failed.is_empty()
            && skipped == 0
            && coverage_only(&task, passed);
        if warning && !strict {
            code = 0;
        }
        if code == 0 && !failed.is_empty() {
            code = 1;
        }
        if !failed.is_empty() || code == 0 {
            if failed.is_empty() {
                let _ = fs::remove_file(&self.history);
            } else {
                atomic(&self.history, &failed)?;
            }
        }
        let mut result = json!({"selection":self.selection,"duration_ms":task["duration_ms"],
            "status":status(code,warning),"runner_exit_code":runner_exit,
            "passed":passed,"skipped":skipped,"failed":failed.len(),"failures":details,"exit_code":code});
        if warning {
            result["warnings"] = json!(["COVERAGE_DRIVER_UNAVAILABLE"]);
        }
        if search_failures > 0 {
            result["error"] = agent::search_diagnostic();
            result["search_failures"] = json!(search_failures);
        }
        if code != 0 && (failed.is_empty() || code == 124 || code == 130) {
            result["error"] = task["error"].take();
            result["stderr"] = task["stderr"].take();
            result["stdout"] = task["stdout"].take();
        }
        Ok((result, code))
    }
}
