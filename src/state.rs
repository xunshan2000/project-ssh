use crate::config::{Project, Stamp, link_like, metadata};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    fs::{self, File},
    path::Path,
    time::Duration,
};

pub struct State {
    db: Connection,
    _lock: File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Upload,
    Delete,
}

impl State {
    pub fn open(dir: &Path, project: &Project) -> Result<Self> {
        fs::create_dir_all(dir)?;
        ensure!(
            metadata(dir)?.is_some_and(|meta| meta.is_dir() && !link_like(&meta)),
            "state directory must not be a link: {}",
            dir.display()
        );
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("project-{}.lock", project.name)))?;
        lock.try_lock()
            .with_context(|| format!("{} is already being watched or uploaded", project.name))?;
        let db = Connection::open(db_path(dir, project))?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA cache_size = -1024;
             CREATE TABLE IF NOT EXISTS binding (
                 id INTEGER PRIMARY KEY CHECK (id = 1), destination TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS files (
                 path TEXT PRIMARY KEY, size INTEGER NOT NULL, modified TEXT NOT NULL,
                 pending INTEGER NOT NULL, seen INTEGER NOT NULL DEFAULT 1
             );
             DROP INDEX IF EXISTS pending_paths;
             CREATE INDEX IF NOT EXISTS pending_operations ON files(path) WHERE pending > 0;",
        )?;
        check_binding(&db, project)?;
        Ok(Self { db, _lock: lock })
    }

    pub fn reconcile(&mut self, project: &Project) -> Result<bool> {
        let transaction = self.db.transaction()?;
        let initialized = binding(&transaction)?.is_some();
        transaction.execute("UPDATE files SET seen = 0", [])?;
        {
            let mut upsert = transaction.prepare(
                "INSERT INTO files(path, size, modified, pending) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(path) DO UPDATE SET
                   pending = files.pending OR files.size != excluded.size OR files.modified != excluded.modified,
                   size = excluded.size, modified = excluded.modified, seen = 1",
            )?;
            for entry in project.files() {
                let (path, stamp) = entry?;
                upsert.execute(params![path, stamp.size, stamp.modified, initialized])?;
            }
        }
        transaction.execute(
            "DELETE FROM files WHERE seen = 0 AND (pending != 2 OR NOT ?1)",
            [project.sync_deletes],
        )?;
        transaction.execute(
            "INSERT OR IGNORE INTO binding VALUES (1, ?1)",
            [destination(project)?],
        )?;
        transaction.commit()?;
        Ok(initialized)
    }

    pub fn observe(
        &mut self,
        project: &Project,
        paths: impl IntoIterator<Item = String>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        for path in paths {
            match project.stamp(&path)? {
                Some(stamp) if project.excluded(&path, false).is_none() => {
                    save(&tx, &path, &stamp, true)?
                }
                _ => {
                    tx.execute(
                        "DELETE FROM files WHERE path = ?1 AND pending != 2",
                        [&path],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn observe_removals(
        &mut self,
        project: &Project,
        paths: impl IntoIterator<Item = String>,
    ) -> Result<()> {
        if !project.sync_deletes {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        for path in paths {
            if project.excluded(&path, false).is_none() && project.missing(&path)? {
                // Only queue files already in the local baseline; never enumerate the remote tree.
                tx.execute(
                    "UPDATE files SET pending = 2
                     WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
                    [&path],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_uploaded(&self, path: &str, stamp: &Stamp) -> Result<()> {
        save(&self.db, path, stamp, false)
    }

    pub fn forget(&self, path: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM files WHERE path = ?1", [path])?;
        Ok(())
    }

    pub fn clear_pending(&self, path: &str) -> Result<()> {
        self.db
            .execute("UPDATE files SET pending = 0 WHERE path = ?1", [path])?;
        Ok(())
    }

    pub fn next(&self) -> Result<Option<(String, Operation)>> {
        self.db
            .query_row(
                "SELECT path, pending FROM files WHERE pending > 0 ORDER BY path LIMIT 1",
                [],
                pending_operation,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn has_children(&self, path: &str) -> Result<bool> {
        // '/' and '0' are adjacent under SQLite's default binary collation.
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE path >= ?1 || '/' AND path < ?1 || '0')",
                [path],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn exceeds(&self, limit: usize) -> Result<bool> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE pending > 0 LIMIT 1 OFFSET ?1)",
                [i64::try_from(limit).unwrap_or(i64::MAX)],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn count(&self) -> Result<usize> {
        Ok(self
            .db
            .query_row("SELECT COUNT(*) FROM files WHERE pending > 0", [], |row| {
                row.get(0)
            })?)
    }
}

pub fn pending_paths(
    dir: &Path,
    project: &Project,
    limit: u32,
) -> Result<Vec<(String, Operation)>> {
    let path = db_path(dir, project);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(2))?;
    check_binding(&db, project)?;
    let mut query =
        db.prepare("SELECT path, pending FROM files WHERE pending > 0 ORDER BY path LIMIT ?1")?;
    Ok(query
        .query_map([limit], pending_operation)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn print_pending(dir: &Path, project: &Project) -> Result<()> {
    let path = db_path(dir, project);
    if !path.exists() {
        println!("[{}] no recorded pending uploads", project.name);
        return Ok(());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(2))?;
    check_binding(&db, project)?;
    let mut query =
        db.prepare("SELECT path, pending FROM files WHERE pending > 0 ORDER BY path")?;
    let mut rows = query.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let (path, operation) = pending_operation(row)?;
        println!("{operation:?}: {} -> {}", path, project.remote(&path));
        count += 1;
    }
    println!("[{}] {count} recorded pending operation(s)", project.name);
    Ok(())
}

fn db_path(dir: &Path, project: &Project) -> std::path::PathBuf {
    dir.join(format!("project-{}.sqlite3", project.name))
}

fn pending_operation(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Operation)> {
    let operation = if row.get::<_, i64>(1)? == 2 {
        Operation::Delete
    } else {
        Operation::Upload
    };
    Ok((row.get(0)?, operation))
}

fn destination(project: &Project) -> Result<String> {
    Ok(format!(
        "{:?}",
        (
            &project.local_root,
            project.connection()?,
            &project.remote_root
        )
    ))
}

fn binding(db: &Connection) -> Result<Option<String>> {
    db.query_row("SELECT destination FROM binding WHERE id = 1", [], |row| {
        row.get(0)
    })
    .optional()
    .map_err(Into::into)
}

fn check_binding(db: &Connection, project: &Project) -> Result<()> {
    let target = destination(project)?;
    if let Some(previous) = binding(db)? {
        ensure!(
            previous == target,
            "{} has a different saved mapping; use a new project name or move its old state out of the state directory while stopped",
            project.name
        );
    }
    Ok(())
}

fn save(db: &Connection, path: &str, stamp: &Stamp, pending: bool) -> Result<()> {
    db.execute("INSERT INTO files(path, size, modified, pending) VALUES (?1, ?2, ?3, ?4)
                ON CONFLICT(path) DO UPDATE SET size = excluded.size, modified = excluded.modified, pending = excluded.pending",
        params![path, stamp.size, stamp.modified, pending])?;
    Ok(())
}
