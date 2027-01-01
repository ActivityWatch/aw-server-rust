//! Save what can be read of a database that is too damaged to start with.
//!
//! A forced power-off can cut off the end of the file. SQLite then refuses to
//! read any of it, so the server could not start although nearly all events are
//! still there (ActivityWatch/activitywatch#1412). Damaged indexes are repaired
//! without loss by [`crate::index_repair`]; this is for when that is not enough.
//!
//! Buckets and settings must be complete: events without their bucket can't be
//! shown, and without its settings the server would record what the privacy
//! filters are there to keep out. If they are not, the file stays as it was.
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use rusqlite::config::DbConfig;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension, Row};

use crate::datastore::{
    _infer_db_version, DatastoreInstance, MIN_READ_COMPAT_DB_VERSION, NEWEST_DB_VERSION,
};
use crate::privacy_filter::PrivacyFilterEngine;
use crate::worker::PRIVACY_FILTERS_KEY;

/// Keeps the start from taking minutes. About 80 fail for each damaged page.
const MAX_FAILED_READS: usize = 1_000_000;

pub(crate) struct Salvaged {
    /// Where the damaged file was kept.
    pub copy: PathBuf,
    pub events: usize,
    /// Events that could not be read, if an index still knows how many there were.
    pub lost: Option<usize>,
}

/// Whether SQLite calls the file at `path` damaged before it reads any table.
pub(crate) fn is_unreadable(path: &str) -> bool {
    let read = || -> rusqlite::Result<i64> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
    };
    read().is_err_and(|e| e.sqlite_error_code() == Some(ErrorCode::DatabaseCorrupt))
}

/// The file a link points to, which is to be replaced and not the link.
fn target(path: &str) -> Result<String, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(fs::canonicalize(path)
            .map_err(|e| format!("could not follow the link: {e}"))?
            .to_str()
            .ok_or("the path is not valid UTF-8")?
            .to_string()),
        _ => Ok(path.to_string()),
    }
}

/// Two servers started at once would replace each other's files, so wait for the
/// other one. The empty lock file stays: if it were removed, a third could lock a
/// new one at the same time.
pub(crate) fn lock(path: &str) -> Result<fs::File, String> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(format!("{}.salvage-lock", target(path)?))
        .map_err(|e| format!("could not create a lock: {e}"))?;
    if let Err(e) = lock.lock() {
        // Not every file system has locks.
        warn!("Could not lock {path}: {e}");
    }
    Ok(lock)
}

/// Holds SQLite's exclusive lock on the database being replaced so no other
/// SQLite connection can begin writing between the final check and `replace`.
struct Exclusion(#[allow(dead_code)] Option<Connection>);

/// An error if another connection has the database at `path` open, such as a
/// server that keeps running with damaged events. It would go on writing to the
/// file that was replaced, and all of that would be lost.
fn check_not_in_use(path: &str) -> Result<Exclusion, String> {
    let check = || -> rusqlite::Result<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // Leave the WAL as it is. If there is none, closing removes the empty new one.
        let has_wal = fs::metadata(wal(path)).is_ok_and(|meta| meta.len() > 0);
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, has_wal)?;
        // Takes the lock on the file itself, before any page is read. Every
        // connection holds a part of that for as long as it uses a WAL.
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        conn.execute_batch("BEGIN EXCLUSIVE; ROLLBACK")?;
        Ok(conn)
    };
    match check() {
        Ok(conn) => Ok(Exclusion(Some(conn))),
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ) =>
        {
            Err("another program is using it. Stop that program and start ActivityWatch again before you try anything else".to_string())
        }
        // Other errors are from the damage. They stop any other connection from
        // writing too, so there is nothing to exclude.
        Err(_) => Ok(Exclusion(None)),
    }
}

