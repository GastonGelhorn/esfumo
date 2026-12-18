//! Select local test runners by language. Fall back to the full relevant suites
//! whenever a deleted file, shared configuration or missing mapping adds doubt.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Php,
    Javascript,
    Python,
}

impl Runner {
    fn family(self) -> Family {
        match self {
            Self::Phpunit | Self::Pest => Family::Php,
            Self::Vitest => Family::Javascript,
            Self::Pytest => Family::Python,
        }
    }

    pub(super) fn history(self, home: &Path, root: &Path) -> PathBuf {
        home.join("cache")
            .join(format!("failed-{}-{self:?}.json", key(root)))
    }
}

fn family(path: &Path) -> Option<Family> {
    match path.extension()?.to_str()? {
        "php" => Some(Family::Php),
        "js" | "ts" | "mjs" | "cjs" | "tsx" | "jsx" | "mts" | "cts" | "vue" | "svelte" => {
            Some(Family::Javascript)
        }
        "py" => Some(Family::Python),
        _ => None,
    }
}

fn installed(root: &Path) -> Vec<Runner> {
    let has = |p: &str| root.join(p).is_file();
    let mut list = Vec::new();
    if has("vendor/bin/pest") {
        list.push(Runner::Pest);
    } else if has("vendor/bin/phpunit") {
        list.push(Runner::Phpunit);
    }
    if has("node_modules/vitest/vitest.mjs") {
        list.push(Runner::Vitest);
    }
    if has("pytest.ini") || has("pyproject.toml") || has("requirements.txt") {
        list.push(Runner::Pytest);
    }
    list
}

fn changes(root: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    // Disabling rename detection includes the deletion side of a move.
    for args in [
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            "HEAD",
            "--",
            ".",
        ][..],
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    ] {
        let r = Command::new("/usr/bin/git")
            .current_dir(root)
            .args(["-c", "diff.relative=true"])
            .args(args)
            .output()?;
        ensure!(
            r.status.success(),
            "GIT_REQUIRED: --changed requires a checkout with HEAD"
        );
        for name in std::str::from_utf8(&r.stdout)?
            .split('\0')
            .filter(|s| !s.is_empty())
        {
            paths.insert(PathBuf::from(name));
        }
    }
    ensure!(!paths.is_empty(), "NO_CHANGES: Nothing changed since HEAD");
    Ok(paths)
}

fn direct(path: &Path, kind: Family) -> bool {
    let leaf = path.file_name().unwrap_or_default().to_string_lossy();
    match kind {
        Family::Php => leaf.ends_with("Test.php"),
        Family::Python => leaf.starts_with("test_") || leaf.ends_with("_test.py"),
        Family::Javascript => leaf.contains(".test.") || leaf.contains(".spec."),
    }
}

fn nearby(root: &Path, path: &Path, kind: Family) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    match kind {
        Family::Php => {
            if let Ok(rel) = parent
                .strip_prefix("app")
                .or_else(|_| parent.strip_prefix("src"))
            {
                for base in ["tests", "tests/Unit", "tests/Feature"] {
                    candidates.push(Path::new(base).join(rel).join(format!("{stem}Test.php")));
                }
            }
        }
        Family::Javascript => {
            for suffix in ["test", "spec"] {
                for ext in ["js", "ts", "jsx", "tsx", "mjs", "cjs", "mts", "cts"] {
                    let file = format!("{stem}.{suffix}.{ext}");
                    candidates.push(parent.join(&file));
                    candidates.push(parent.join("__tests__").join(&file));
                }
            }
        }
        Family::Python => {
            for base in [
                parent.to_path_buf(),
                Path::new("tests").join(parent.strip_prefix("src").unwrap_or(parent)),
            ] {
                candidates.push(base.join(format!("test_{stem}.py")));
                candidates.push(base.join(format!("{stem}_test.py")));
            }
        }
    }
    candidates.retain(|p| root.join(p).is_file());
    candidates
}

pub(super) struct Selection {
    pub runner: Runner,
    pub paths: Vec<PathBuf>,
    pub mode: &'static str,
}

pub(super) fn select(home: &Path, root: &Path, req: &Request) -> Result<Vec<Selection>> {
    let mut runners = req
        .runner
        .map(|r| vec![r])
        .unwrap_or_else(|| installed(root));
    ensure!(
        !runners.is_empty(),
        "DEPENDENCY_MISS: No installed PHP or Vitest runner or Python project"
    );
    if req.failed {
        if req.runner.is_none()
            && root.join("vendor/bin/phpunit").is_file()
            && runners.iter().any(|r| matches!(r, Runner::Pest))
        {
            runners.push(Runner::Phpunit);
        }
        runners.retain(|r| r.history(home, root).is_file());
        ensure!(
            !runners.is_empty(),
            "NO_FAILED_TESTS: Run tests first or choose a test path"
        );
    } else if !req.changed && req.paths.is_empty() {
        // Keep the original default when no selection was requested.
        runners.truncate(1);
    }
    let inputs = if req.changed {
        changes(root)?
    } else {
        req.paths.iter().cloned().collect()
    };
    let mut suites = Vec::new();
    let shared = inputs.iter().any(|path| family(path).is_none());
    if req.runner.is_none() {
        for kind in inputs.iter().filter_map(|path| family(path)) {
            ensure!(
                runners.iter().any(|r| r.family() == kind),
                "DEPENDENCY_MISS: Missing test runner for a selected language. Run esfumo prepare or specify --runner"
            );
        }
    }
    for runner in runners {
        let kind = runner.family();
        let mut paths = BTreeSet::new();
        let mut fallback = req.changed && shared;
        let mut mapped = false;
        for path in &inputs {
            if family(path).is_some_and(|k| k != kind) {
                continue;
            }
            if !req.changed {
                paths.insert(path.clone());
            } else if !root.join(path).is_file() {
                fallback = true;
            } else if direct(path, kind) {
                paths.insert(path.clone());
            } else {
                let related = nearby(root, path, kind);
                fallback |= related.is_empty();
                mapped = true;
                paths.extend(related);
            }
        }
        if !inputs.is_empty() && paths.is_empty() && !fallback {
            continue;
        }
        let mode = if req.failed {
            "failed"
        } else if fallback {
            paths.clear();
            "full_fallback"
        } else if mapped {
            "related"
        } else if req.changed {
            "changed"
        } else if paths.is_empty() {
            "all"
        } else {
            "paths"
        };
        suites.push(Selection {
            runner,
            paths: paths.into_iter().collect(),
            mode,
        });
    }
    ensure!(
        !suites.is_empty(),
        "NO_MATCHING_TESTS: No paths for the selected runner"
    );
    Ok(suites)
}
