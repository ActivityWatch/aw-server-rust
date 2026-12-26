//! Rebuild damaged indexes from their tables.
//!
//! A forced power-off mostly damages the pages written last, and most of those
//! belong to the indexes on `events` (ActivityWatch/activitywatch#1412). An
//! index holds nothing that is not in its table, so this loses no data. It is
//! not a salvage of damaged tables: if anything but an index is damaged, the
//! file is left exactly as it was.
use std::path::{Path, PathBuf};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

/// Indexes made by `CREATE INDEX`. Those behind UNIQUE and PRIMARY KEY have no
/// SQL of their own and cannot be recreated apart from their table.
const OWN_INDEXES: &str = "type = 'index' AND sql IS NOT NULL";

/// Replace every index of the database at `path`, open for writing as `conn`.
///
/// All or nothing: the new indexes are committed only if the rest of the file
/// is sound, and only after the damaged file was copied. Returns the path of
/// that copy, or `None` if there was nothing to keep: when the last repair
/// could not free the old pages, say on a full disk, they are all the check
/// finds, and another copy on every start would only fill the disk further.
pub(crate) fn rebuild_indexes(
    conn: &mut Connection,
    path: &str,
) -> Result<Option<PathBuf>, String> {
    let copy = replace_indexes(conn, path);
    // Off again on every way out; the connection goes on serving requests.
    if let Err(e) = conn.pragma_update(None, "writable_schema", false) {
        warn!("Failed to reset writable_schema: {e}");
    }
    let copy = copy?;
    // The pages of the old indexes now belong to nothing. That is harmless,
    // but the next integrity check would report them.
    if let Err(e) = conn.execute_batch("VACUUM") {
        warn!("Rebuilt the indexes, but could not free the damaged pages: {e}");
    }
    Ok(copy)
}

pub(crate) fn replace_indexes(
    conn: &mut Connection,
    path: &str,
) -> Result<Option<PathBuf>, String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    // An error means that the check itself ran into the damage.
    let only_unused_pages = problems_besides_unused_pages(&tx).is_ok_and(|p| p.is_empty());
    drop_and_create(&tx).map_err(|e| e.to_string())?;
    let problems = problems_besides_unused_pages(&tx).map_err(|e| e.to_string())?;
    if !problems.is_empty() {
        return Err(format!("not only indexes: {}", problems.join("; ")));
    }
    if only_unused_pages {
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(None);
    }
    // Before the commit, so that a second connection still sees the damaged
    // state, and after the check, so that a file we cannot repair does not
    // leave another copy behind on every start.
    let copy = PathBuf::from(format!(
        "{path}.corrupt-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ")
    ));
    let committed =
        copy_database(path, &copy).and_then(|()| tx.commit().map_err(|e| e.to_string()));
    if let Err(e) = committed {
        let _ = std::fs::remove_file(&copy);
        return Err(e);
    }
    Ok(Some(copy))
}

/// `DROP INDEX` and `REINDEX` walk the old index to free its pages, and fail
/// on the damaged one. Removing the schema entry does not touch them.
fn drop_and_create(conn: &Connection) -> rusqlite::Result<()> {
    let indexes = conn
        .prepare(&format!(
            "SELECT sql FROM sqlite_master WHERE {OWN_INDEXES}"
        ))?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    conn.execute_batch(&format!(
        "PRAGMA writable_schema = ON;
         DELETE FROM sqlite_master WHERE {OWN_INDEXES};
         PRAGMA writable_schema = RESET;"
    ))?;
    indexes.iter().try_for_each(|sql| conn.execute_batch(sql))
}

fn problems_besides_unused_pages(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    // The limit counts unused pages too, and must not cut off what follows.
    let rows = conn
        .prepare("PRAGMA quick_check(1000000000)")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .iter()
        .flat_map(|row| row.lines())
        .filter(|line| is_other_problem(line))
        .take(20)
        .map(str::to_string)
        .collect())
}

/// SQLite before 3.42, which a build without `bundled` may use, writes
/// "Page 5 is never used"; later versions write "Page 5: never used".
fn is_other_problem(line: &str) -> bool {
    line != "ok" && !line.starts_with("*** in database") && !line.ends_with(" never used")
}

/// Page by page, damage included. Reads through SQLite, because committed
/// events may still be in the WAL.
fn copy_database(from: &str, to: &Path) -> Result<(), String> {
    let copy = || -> rusqlite::Result<StepResult> {
        let source = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut target = Connection::open(to)?;
        let backup = Backup::new(&source, &mut target)?;
        backup.step(-1)
    };
    match copy() {
        Ok(StepResult::Done) => Ok(()),
        Ok(other) => Err(format!("could not copy the damaged file: {other:?}")),
        Err(e) => Err(format!("could not copy the damaged file: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::is_other_problem;

    #[test]
    fn unused_pages_are_no_problem_in_any_sqlite_version() {
        assert!(!is_other_problem("ok"));
        assert!(!is_other_problem("*** in database main ***"));
        assert!(!is_other_problem("Page 5: never used"));
        assert!(!is_other_problem("Page 5 is never used"));
        assert!(is_other_problem(
            "Tree 4 page 4: btreeInitPage() returns error code 11"
        ));
    }
}