/// Replace the database at `path` with a new one that has everything readable.
///
/// Take the [`lock`] first. No connection to the database may be open. The damaged file is kept beside it.
pub(crate) fn salvage(path: &str) -> Result<Salvaged, String> {
    let target = target(path)?;
    let path = target.as_str();
    let now = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let copy = format!("{path}.corrupt-{now}");
    let new = format!("{path}.salvaging");
    let done = format!("{path}.salvaged");
    // Under a name of its own until it is complete, so that a start that is
    // interrupted again and again does not fill the disk with copies.
    let partial = format!("{path}.salvaging-copy");
    let mut initial_exclusion = check_not_in_use(path)?;
    if let Some(source) = unfinished_replacement(path, &done) {
        if let Some(events) = events_if_undamaged(&done) {
            #[cfg(windows)]
            drop(initial_exclusion);
            replace(path, &done, &source.copy)?;
            #[cfg(not(windows))]
            drop(initial_exclusion);
            return Ok(Salvaged {
                copy: PathBuf::from(source.copy),
                events,
                lost: None,
            });
        }
        warn!("The new file {done} is damaged too. Reading the database again.");
        // Our own connection would remove the WAL when it is closed.
        drop(initial_exclusion);
        put_wal_back(path, &partial, &source)?;
        initial_exclusion = check_not_in_use(path)?;
    }
    let initial_digest =
        source_digest(path).map_err(|e| format!("could not read the salvage source: {e}"))?;
    if Path::new(&done).exists() {
        // Keep the old candidate for manual recovery, without blocking recovery
        // of a restored database that subsequently suffers its own damage.
        let stale = format!("{path}.salvaged-stale-{now}");
        if Path::new(&stale).exists() {
            return Err("the stale salvage archive already exists".into());
        }
        fs::rename(&done, &stale)
            .map_err(|e| format!("could not preserve the stale salvage: {e}"))?;
        let receipt = format!("{path}.salvaged-source");
        if Path::new(&receipt).exists() {
            fs::rename(&receipt, format!("{stale}.source")).map_err(|e| e.to_string())?;
        }
        sync_folder(path).map_err(|e| e.to_string())?;
    }
    drop(initial_exclusion);
    let read = remove(&new)
        .and_then(|()| remove(&done))
        .and_then(|()| remove(&wal(&partial)))
        .and_then(|()| copy_file(path, &partial))
        .and_then(|()| match Path::new(&wal(path)).exists() {
            true => copy_file(&wal(path), &wal(&partial)),
            false => Ok(()),
        })
        .and_then(|()| pad(&partial))
        .and_then(|()| read_into(&partial, &new))
        .and_then(|counts| {
            // The history is private; keep it as private as it was.
            fs::metadata(path)
                .and_then(|meta| fs::set_permissions(&new, meta.permissions()))
                .map_err(|e| format!("could not set the permissions: {e}"))?;
            Ok(counts)
        });
    let _ = remove(&format!("{partial}-shm"));
    // Opening the copy makes an empty one if there was none.
    if fs::metadata(wal(&partial)).is_ok_and(|meta| meta.len() == 0) {
        let _ = remove(&wal(&partial));
    }
    let ready = read.and_then(|counts| {
        // Reading can take a while. Hold the exclusive lock across replacement
        // on Unix so no other SQLite connection can start writing to the old
        // inode between the check and `replace`. On Windows, open handles block
        // rename/unlink directly, so drop our own handle before replacing.
        let exclusion = check_not_in_use(path)?;
        if source_digest(path).map_err(|e| e.to_string())? != initial_digest {
            return Err("the database changed while it was being salvaged".into());
        }
        record_source(path, &copy)?;
        name_finished(&partial, &copy, &new, &done)?;
        Ok((counts, exclusion))
    });
    match ready.and_then(|(counts, exclusion)| {
        #[cfg(windows)]
        drop(exclusion);
        let replaced = replace(path, &done, &copy);
        #[cfg(not(windows))]
        drop(exclusion);
        replaced.map(|()| counts)
    }) {
        Ok((events, lost)) => Ok(Salvaged {
            copy: PathBuf::from(copy),
            events,
            lost,
        }),
        Err(e) => {
            clean_up(path, &copy);
            Err(e)
        }
    }
}

