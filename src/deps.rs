//! Use a trusted checkout as the dependency cache. APFS shares file blocks
//! until a worktree writes to them. Never publish a partial directory.
use crate::*;
use std::ffi::CString;

#[derive(Clone, Copy, clap::ValueEnum, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Manager {
    Composer,
    Npm,
    Pnpm,
}

fn validate_links(dir: &Path) -> Result<()> {
    let mut pending = vec![dir.to_owned()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if ty.is_dir() {
                pending.push(entry.path());
            } else if ty.is_symlink() {
                let p = entry.path();
                ensure!(
                    fs::read_link(&p)?.is_relative()
                        && p.canonicalize().is_ok_and(|p| p.starts_with(dir)),
                    "UNSAFE_DEPENDENCIES: External or broken symlink in dependency tree"
                );
            } else {
                ensure!(
                    ty.is_file(),
                    "UNSAFE_DEPENDENCIES: Special file in dependency tree"
                );
            }
        }
    }
    Ok(())
}

fn main_worktree(root: &Path) -> Result<PathBuf> {
    let git = Command::new("/usr/bin/git")
        .current_dir(root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()?;
    let dir = PathBuf::from(String::from_utf8(git.stdout)?.trim());
    ensure!(
        git.status.success() && dir.ends_with(".git") && dir.is_absolute(),
        "DEPENDENCY_MISS: Provide a trusted source with --from"
    );
    Ok(dir.parent().unwrap().canonicalize()?)
}

fn path(p: &Path) -> Result<CString> {
    Ok(CString::new(p.as_os_str().as_encoded_bytes())?)
}

pub fn reuse(
    home: &Path,
    root: &Path,
    from: Option<PathBuf>,
    manager: Option<Manager>,
) -> Result<Value> {
    clone_dependencies(home, root, from, manager, false)
}

pub fn restore(home: &Path, root: &Path, from: Option<PathBuf>, manager: Manager) -> Result<()> {
    clone_dependencies(home, root, from, Some(manager), true).map(|_| ())
}

fn clone_dependencies(
    home: &Path,
    root: &Path,
    from: Option<PathBuf>,
    manager: Option<Manager>,
    require_autoload: bool,
) -> Result<Value> {
    let src = match from {
        Some(dir) => dir.canonicalize()?,
        None => main_worktree(root)?,
    };
    ensure!(
        src != root,
        "DEPENDENCY_MISS: Choose a different checkout with --from"
    );
    let _source_guard = try_lock(home, &key(&src))?;
    let manager = manager.unwrap_or_else(|| {
        if root.join("composer.lock").is_file() {
            Manager::Composer
        } else if root.join("pnpm-lock.yaml").is_file() {
            Manager::Pnpm
        } else {
            Manager::Npm
        }
    });
    let (folder, manifest, lock, versions) = manager.inputs();
    let target = root.join(folder);
    ensure!(
        target
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "DEPENDENCIES_EXIST: Refusing to replace {folder}"
    );
    let original = src.join(folder);
    ensure!(
        original.is_dir() && !original.is_symlink(),
        "DEPENDENCY_MISS: Missing local {folder}"
    );
    let matches = || -> Result<()> {
        for file in [manifest, lock].into_iter().chain(versions.iter().copied()) {
            let (a, b) = (src.join(file), root.join(file));
            if versions.contains(&file) && !a.try_exists()? && !b.try_exists()? {
                continue;
            }
            ensure!(
                a.is_file()
                    && b.is_file()
                    && !a.is_symlink()
                    && !b.is_symlink()
                    && fs::read(a)? == fs::read(b)?,
                "DEPENDENCY_MISS: Missing or different {file}"
            );
        }
        Ok(())
    };
    matches()?;
    let temp = tempfile::Builder::new()
        .prefix(".esfumo-")
        .tempdir_in(root)?;
    let copy = temp.path().join(folder);
    let (source, staged, dest) = (path(&original)?, path(&copy)?, path(&target)?);
    if unsafe { libc::clonefile(source.as_ptr(), staged.as_ptr(), 0) } != 0 {
        bail!(
            "DEPENDENCY_MISS: APFS clone failed: {}",
            std::io::Error::last_os_error()
        );
    }
    validate_links(&copy)?;
    if require_autoload && manager == Manager::Composer {
        ensure!(
            copy.join("autoload.php").is_file(),
            "DEPENDENCY_MISS: Source lacks vendor/autoload.php"
        );
    }
    matches()?;
    if unsafe { libc::renamex_np(staged.as_ptr(), dest.as_ptr(), libc::RENAME_EXCL) } != 0 {
        bail!(
            "DEPENDENCY_MISS: Cannot publish {folder}: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(json!({"directory":target,"from":src,"method":"apfs"}))
}

impl Manager {
    pub fn inputs(
        self,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        &'static [&'static str],
    ) {
        match self {
            Manager::Composer => (
                "vendor",
                "composer.json",
                "composer.lock",
                &[".php-version"][..],
            ),
            Manager::Npm => (
                "node_modules",
                "package.json",
                "package-lock.json",
                &[".nvmrc", ".node-version", ".npmrc"][..],
            ),
            Manager::Pnpm => (
                "node_modules",
                "package.json",
                "pnpm-lock.yaml",
                &[".nvmrc", ".node-version", ".npmrc", "pnpm-workspace.yaml"][..],
            ),
        }
    }
}
