//! SQLite's backup API includes committed WAL pages and updates a live
//! destination transactionally. Never replace the database inode under PHP.
use crate::*;
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use std::os::unix::fs::MetadataExt;

fn managed(dir: &Path, s: &Session) -> Result<PathBuf> {
    let file = match s.spec.services.get("db") {
        Some(db) if db.kind == "sqlite" => "db.sqlite",
        None if s.versions.contains_key("php") => "testing.sqlite",
        _ => bail!("UNMANAGED_DATABASE: A session-owned SQLite database is required"),
    };
    let p = dir.join(file);
    ensure!(
        s.spec.backend == "native"
            && s.env.get("DB_CONNECTION").is_some_and(|x| x == "sqlite")
            && s.env.get("DB_DATABASE") == Some(&strpath(&p))
            && ["DB_URL", "DATABASE_URL"]
                .iter()
                .all(|k| s.env.get(*k).is_none_or(String::is_empty))
            && !dir.is_symlink()
            && p.symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.nlink() == 1),
        "UNMANAGED_DATABASE: Refusing an external or linked database"
    );
    for suffix in ["-wal", "-shm", "-journal"] {
        let side = dir.join(format!("{file}{suffix}"));
        ensure!(
            !side.is_symlink() && (!side.exists() || side.metadata()?.nlink() == 1),
            "UNMANAGED_DATABASE: Unsafe SQLite sidecar"
        );
    }
    Ok(p)
}

fn copy(src: &Connection, dst: &mut Connection) -> Result<()> {
    let check: String = src.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(
        check == "ok",
        "INVALID_SNAPSHOT: SQLite consistency check failed"
    );
    let backup = Backup::new(src, dst)?;
    ensure!(
        backup.step(-1)? == StepResult::Done,
        "DATABASE_BUSY: Retry after active writers finish"
    );
    Ok(())
}

pub fn execute(dir: &Path, s: &Session, action: &Action) -> Result<Value> {
    ensure!(
        dir.file_name().is_some_and(|v| v == s.id.as_str()) && !dir.is_symlink(),
        "UNMANAGED_DATABASE: Invalid session directory"
    );
    if s.spec
        .services
        .get("db")
        .is_some_and(|db| matches!(db.kind.as_str(), "mysql" | "mariadb" | "postgresql"))
    {
        return db::checkpoint(dir, s, action);
    }
    ensure!(
        !matches!(action, Action::Restore { rollback: true }),
        "INVALID_ARGUMENT: SQLite uses transactional restore"
    );
    let file = managed(dir, s)?;
    // /tmp on macOS is itself a symlink. Resolve only the trusted parent.
    let dir = dir.canonicalize()?;
    let p = dir.join(file.file_name().unwrap());
    let mut db = Connection::open_with_flags(
        &p,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    let snapshot = dir.join("snapshot.sqlite");
    let op = match action {
        Action::Snapshot => {
            let tmp = tempfile::NamedTempFile::new_in(&dir)?;
            {
                let mut dst = Connection::open(tmp.path())?;
                copy(&db, &mut dst)?;
                dst.execute_batch("PRAGMA journal_mode=DELETE;")?;
            }
            tmp.persist(&snapshot)?;
            "snapshot"
        }
        Action::Restore { .. } | Action::Reset => {
            let restoring = matches!(action, Action::Restore { .. });
            let source = if restoring {
                Some(snapshot)
            } else if dir.join("initial.sqlite").exists() {
                Some(dir.join("initial.sqlite"))
            } else {
                None
            };
            let src = if let Some(source) = source {
                ensure!(
                    source
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() >= 512),
                    "MISSING_SNAPSHOT: No valid snapshot in this session"
                );
                Connection::open_with_flags(
                    source,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )?
            } else {
                ensure!(
                    s.spec
                        .services
                        .get("db")
                        .is_none_or(|db| db.template.is_none()),
                    "MISSING_SNAPSHOT: No initial copy for this session"
                );
                let empty = Connection::open_in_memory()?;
                empty.execute_batch("PRAGMA user_version=0;")?;
                empty
            };
            copy(&src, &mut db)?;
            if restoring { "restore" } else { "reset" }
        }
        _ => unreachable!(),
    };
    Ok(json!({"id":s.id,"operation":op,"database":"sqlite"}))
}