/// Give the copy and the new file the names they have when they are complete. The
/// new file is last: the next start puts a file at `done` in the place of the
/// database, and then the copy has the only bytes of the damaged one.
pub(crate) fn name_finished(
    partial: &str,
    copy: &str,
    new: &str,
    done: &str,
) -> Result<(), String> {
    if Path::new(&wal(partial)).exists() {
        fs::rename(wal(partial), wal(copy))
            .map_err(|e| format!("could not rename the copy: {e}"))?;
    }
    fs::rename(partial, copy).map_err(|e| format!("could not rename the copy: {e}"))?;
    fs::rename(new, done)
        .and_then(|()| sync_folder(done))
        .map_err(|e| format!("could not rename the new file: {e}"))
}

/// The database at `path` is as it was, so don't leave another copy on every start.
pub(crate) fn clean_up(path: &str, copy: &str) {
    let new = format!("{path}.salvaging");
    let _ = remove(&new);
    let _ = remove(&format!("{new}-journal"));
    let partial = format!("{path}.salvaging-copy");
    let _ = remove(&wal(&partial));
    let _ = remove(&partial);
    if Path::new(&wal(copy)).exists() && !Path::new(&wal(path)).exists() {
        // The WAL could not be put back, so these are the only files with its
        // events. The next start tries the replacement again.
        return;
    }
    for file in [
        &format!("{path}.salvaged"),
        &format!("{path}.salvaged-source"),
        copy,
        &wal(copy),
    ] {
        let _ = remove(file);
    }
}

/// Whether a completed `.salvaged` replacement is waiting to take the place
/// of `path` after an interrupted replacement.
pub(crate) fn has_unfinished_replacement(path: &str) -> bool {
    let Ok(target) = target(path) else {
        return false;
    };
    let done = format!("{target}.salvaged");
    unfinished_replacement(&target, &done).is_some()
}

/// The server has opened the database at `path` and will write to it, so a new
/// file from an earlier salvage can't take its place any more. Without this,
/// every start would read the whole database to find that out again.
pub(crate) fn forget_source(path: &str) {
    if let Err(e) = target(path).and_then(|path| remove(&format!("{path}.salvaged-source"))) {
        warn!("Could not remove the salvage source receipt: {e}");
    }
}

/// What the new file at `done` was read from, if the computer stopped before
/// `done` took the place of the database at `path`. The WAL may be removed
/// already; just opening the database would then miss what was only in there.
fn unfinished_replacement(path: &str, done: &str) -> Option<SourceReceipt> {
    if !Path::new(done).is_file() {
        return None;
    }
    let source: SourceReceipt =
        serde_json::from_slice(&fs::read(format!("{path}.salvaged-source")).ok()?).ok()?;
    // Backup tools preserve old timestamps. Only identical source bytes can
    // authorize a resume, and their preserved damaged copy must still exist.
    let (main_digest, wal_digest) = source_digest(path).ok()?;
    if !Path::new(&source.copy).is_file() || main_digest != source.digest {
        return None;
    }
    // An interruption may be before or after removing the source WAL. A
    // still-present WAL must be exactly the one read into this candidate.
    if wal_digest.is_some() && wal_digest != source.wal_digest {
        return None;
    }
    Some(source)
}

/// How many events are in the new file at `done`, if all of it can be read. It
/// was checked when it was written, but that was before the computer stopped.
fn events_if_undamaged(done: &str) -> Option<usize> {
    let conn = Connection::open_with_flags(done, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let check: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .ok()?;
    if check != "ok" {
        return None;
    }
    let count = |table| {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .ok()
    };
    let _: (usize, usize) = (count("buckets")?, count("key_value")?);
    check_privacy_filters(&conn).ok()?;
    count("events")
}

/// Undo the removal of the WAL, to read the database again with all its events.
fn put_wal_back(path: &str, partial: &str, source: &SourceReceipt) -> Result<(), String> {
    let copy = wal(&source.copy);
    if source.wal_digest.is_none() || fs::metadata(wal(path)).is_ok_and(|meta| meta.len() > 0) {
        return Ok(());
    }
    if digest(&copy).ok() != source.wal_digest {
        warn!("{copy} is damaged or missing, so events that were only in there are lost");
        return Ok(());
    }
    // Under its own name only when it is complete.
    copy_file(&copy, &wal(partial))?;
    fs::rename(wal(partial), wal(path))
        .and_then(|()| sync_folder(path))
        .map_err(|e| format!("could not put {} back: {e}", wal(path)))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SourceReceipt {
    digest: Vec<u8>,
    wal_digest: Option<Vec<u8>>,
    copy: String,
}

fn source_digest(path: &str) -> std::io::Result<(Vec<u8>, Option<Vec<u8>>)> {
    let wal_digest = match fs::metadata(wal(path)) {
        Ok(meta) if meta.len() > 0 => Some(digest(&wal(path))?),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    Ok((digest_database(fs::File::open(path)?)?, wal_digest))
}

/// The bytes SQLite locks. It never stores anything in the page they are in.
const LOCK_START: u64 = 1 << 30;
const LOCK_END: u64 = LOCK_START + 512;

fn digest(path: &str) -> std::io::Result<Vec<u8>> {
    let mut hash = Sha256::new();
    add_to_hash(&mut hash, fs::File::open(path)?)?;
    Ok(hash.finalize().to_vec())
}

/// Hash a database from where `file` is, without the bytes of the lock. On
/// Windows nobody can read those while SQLite has the database locked, not even
/// this process.
fn digest_database(mut file: fs::File) -> std::io::Result<Vec<u8>> {
    let mut hash = Sha256::new();
    let before_lock = LOCK_START.saturating_sub(file.stream_position()?);
    add_to_hash(&mut hash, (&file).take(before_lock))?;
    file.seek(SeekFrom::Start(LOCK_END))?;
    add_to_hash(&mut hash, file)?;
    Ok(hash.finalize().to_vec())
}

fn add_to_hash(hash: &mut Sha256, mut from: impl Read) -> std::io::Result<()> {
    let mut buffer = [0; 65536];
    loop {
        let count = from.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        hash.update(&buffer[..count]);
    }
}

/// Persist the source identity before publishing `.salvaged` or removing its WAL.
pub(crate) fn record_source(path: &str, copy: &str) -> Result<(), String> {
    let write = || -> Result<(), Box<dyn std::error::Error>> {
        let (digest, wal_digest) = source_digest(path)?;
        let source = SourceReceipt {
            digest,
            wal_digest,
            copy: copy.into(),
        };
        let mut file = fs::File::create(format!("{path}.salvaged-source"))?;
        file.write_all(&serde_json::to_vec(&source)?)?;
        file.sync_all()?;
        sync_folder(path)?;
        Ok(())
    };
    write().map_err(|e| format!("could not record the salvage source: {e}"))
}

/// `.` for a path that is only a file name.
fn folder(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Put `new` in the place of the database at `path`, of which `copy` is a copy.
/// After an error the database is as it was.
pub(crate) fn replace(path: &str, new: &str, copy: &str) -> Result<(), String> {
    replace_with(path, new, copy, sync_folder)
}

pub(crate) fn replace_with(
    path: &str,
    new: &str,
    copy: &str,
    sync_folder: impl Fn(&str) -> std::io::Result<()>,
) -> Result<(), String> {
    // The WAL goes first, because SQLite would apply it to the new file. Without
    // the sync, a power cut could bring it back beside the new file.
    // After an earlier error it was moved back from the copy, and is the only one.
    let has_events = fs::metadata(wal(path)).is_ok_and(|meta| meta.len() > 0);
    let removed = if has_events && !Path::new(&wal(copy)).exists() {
        fs::rename(wal(path), wal(copy)).map_err(|e| format!("could not move the WAL: {e}"))
    } else {
        remove(&wal(path))
    };
    removed
        .and_then(|()| remove(&format!("{path}-shm")))
        .and_then(|()| sync_folder(path).map_err(|e| format!("could not sync the folder: {e}")))
        .and_then(|()| {
            fs::rename(new, path).map_err(|e| format!("could not replace the file: {e}"))
        })
        .map(|()| {
            // Before a new WAL is written for it.
            if let Err(e) = sync_folder(path) {
                warn!("Could not sync the folder of {path}: {e}");
            } else if let Err(e) = remove(&format!("{path}.salvaged-source")) {
                warn!("Could not remove the salvage source receipt: {e}");
            }
        })
        .inspect_err(|_| {
            // Its events are needed again on the next start.
            if Path::new(&wal(copy)).exists() && !Path::new(&wal(path)).exists() {
                let put_back = fs::rename(wal(copy), wal(path));
                let _ = sync_folder(path);
                if let Err(e) = put_back {
                    error!("Could not put {} back: {e}", wal(path));
                }
            }
        })
}

/// So that a new name is still there after a power cut. Windows can't do this.
fn sync_folder(path: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::File::open(folder(Path::new(path)))?.sync_all()?;
    let _ = path;
    Ok(())
}

fn wal(path: &str) -> String {
    format!("{path}-wal")
}

fn remove(path: &str) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("could not remove {path}: {e}"))
        }
        _ => Ok(()),
    }
}

fn copy_file(from: &str, to: &str) -> Result<(), String> {
    fs::copy(from, to)
        .and_then(|_| fs::OpenOptions::new().write(true).open(to)?.sync_all())
        .map_err(|e| format!("could not copy the damaged file: {e}"))
}

/// SQLite refuses a file shorter than its header says. Fill the missing end
/// with empty pages, which are then the only ones it can't read.
fn pad(path: &str) -> Result<(), String> {
    let pad = || -> std::io::Result<()> {
        let mut header = [0u8; 32];
        let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        file.read_exact(&mut header)?;
        let page_size = match u16::from_be_bytes([header[16], header[17]]) {
            1 => 65536,
            size => u64::from(size),
        };
        let pages = u32::from_be_bytes([header[28], header[29], header[30], header[31]]);
        let expected = u64::from(pages) * page_size;
        let actual = file.metadata()?.len();
        // More than half missing: rather a damaged header than a short file.
        if actual < expected && expected <= actual * 2 {
            file.set_len(expected)?;
            file.sync_all()?;
        }
        Ok(())
    };
    pad().map_err(|e| format!("could not prepare the copy: {e}"))
}

/// Returns the number of events saved, and of those lost if that is known.
fn read_into(copy: &str, new: &str) -> Result<(usize, Option<usize>), String> {
    let old = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let mut version: i32 = old
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if version == 0 {
        // Restored with `sqlite3 .dump`, which leaves the version out.
        version = _infer_db_version(&old);
    }
    if version < MIN_READ_COMPAT_DB_VERSION {
        return Err(format!("database version {version} is too old for this"));
    }
    if version > NEWEST_DB_VERSION {
        return Err(format!("database version {version} is of a newer version"));
    }

    create_private(new).map_err(|e| format!("could not create the new file: {e}"))?;
    let mut conn = Connection::open(new).map_err(|e| e.to_string())?;
    DatastoreInstance::new(&conn, true).map_err(|e| format!("{e:?}"))?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    copy_whole_table(&old, &tx, "buckets")?;
    copy_whole_table(&old, &tx, "key_value")?;
    check_privacy_filters(&tx)?;
    let events = copy_events(&old, &tx)?;
    // An index has every event, also those whose own page is damaged.
    let lost = old
        .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
        .ok()
        .and_then(|all: usize| all.checked_sub(events));
    tx.commit().map_err(|e| e.to_string())?;

    let check: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if check != "ok" {
        return Err(format!("the new file is damaged too: {check}"));
    }
    conn.close().map_err(|(_, e)| e.to_string())?;
    fs::OpenOptions::new()
        .write(true)
        .open(new)
        .and_then(|file| file.sync_all())
        .map_err(|e| e.to_string())?;
    Ok((events, lost))
}

/// SQLite can return a damaged setting without an error, and the server starts
/// without the filters it can't parse.
fn check_privacy_filters(new: &Connection) -> Result<(), String> {
    let filters: Option<String> = new
        .query_row(
            "SELECT value FROM key_value WHERE key = ?1",
            [PRIVACY_FILTERS_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("could not read the privacy filters: {e}"))?;
    if let Some(filters) = filters {
        // Also when only one rule is invalid: it can be one that was damaged.
        PrivacyFilterEngine::from_json(&filters)
            .map_err(|e| format!("the privacy filters are damaged: {e}"))?;
    }
    Ok(())
}

/// Nobody else may read the file while it is filled. It gets the permissions of
/// the old one when it is complete.
fn create_private(path: &str) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(|_| ())
}

/// All rows or an error.
fn copy_whole_table(old: &Connection, new: &Connection, table: &str) -> Result<(), String> {
    let copy = || -> rusqlite::Result<()> {
        let mut select = old.prepare(&format!("SELECT * FROM {table} NOT INDEXED"))?;
        let columns = select.column_names().join(", ");
        let count = select.column_count();
        let marks = vec!["?"; count].join(", ");
        let mut insert =
            new.prepare(&format!("INSERT INTO {table} ({columns}) VALUES ({marks})"))?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let values = (0..count)
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            insert.execute(rusqlite::params_from_iter(values))?;
        }
        Ok(())
    };
    copy().map_err(|e| format!("could not read all of '{table}': {e}"))
}

type EventRow = (i64, i64, i64, i64, String);

fn event_row(row: &Row) -> rusqlite::Result<EventRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

/// For when the number of the last event is lost. No event has a higher one than
/// this, or 0 if no event is found.
fn number_above_all_events(old: &Connection) -> rusqlite::Result<i64> {
    let mut select = old.prepare("SELECT 1 FROM events NOT INDEXED WHERE id >= ?1 LIMIT 1")?;
    let mut found = 0;
    let mut next = Some(1i64);
    while let Some(id) = next {
        match select.exists([id]) {
            Ok(true) => found = id,
            Ok(false) => return Ok(id - 1),
            // A damaged page, which can have more events after it.
            Err(_) => {}
        }
        next = id.checked_add(id / 16 + 1);
    }
    // The page with the last event is damaged too. Leave room for what is around it.
    Ok(found.saturating_mul(2))
}

/// The number of the first event, or 1 if none is lower. If the first page is
/// damaged, no search from below gets past it, so go down from 0 until a page
/// can't be read. Events between that one and the first page are then lost.
pub(crate) fn lowest_id(old: &Connection) -> rusqlite::Result<i64> {
    let first = old.query_row(
        "SELECT id FROM events NOT INDEXED ORDER BY id LIMIT 1",
        [],
        |row| row.get(0),
    );
    if let Ok(id) = first {
        return Ok(id);
    }
    let mut select =
        old.prepare("SELECT id FROM events NOT INDEXED WHERE id < 1 ORDER BY id DESC")?;
    let mut rows = select.query([])?;
    let mut lowest = 1;
    while let Ok(Some(row)) = rows.next() {
        lowest = lowest.min(row.get(0)?);
    }
    Ok(lowest)
}

fn copy_events(old: &Connection, new: &Connection) -> Result<usize, String> {
    let text = |e: rusqlite::Error| e.to_string();
    let known: rusqlite::Result<i64> = old.query_row(
        "SELECT seq FROM sqlite_sequence WHERE name = 'events'",
        [],
        |row| row.get(0),
    );
    // Use the table's last ID when readable, or reserve the estimated range
    // when its tail is damaged. A damaged low sequence must not recycle IDs
    // from that missing tail either.
    let table_last: i64 = old
        .query_row("SELECT MAX(id) FROM events NOT INDEXED", [], |row| {
            row.get(0)
        })
        .or_else(|_| number_above_all_events(old))
        .map_err(text)?;
    let (last_id, sequence) = match known {
        // A larger historical sequence still reserves deleted IDs, but cap it so
        // a damaged sqlite_sequence cannot exhaust AUTOINCREMENT (SQLITE_FULL).
        Ok(sequence) => (
            sequence.max(table_last),
            sequence.max(table_last).min(i64::MAX / 2),
        ),
        // The highest possible number would leave none for new events.
        Err(_) => (table_last, table_last.min(i64::MAX / 2)),
    };
    let buckets = new
        .prepare("SELECT id FROM buckets")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<HashSet<i64>>>()
        })
        .map_err(text)?;
    let mut select = old
        .prepare(
            "SELECT id, bucketrow, starttime, endtime, data FROM events NOT INDEXED
             WHERE id >= ?1 ORDER BY id",
        )
        .map_err(text)?;
    let mut insert = new
        .prepare(
            "INSERT OR IGNORE INTO events (id, bucketrow, starttime, endtime, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(text)?;

    let mut saved = 0;
    let mut failed = 0;
    let mut rejected = 0;
    // Numbers below 1 only come from a client that chose them.
    for (first, last) in [(1, last_id), (lowest_id(old).map_err(text)?, 0)] {
        if first > last {
            continue;
        }
        // Read on until a damaged page, then read both halves of the range. That
        // reads some events again, but where to go on can't be told from the last
        // number: it may be a wrong one. The widest ranges come first, for when
        // there is too much damage to finish.
        let mut ranges = VecDeque::from([(first, last)]);
        while let Some((first, last)) = ranges.pop_front() {
            let mut beyond = 0;
            let mut rows = select.query([first]).map_err(text)?;
            loop {
                match rows.next() {
                    Ok(Some(row)) => {
                        let id: i64 = row.get(0).map_err(text)?;
                        // A damaged page can also give rows that make no sense.
                        // So one number beyond the range is not yet its end, and
                        // beyond the last event there is none.
                        if id > last {
                            beyond += 1;
                            if last < last_id && beyond == 2 {
                                break;
                            }
                            continue;
                        }
                        beyond = 0;
                        let Ok((id, bucket, start, end, data)) = event_row(row) else {
                            rejected += 1;
                            continue;
                        };
                        // An event with unreadable data is never shown, so it
                        // counts as lost.
                        if !buckets.contains(&bucket)
                            || serde_json::from_str::<serde_json::Map<_, _>>(&data).is_err()
                        {
                            rejected += 1;
                            continue;
                        }
                        saved += insert
                            .execute(params![id, bucket, start, end, data])
                            .map_err(text)?;
                    }
                    Ok(None) => break,
                    // Also after a number beyond the range, which may be wrong.
                    Err(_) => {
                        failed += 1;
                        if first < last && failed < MAX_FAILED_READS {
                            let middle = midpoint(first, last);
                            ranges.push_back((first, middle));
                            ranges.push_back((middle + 1, last));
                        }
                        break;
                    }
                }
            }
        }
    }
    if saved == 0 && failed + rejected > 0 {
        return Err("could not read any events".to_string());
    }
    // Numbers of lost events must not be used again, and a damaged low sequence
    // must not move the replacement's counter behind the events we saved.
    let highest_saved: i64 = new
        .query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |row| {
            row.get(0)
        })
        .map_err(text)?;
    let sequence = sequence.max(highest_saved);
    new.execute("DELETE FROM sqlite_sequence WHERE name = 'events'", [])
        .and_then(|_| {
            new.execute(
                "INSERT INTO sqlite_sequence (name, seq) VALUES ('events', ?1)",
                [sequence],
            )
        })
        .map_err(text)?;
    Ok(saved)
}

fn midpoint(first: i64, last: i64) -> i64 {
    (i128::from(first) + (i128::from(last) - i128::from(first)) / 2) as i64
}

#[test]
fn splitting_a_damaged_range_always_makes_progress() {
    for (first, last) in [
        (i64::MIN, i64::MAX),
        (i64::MIN, i64::MIN + 1),
        (-2, -1),
        (-1, 0),
        (0, 1),
    ] {
        let middle = midpoint(first, last);
        assert!(
            first <= middle && middle < last,
            "{first}..{last} split at {middle}"
        );
    }
}

#[test]
fn folder_of_a_file_name_is_the_current_one() {
    assert_eq!(folder(Path::new("a.db")), Path::new("."));
    assert_eq!(folder(Path::new("b/a.db")), Path::new("b"));
}

#[test]
fn use_check_must_exclude_a_later_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("race.db");
    let path = path.to_str().unwrap();
    let db = Connection::open(path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE test(value INTEGER);")
        .unwrap();
    db.close().unwrap();
    let _exclusion = check_not_in_use(path).unwrap();
    let other = Connection::open(path).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    assert!(other.execute("INSERT INTO test VALUES (1)", []).is_err());
}

/// More than 1 GiB, so that the file has the bytes SQLite locks.
#[test]
fn large_database_can_be_compared_while_it_is_locked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.db");
    let path = path.to_str().unwrap();
    Connection::open(path)
        .unwrap()
        .execute_batch("CREATE TABLE test(value)")
        .unwrap();
    let exclusion = check_not_in_use(path).unwrap();
    assert!(exclusion.0.is_some());
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(LOCK_END + 4096).unwrap();

    let open_at = |start| {
        let mut file = fs::File::open(path).unwrap();
        file.seek(SeekFrom::Start(start)).unwrap();
        file
    };
    let read_lock = open_at(LOCK_START).read_exact(&mut [0; 512]);
    assert_eq!(read_lock.is_err(), cfg!(windows), "{read_lock:?}");

    // Not from the start, which would take long in a debug build.
    let digest = || digest_database(open_at(LOCK_START - 4096)).unwrap();
    let mut seen = vec![digest()];
    for at in [LOCK_START - 1, LOCK_END, LOCK_END + 4095] {
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(b"x").unwrap();
        let new = digest();
        assert!(!seen.contains(&new), "a change at {at} is not seen");
        seen.push(new);
    }
}

/// SQLite doesn't give out the lock for a file that is too short. It must not
/// let anyone else write to it either.
#[test]
fn nobody_can_write_to_a_cut_off_file() {
    for (mode, with_wal) in [("DELETE", false), ("WAL", false), ("WAL", true)] {
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole.db");
        let path = dir.path().join("cut.db");
        let (whole, path) = (whole.to_str().unwrap(), path.to_str().unwrap());
        let db = Connection::open(whole).unwrap();
        db.execute_batch(&format!(
            "PRAGMA journal_mode={mode}; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE test(value); INSERT INTO test VALUES (zeroblob(50000));
             PRAGMA wal_checkpoint(TRUNCATE);"
        ))
        .unwrap();
        if with_wal {
            db.execute("INSERT INTO test VALUES (1)", []).unwrap();
            fs::copy(wal(whole), wal(path)).unwrap();
        }
        fs::copy(whole, path).unwrap();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(file.metadata().unwrap().len() - 8192).unwrap();
        drop(file);

        let exclusion = check_not_in_use(path).unwrap();
        let other = Connection::open(path).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let write = other.execute("INSERT INTO test VALUES (2)", []);
        eprintln!(
            "{mode} {with_wal}: held={} {write:?}",
            exclusion.0.is_some()
        );
        assert!(write.is_err(), "{mode}, WAL: {with_wal}");
    }
}
