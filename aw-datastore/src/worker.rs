use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::{
    fs::File,
    io::{BufWriter, Write},
};

use chrono::DateTime;
use chrono::Utc;

use rusqlite::Connection;
use rusqlite::DropBehavior;
use rusqlite::OpenFlags;
use rusqlite::Transaction;
use rusqlite::TransactionBehavior;

use aw_models::Bucket;
use aw_models::Event;
use aw_models::TryVec;

use crate::datastore::{NEW_ANDROID_PREFIX, OLD_ANDROID_PREFIX};
use crate::index_repair::rebuild_indexes;
use crate::legacy_import::{
    LEGACY_IMPORT_SOURCE_KEY, LEGACY_IMPORT_STATE_FAILED, LEGACY_IMPORT_STATE_KEY,
};
use crate::privacy_filter::PrivacyFilterEngine;
use crate::request_channel;
use crate::salvage::{forget_source, has_unfinished_replacement, is_unreadable, lock, salvage};
use crate::DatastoreError;
use crate::DatastoreInstance;
use crate::DatastoreMethod;

type RequestSender = request_channel::RequestSender<Command, Result<Response, DatastoreError>>;
type RequestReceiver = request_channel::RequestReceiver<Command, Result<Response, DatastoreError>>;

/// Longest a write stays in the open batch before it is committed, including
/// when the worker is idle.
const COMMIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

// CLOCK_BOOTTIME is monotonic and includes device suspend on Linux/Android.
// std::time::Instant uses CLOCK_MONOTONIC there, which stops during suspend.
// A request on wake therefore commits an overdue batch immediately; the
// channel timeout itself still waits in awake time when no request arrives.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct CommitInstant(rustix::time::Timespec);

#[cfg(any(target_os = "linux", target_os = "android"))]
impl CommitInstant {
    fn now() -> Self {
        Self(rustix::time::clock_gettime(rustix::time::ClockId::Boottime))
    }

    fn elapsed(&self) -> std::time::Duration {
        let now = Self::now();
        (now.0 - self.0)
            .try_into()
            .expect("monotonic boot clock went backwards")
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
use std::time::Instant as CommitInstant;

/// SQLite URI for a side-effect-free open: no `-wal`/`-shm`, no locks that
/// fight a file syncer. `?`/`#`/`%` in the path are encoded so they cannot
/// be parsed as the query string.
///
/// `immutable=1` is load-bearing. It tells SQLite the file cannot change, so
/// the open never creates `-wal`/`-shm` and never takes a lock — which is
/// why a pull can read a peer file in a directory this device does not own.
/// Do not drop it to "see the WAL": that reintroduces sidecars in peers'
/// folders, and a plain `mode=ro` connection then rejects `BEGIN IMMEDIATE`.
/// See [`Datastore::open_read_only`].
///
/// The connection can live across a multi-page pull. Syncthing/Dropbox write
/// a temp file and rename, so an open handle keeps the old inode on POSIX
/// (a consistent snapshot) and blocks the rename on Windows (the syncer
/// retries). Only in-place rewriting (`rsync --inplace`, a naive `cp` over
/// the file) defeats it. Copy-then-open is the belt-and-braces option if
/// that ever bites; not needed now.
///
/// Windows path normalisation (backslash → slash, drive-letter, UNC) is
/// gated on `cfg!(windows)`, not path shape. A backslash is a legal POSIX
/// filename character; rewriting it on Linux/macOS would make the probe
/// target a different file.
pub fn sqlite_readonly_uri(path: &str) -> String {
    let encoded = path
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    if cfg!(windows) {
        let encoded = encoded.replace('\\', "/");
        let has_drive_letter = encoded.len() >= 2 && encoded.as_bytes().get(1) == Some(&b':');
        let is_unc = encoded.starts_with("//");
        if has_drive_letter {
            return format!("file:///{encoded}?mode=ro&immutable=1");
        }
        if is_unc {
            // SQLite UNC form is file:////server/share/file.db (four slashes).
            return format!("file://{encoded}?mode=ro&immutable=1");
        }
    }
    format!("file:{encoded}?mode=ro&immutable=1")
}

/// Read-only connection that shares the WAL with a writer in this process:
/// plain path (no `immutable`), so SQLite consults `-wal`/`-shm` and every
/// committed transaction is visible.
fn open_reader_connection(path: &str) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn open_readonly_connection(path: &str) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        sqlite_readonly_uri(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
}

/// `PRAGMA quick_check` on a separate read-only connection.
///
/// Returns the problems found (empty when the database is healthy). A file
/// too damaged to even prepare the statement is reported as a problem rather
/// than an error, so callers can tell "corrupt" from "could not check".
fn quick_check(path: &str) -> rusqlite::Result<Vec<String>> {
    let run = || -> rusqlite::Result<Vec<String>> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut stmt = conn.prepare("PRAGMA quick_check(20)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    };
    match run() {
        Ok(rows) if rows == ["ok"] => Ok(vec![]),
        Ok(rows) => Ok(rows),
        Err(rusqlite::Error::SqliteFailure(e, msg))
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            Ok(vec![msg.unwrap_or_else(|| e.to_string())])
        }
        Err(e) => Err(e),
    }
}

/// Check the database for corruption without delaying startup.
///
/// A forced kill (e.g. Windows Update rebooting the machine) can leave a
/// damaged database behind. The server then keeps running, slowly and with
/// gaps, and nothing says why (ActivityWatch/aw-server-rust#467). The check
/// reads the whole file, so it runs on its own read-only connection in the
/// background: WAL readers never block the writer.
///
/// Sets `damaged` when the check fails, for the worker to act on: it holds the
/// write lock nearly all the time, so nobody else could repair the file.
fn spawn_integrity_check(path: String, damaged: Arc<AtomicBool>) {
    let spawned = thread::Builder::new()
        .name("aw-datastore-quick-check".to_string())
        .spawn(move || {
            let start = std::time::Instant::now();
            match quick_check(&path) {
                Ok(problems) if problems.is_empty() => info!(
                    "Database integrity check (quick_check) passed in {:.2?}",
                    start.elapsed()
                ),
                Ok(problems) => {
                    error!(
                        "Database integrity check FAILED for {path}: {}",
                        problems.join("; ")
                    );
                    damaged.store(true, Ordering::Release);
                }
                Err(e) => warn!("Could not run database integrity check on {path}: {e}"),
            }
        });
    if let Err(e) = spawned {
        warn!("Could not start database integrity check thread: {e}");
    }
}

/// Repair a database that failed the integrity check, if only its indexes are
/// damaged. Otherwise say what the user can do, unless the events are saved next.
fn repair(conn: &mut Connection, path: &str, repairs: &AtomicU64, salvage_next: bool) -> bool {
    let start = std::time::Instant::now();
    match rebuild_indexes(conn, path) {
        Ok(copy) => {
            repairs.fetch_add(1, Ordering::Release);
            // The rebuilt file went through the WAL, which stays that large.
            checkpoint_wal(conn);
            warn!(
                "Repaired {path} in {:.2?}: only indexes were damaged, and they were rebuilt. \
                 No stored events were lost.",
                start.elapsed()
            );
            if let Some(copy) = copy {
                warn!(
                    "The damaged file was kept as {}; you can delete it.",
                    copy.display()
                );
            }
            true
        }
        Err(e) if salvage_next => {
            warn!("Could not repair {path} by rebuilding its indexes ({e}).");
            false
        }
        Err(e) => {
            error!(
                "Could not repair {path} by rebuilding its indexes ({e}). \
                 ActivityWatch may be slow or lose data. Stop aw-server, back up \
                 the file, then recover it with \
                 `sqlite3 <db> .recover | sqlite3 <new db>` \
                 (https://sqlite.org/recovery.html) or restore a backup."
            );
            false
        }
    }
}

/// Save the readable events of a database the server can't start with.
fn salvage_or_panic(path: &str) {
    let start = std::time::Instant::now();
    let lock = lock(path);
    let needs_salvage = || {
        has_unfinished_replacement(path)
            || is_unreadable(path)
            || !quick_check(path).is_ok_and(|problems| problems.is_empty())
    };
    if lock.is_ok() && !needs_salvage() {
        info!("Another process has just saved the events of {path}");
        return;
    }
    match lock.and_then(|_lock| salvage(path)) {
        Ok(saved) => {
            let lost = match saved.lost {
                Some(lost) => format!("{lost} could not be read"),
                None => "the damaged part could not be read".to_string(),
            };
            error!(
                "The database {path} was damaged. Saved {} events into a new file in {:.2?}; {lost}. \
                 The damaged file was kept as {}.",
                saved.events,
                start.elapsed(),
                saved.copy.display()
            );
        }
        Err(e) => panic!(
            "The database {path} is damaged and could not be saved: {e}. Back up the file, then \
             recover it with `sqlite3 <db> .recover | sqlite3 <new db>` \
             (https://sqlite.org/recovery.html) or restore a backup."
        ),
    }
}

/// Settings SQLite does not keep in the file, and the switch to WAL.
fn configure(conn: &Connection, method: &DatastoreMethod, read_only: bool) {
    // System SQLite may default to foreign keys off; match the bundled build
    // explicitly before opening any transaction.
    conn.pragma_update(None, "foreign_keys", true)
        .expect("Failed to enable foreign key enforcement");

    // Set busy timeout to handle concurrent access on systems with strict file locking (e.g., Windows)
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .expect("Failed to set busy timeout");

    // WAL / synchronous=FULL are writes. Skip them on a peer file: a pull
    // must not create `-wal`/`-shm` in a directory this device does not
    // own (ActivityWatch/aw-server-rust#693). In-memory databases ignore
    // the request (journal_mode stays "memory").
    if !read_only {
        let journal_mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .expect("Failed to query journal_mode");
        if !matches!(method, DatastoreMethod::Memory()) && journal_mode != "wal" {
            warn!("Failed to enable WAL (journal_mode={journal_mode}), continuing without it");
        }
        conn.pragma_update(None, "synchronous", "FULL")
            .expect("Failed to set synchronous=FULL");
        // Overwrite deleted events. SQLite only marks their space as free
        // otherwise, and the text stays readable in the file.
        conn.pragma_update_and_check(None, "secure_delete", "ON", |_| Ok(()))
            .expect("Failed to set secure_delete=ON");
    }
}

/// Fold the WAL back into the main file on a clean close, so a forced kill
/// later has nothing pending to replay.
fn checkpoint_wal(conn: &Connection) {
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    });
    match result {
        Ok((0, _, _)) => debug!("Checkpointed WAL on close"),
        Ok((busy, log, done)) => warn!(
            "WAL checkpoint on close incomplete (busy={busy}, log={log}, checkpointed={done})"
        ),
        Err(e) => warn!("WAL checkpoint on close failed: {e}"),
    }
}

/// Read `user_version` without mutating the file.
///
/// A `.dump`-restored database reports 0 because the pragma is not dumped, so
/// a 0 falls back to schema inference; otherwise [`Datastore::open_read_only`]
/// would skip a restored peer as unsupported (ActivityWatch/aw-server-rust#776).
fn probe_user_version(path: &str) -> Result<i32, DatastoreError> {
    let conn = open_readonly_connection(path).map_err(|e| {
        DatastoreError::InternalError(format!("read-only open failed for {path}: {e}"))
    })?;
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| {
            DatastoreError::InternalError(format!("user_version read failed for {path}: {e}"))
        })?;
    if version == 0 {
        Ok(crate::datastore::_infer_db_version(&conn))
    } else {
        Ok(version)
    }
}

#[derive(Clone)]
pub struct Datastore {
    requester: RequestSender,
    /// Set by the worker when SQLite opened a database that should be
    /// writable read-only instead. Reads still work; see [`Datastore::is_write_protected`].
    write_protected: Arc<AtomicBool>,
    repairs: Arc<AtomicU64>,
    writes_failing: Arc<AtomicBool>,
}

impl fmt::Debug for Datastore {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Datastore()")
    }
}

/*
 * TODO:
 * - Allow read requests to go straight through a read-only db connection instead of requesting the
 * worker thread for better performance?
 * TODO: Add an separate "Import" request which does an import with an transaction
 */

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Response {
    Export(File, Option<String>),
    ExportCsv(File),
    Empty(),
    Bucket(Bucket),
    BucketMap(HashMap<String, Bucket>),
    Event(Event),
    EventList(Vec<Event>),
    FilteredEvents(Vec<Option<Event>>),
    Count(i64),
    KeyValue(String),
    KeyValues(HashMap<String, String>),
    CreateBucketConflict(Bucket, Vec<Event>),
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Command {
    Export(
        Option<String>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        File,
    ),
    ExportCsv(
        String,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<u64>,
        File,
    ),
    CreateBucket(Bucket),
    CreateBucketWithEvents(Bucket, Vec<Event>),
    DeleteBucket(String),
    GetBucket(String),
    GetBuckets(),
    /// Bucket, events, and whether to acknowledge only after the commit.
    InsertEvents(String, Vec<Event>, bool),
    FilterEvents(String, Vec<Event>),
    Heartbeat(String, Event, f64, bool),
    GetEvent(String, i64),
    GetEvents(
        String,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<u64>,
        bool,
    ),
    GetEventCount(String, Option<DateTime<Utc>>, Option<DateTime<Utc>>),
    DeleteEventsById(String, Vec<i64>, bool),
    ForceCommit(),
    GetKeyValues(String),
    GetKeyValue(String),
    SetKeyValue(String, String),
    SetKeyValueAndCommit(String, String),
    SetJsonFieldAndCommit(String, String, serde_json::Value),
    DeleteKeyValue(String),
    RefreshPrivacyFilter(),
    ReloadBuckets(),
    RenameBucket(String, String),
    MigrateHostname(String),
    MigrateTestBucketNames(),
    Close(),
}

impl Command {
    /// The bucket a read command targets, for a reader's cache-miss retry.
    fn read_bucket_id(&self) -> Option<&str> {
        match self {
            Command::GetBucket(id)
            | Command::GetEvent(id, _)
            | Command::GetEvents(id, ..)
            | Command::GetEventCount(id, ..) => Some(id),
            _ => None,
        }
    }

    /// Whether an `Ok` answer to this command says something was saved.
    fn is_write(&self) -> bool {
        matches!(
            self,
            Command::CreateBucket(_)
                | Command::CreateBucketWithEvents(..)
                | Command::DeleteBucket(_)
                | Command::InsertEvents(..)
                | Command::Heartbeat(..)
                | Command::DeleteEventsById(..)
                | Command::ForceCommit()
                | Command::SetKeyValue(..)
                | Command::SetKeyValueAndCommit(..)
                | Command::SetJsonFieldAndCommit(..)
                | Command::DeleteKeyValue(_)
                | Command::RenameBucket(..)
                | Command::MigrateHostname(_)
                | Command::MigrateTestBucketNames()
                | Command::Close()
        )
    }

    /// A copy of a write that is answered before its commit, to write again if
    /// that commit fails. Every other write waits for the commit.
    fn copy_for_retry(&self) -> Option<Command> {
        match self {
            Command::InsertEvents(bucket, events, false)
                if events.len() <= MAX_UNCOMMITTED_EVENTS =>
            {
                Some(Command::InsertEvents(bucket.clone(), events.clone(), false))
            }
            Command::Heartbeat(bucket, event, pulsetime, false) => Some(Command::Heartbeat(
                bucket.clone(),
                event.clone(),
                *pulsetime,
                false,
            )),
            Command::DeleteEventsById(bucket, ids, false) => Some(Command::DeleteEventsById(
                bucket.clone(),
                ids.clone(),
                false,
            )),
            _ => None,
        }
    }
}

/// A batch with more events than this is committed, and the request that got it
/// there is answered only after that.
const MAX_UNCOMMITTED_EVENTS: usize = 100;

/// Key the webui writes via POST /0/settings/privacy_filters.
/// The worker's in-memory PrivacyFilterEngine is the only thing that actually
/// filters inserts/heartbeats, so every write/delete of this key (and startup)
/// must reload the engine. RefreshPrivacyFilter exists for explicit reloads.
pub(crate) const PRIVACY_FILTERS_KEY: &str = "settings.privacy_filters";
const STOPWATCH_BUCKET_TYPE: &str = "general.stopwatch";

/// Resync the bucket cache with the database after a failed commit.
///
/// Requests in the batch updated the bucket cache (creates, deletes, renames,
/// bucket bounds) as they ran. The database rolled the batch back, so re-read it
/// instead of undoing the changes by hand.
fn resync_after_failed_commit(ds: &mut DatastoreInstance, conn: &Connection) {
    if let Err(err) = ds.reload_buckets(conn) {
        error!("Failed to reload buckets after a failed commit: {err:?}");
    }
}

/// Rows this connection has inserted, updated or deleted since it was opened.
fn total_changes(conn: &Connection) -> i64 {
    conn.query_row("SELECT total_changes()", [], |row| row.get(0))
        .unwrap_or(0)
}

fn commit_error(reason: &str) -> Result<Response, DatastoreError> {
    Err(DatastoreError::InternalError(format!(
        "Failed to commit datastore transaction: {reason}"
    )))
}

fn _unwrap_empty_response(response: Response) -> Result<(), DatastoreError> {
    match response {
        Response::Empty() => Ok(()),
        _ => panic!("Invalid response"),
    }
}

/// Controls whether/how `Datastore::new*` attempts a legacy (Python
/// aw-server) database import on startup. See `ensure_legacy_import` for the
/// semantics of `force` and `db_path_override`.
#[derive(Clone, Default)]
pub struct LegacyImportOptions {
    /// Whether a legacy import should be attempted at all.
    pub enabled: bool,
    /// Run the import even if the datastore was not freshly created.
    /// Corresponds to `aw-server --import-legacy`.
    pub force: bool,
    /// Override the default `peewee-sqlite.v2.db` lookup path.
    /// Corresponds to `aw-server --legacy-dbpath <PATH>`.
    pub db_path_override: Option<String>,
    /// Optional callback invoked periodically with import progress.
    pub on_progress: Option<crate::LegacyImportProgressCallback>,
}

impl std::fmt::Debug for LegacyImportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegacyImportOptions")
            .field("enabled", &self.enabled)
            .field("force", &self.force)
            .field("db_path_override", &self.db_path_override)
            .field("on_progress", &self.on_progress.is_some())
            .finish()
    }
}

/// Keeps what a rolled-back `windows_python_recovery` import recorded about its
/// failure. With `give_up` the request ends as `failed` and is not tried again at
/// startup; `aw-server --import-legacy` still runs the import explicitly.
fn record_failed_recovery(
    conn: &mut Connection,
    ds: &DatastoreInstance,
    source: Option<&str>,
    state: Option<&str>,
    give_up: bool,
) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| err.to_string())?;
    let entries = [
        (LEGACY_IMPORT_SOURCE_KEY, source),
        (LEGACY_IMPORT_STATE_KEY, state),
        ("windows_python_recovery", give_up.then_some("failed")),
    ];
    for (key, value) in entries {
        if let Some(value) = value {
            ds.insert_key_value(&tx, key, value)
                .map_err(|err| format!("{err:?}"))?;
        }
    }
    tx.commit().map_err(|err| err.to_string())
}

struct DatastoreWorker {
    responder: RequestReceiver,
    legacy_import_opts: LegacyImportOptions,
    quit: bool,
    uncommitted_events: usize,
    commit: bool,
    /// Writes of the open batch that were answered before their commit. After a
    /// failed commit they are kept here and written again until one succeeds.
    unsaved: Vec<Command>,
    /// The last commit failed. Until one succeeds, writes are answered only
    /// after their own commit, so a client knows to keep what was not saved.
    commit_failing: bool,
    /// `commit_failing`, for [`Datastore::writes_failing`].
    writes_failing: Arc<AtomicBool>,
    last_heartbeat: HashMap<String, Option<Event>>,
    /// Buckets whose latest heartbeat was dropped by a privacy filter. The next
    /// one starts a new event, so that the time of the dropped one isn't counted
    /// for what was there before.
    dropped_heartbeat: HashSet<String>,
    /// Whether to start with what is left of a file that is too damaged to open.
    salvage: bool,
    /// The database is damaged and could not be repaired.
    beyond_repair: bool,
    /// Buckets whose last heartbeat failed in such a database, most likely
    /// because the event before it can't be read.
    failed_heartbeat: HashSet<String>,
    privacy_engine: PrivacyFilterEngine,
    /// `FileReader`: a bucket missing from the cache may have been created by
    /// the writer since we loaded it, so reload once before failing.
    reader: bool,
    write_protected: Arc<AtomicBool>,
    /// See [`Datastore::repairs`].
    repairs: Arc<AtomicU64>,
}

impl DatastoreWorker {
    pub fn new(
        responder: RequestReceiver,
        legacy_import_opts: LegacyImportOptions,
        write_protected: Arc<AtomicBool>,
    ) -> Self {
        DatastoreWorker {
            responder,
            write_protected,
            legacy_import_opts,
            quit: false,
            uncommitted_events: 0,
            commit: false,
            unsaved: Vec::new(),
            commit_failing: false,
            writes_failing: Arc::default(),
            last_heartbeat: HashMap::new(),
            dropped_heartbeat: HashSet::new(),
            salvage: true,
            beyond_repair: false,
            failed_heartbeat: HashSet::new(),
            privacy_engine: PrivacyFilterEngine::new(vec![]),
            reader: false,
            repairs: Arc::default(),
        }
    }

    /// Replace the in-memory engine from `settings.privacy_filters`.
    /// Only an absent key clears the engine, so deleting the setting actually
    /// disables filtering. Parse errors and query errors keep the previous
    /// engine: unfiltering on a bad save or a transient database error would
    /// silently store the events these rules exist to keep out.
    fn reload_privacy_engine(&mut self, ds: &DatastoreInstance, conn: &Connection) {
        match ds.get_key_value(conn, PRIVACY_FILTERS_KEY) {
            Ok(json_str) => match PrivacyFilterEngine::from_json(&json_str) {
                Ok(engine) => self.privacy_engine = engine,
                Err(e) => warn!("Failed to parse privacy_filters setting: {e}"),
            },
            Err(DatastoreError::NoSuchKey(_)) => {
                self.privacy_engine = PrivacyFilterEngine::new(vec![]);
            }
            Err(e) => warn!("Failed to load privacy_filters setting: {e:?}"),
        }
    }

    /// Load the stored filters at startup. There is no previous engine to keep
    /// here, so an invalid rule must not take the valid ones down with it.
    fn load_privacy_engine(&mut self, ds: &DatastoreInstance, conn: &Connection) {
        match ds.get_key_value(conn, PRIVACY_FILTERS_KEY) {
            Ok(json_str) => match PrivacyFilterEngine::from_json_skipping_invalid(&json_str) {
                Ok((engine, errors)) => {
                    // Read workers load the same setting; report it once.
                    if !self.reader {
                        for e in errors {
                            error!("{e}. It is NOT applied.");
                        }
                    }
                    self.privacy_engine = engine;
                }
                Err(e) => error!("{e}. No privacy filters are applied."),
            },
            Err(DatastoreError::NoSuchKey(_)) => {}
            Err(e) => warn!("Failed to load privacy_filters setting: {e:?}"),
        }
    }

    fn work_loop(&mut self, method: DatastoreMethod) {
        let read_only = matches!(
            &method,
            DatastoreMethod::FileReadOnly(_) | DatastoreMethod::FileReader(_)
        );
        self.reader = matches!(&method, DatastoreMethod::FileReader(_));

        // Open SQLite connection
        let mut conn = match &method {
            DatastoreMethod::Memory() => {
                Connection::open_in_memory().expect("Failed to create in-memory datastore")
            }
            DatastoreMethod::File(path) => {
                if self.salvage && (has_unfinished_replacement(path) || is_unreadable(path)) {
                    salvage_or_panic(path);
                }
                Connection::open(path).expect("Failed to create datastore")
            }
            DatastoreMethod::FileReadOnly(path) => {
                open_readonly_connection(path).expect("Failed to open datastore read-only")
            }
            DatastoreMethod::FileReader(path) => {
                open_reader_connection(path).expect("Failed to open datastore reader")
            }
            #[cfg(any(feature = "encryption", feature = "encryption-vendored"))]
            DatastoreMethod::FileEncrypted(path, key) => {
                let conn = Connection::open(path).expect("Failed to create encrypted datastore");
                conn.pragma_update(None, "key", key.as_str())
                    .expect("Failed to set SQLCipher encryption key");
                // PRAGMA key always succeeds even with a wrong passphrase; the
                // first real SQL query is what fails. Read user_version immediately
                // to surface an incorrect key as a clear error rather than an
                // opaque panic later.
                conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                    .expect("Failed to open encrypted database: wrong passphrase or not an encrypted database");
                info!("Opened encrypted database at {}", path);
                conn
            }
        };

        // SQLite opens a file it may not write read-only without an error, and
        // then every write fails. Reads still work, so keep serving them and
        // leave it to the embedder to decide (`Datastore::is_write_protected`).
        if !read_only
            && conn
                .is_readonly("main")
                .expect("Failed to query whether the database is read-only")
        {
            self.write_protected.store(true, Ordering::SeqCst);
        }

        configure(&conn, &method, read_only);

        let mut ds = match (DatastoreInstance::new(&conn, !read_only), &method) {
            // Loading the buckets reads a whole index. If that is what is
            // damaged, there is no worker to repair it later.
            (Err(e), DatastoreMethod::File(path))
                if quick_check(path).is_ok_and(|problems| !problems.is_empty()) =>
            {
                error!("Failed to load the buckets of {path}, which is damaged: {e:?}");
                if !repair(&mut conn, path, &self.repairs, self.salvage) && self.salvage {
                    drop(conn);
                    salvage_or_panic(path);
                    conn = Connection::open(path).expect("Failed to open the new datastore");
                    configure(&conn, &method, read_only);
                }
                DatastoreInstance::new(&conn, true).unwrap()
            }
            (ds, _) => ds.unwrap(),
        };

        // After the WAL switch: that needs an exclusive lock a concurrent
        // reader would hold up. And after the repairs above, which it would
        // hold up too. Encrypted files would need the key; skipped.
        let damaged = Arc::new(AtomicBool::new(false));
        if let DatastoreMethod::File(path) = &method {
            if self.salvage && !self.write_protected.load(Ordering::SeqCst) {
                forget_source(path);
            }
            spawn_integrity_check(path.clone(), damaged.clone());
        }

        // A durable migration request survives a process dying between path
        // resolution and actual Python import (including embedded/Tauri startup).
        let python_recovery_pending = !read_only
            && ds
                .get_key_value(&conn, "windows_python_recovery")
                .ok()
                .as_deref()
                == Some("pending");

        // Ensure legacy import.
        // Importing writes; a write-protected database cannot take it.
        if self.legacy_import_opts.enabled && !self.write_protected.load(Ordering::SeqCst) {
            if python_recovery_pending {
                // Keep windows_python_recovery atomic so a marker-write failure
                // rolls back the import cleanly and retries on next startup.
                let transaction = match conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                {
                    Ok(transaction) => transaction,
                    Err(err) => {
                        panic!("Unable to start immediate transaction on SQLite database! {err}")
                    }
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    ds.ensure_legacy_import_with_progress(
                        &transaction,
                        self.legacy_import_opts.db_path_override.as_deref(),
                        true,
                        self.legacy_import_opts.on_progress.as_ref(),
                    )
                }));
                match result {
                    Ok(Ok(_imported)) => {
                        match ds.insert_key_value(&transaction, "windows_python_recovery", "done") {
                            Ok(()) => {
                                if let Err(err) = transaction.commit() {
                                    error!("Failed to commit legacy import transaction: {err}");
                                }
                            }
                            Err(err) => {
                                error!(
                                    "Failed to mark windows_python_recovery done (rolling back legacy import): {err:?}"
                                );
                                drop(transaction);
                            }
                        }
                    }
                    failure => {
                        error!("Failed to do legacy import (rolling back)");
                        // The rollback also takes back the failure count, and
                        // without it every launch would try again.
                        let source = ds.get_key_value(&transaction, LEGACY_IMPORT_SOURCE_KEY);
                        let state = ds.get_key_value(&transaction, LEGACY_IMPORT_STATE_KEY);
                        drop(transaction);
                        let give_up = failure.is_err()
                            || state.as_deref().ok() == Some(LEGACY_IMPORT_STATE_FAILED);
                        if let Err(err) = record_failed_recovery(
                            &mut conn,
                            &ds,
                            source.ok().as_deref(),
                            state.ok().as_deref(),
                            give_up,
                        ) {
                            error!("Failed to record the failed legacy import: {err}");
                        }
                        if let Err(panic) = failure {
                            std::panic::resume_unwind(panic);
                        }
                    }
                }
            } else {
                // Run with autocommit active so the `in_progress` marker and
                // each event batch commit independently (keeping WAL size
                // bounded on multi-GB legacy DBs and allowing clean resume if
                // killed mid-import).
                if let Err(err) = ds.ensure_legacy_import_with_progress(
                    &conn,
                    self.legacy_import_opts.db_path_override.as_deref(),
                    self.legacy_import_opts.force,
                    self.legacy_import_opts.on_progress.as_ref(),
                ) {
                    error!("Failed to do legacy import: {:?}", err);
                }
            }
            // Rebuild caches after import so in-memory state matches disk.
            ds = DatastoreInstance::new(&conn, false).unwrap();
        }

        // Load persisted privacy filters before serving inserts. The engine
        // starts empty; without this, rules saved in a previous process (or
        // just brought over by the legacy import) sit unused until something
        // happens to send RefreshPrivacyFilter.
        self.load_privacy_engine(&ds, &conn);

        // BEGIN IMMEDIATE takes a reserved (write) lock. On a read-only
        // connection that is either SQLITE_READONLY (the worker retried
        // forever) or a no-op depending on SQLite version — Deferred is the
        // correct read-only behavior either way.
        let tx_behavior = if read_only || self.write_protected.load(Ordering::SeqCst) {
            TransactionBehavior::Deferred
        } else {
            TransactionBehavior::Immediate
        };

        // Start handling and respond to requests
        loop {
            if let DatastoreMethod::File(path) = &method {
                if damaged.swap(false, Ordering::AcqRel) {
                    if repair(&mut conn, path, &self.repairs, false) {
                        // Queries answered from a damaged index may have left
                        // wrong time spans in the bucket cache.
                        if let Err(e) = ds.reload_buckets(&conn) {
                            error!("Failed to reload buckets after the repair: {e:?}");
                        }
                    } else {
                        self.beyond_repair = true;
                    }
                }
            }
            // Monotonic: a wall-clock correction must not stretch the window.
            let last_commit_time = CommitInstant::now();
            let mut tx: Transaction = match conn.transaction_with_behavior(tx_behavior) {
                Ok(tx) => tx,
                Err(err) => {
                    error!("Unable to start transaction! {:?}", err);
                    // Wait 1s before retrying
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                    continue;
                }
            };
            // Snapshot BEFORE the request loop. SetKeyValue/DeleteKeyValue
            // reload the engine from the still-open transaction so a later
            // insert in the same batch is filtered. If commit fails we restore
            // this snapshot — not "keep current" (that is the rolled-back
            // view) and not a durable re-query (a read error would leave the
            // uncommitted engine in place: fail-open after a rolled-back delete).
            let privacy_engine_at_tx_start = self.privacy_engine.clone();
            let dropped_heartbeat_at_tx_start = self.dropped_heartbeat.clone();
            let last_heartbeat_at_tx_start = self.last_heartbeat.clone();
            tx.set_drop_behavior(DropBehavior::Commit);

            self.uncommitted_events = 0;
            self.commit = false;
            // Commands that force a commit are acknowledged only after it
            // succeeds. Other commands can return before the batch commits.
            let mut deferred_ack = None;
            // Kept writes are retried after the commit interval also when no
            // request arrives.
            let mut batch_open = !self.unsaved.is_empty();
            // After a failed commit the kept writes go in first, ahead of
            // anything newer.
            let mut replayed = !self.commit_failing;
            // To tell whether this commit shows if writing works: an empty one
            // succeeds on a full disk, and fails after reading a damaged page.
            let changes_at_start = total_changes(&tx);
            // Why this transaction cannot be committed any more.
            let mut aborted: Option<String> = None;
            loop {
                // Once the batch holds a request, wait no longer than the
                // commit interval: with no further request the worker would
                // otherwise sit on acknowledged writes indefinitely.
                let polled = if batch_open {
                    self.responder
                        .poll_timeout(COMMIT_INTERVAL.saturating_sub(last_commit_time.elapsed()))
                } else {
                    self.responder.poll().map(Some)
                };
                let (request, response_sender) = match polled {
                    Ok(Some((req, res_sender))) => (req, res_sender),
                    Ok(None) => break,
                    Err(err) => {
                        // All references to responder is gone, quit
                        error!("DB worker quitting, error: {err:?}");
                        self.quit = true;
                        break;
                    }
                };
                batch_open = true;
                let writes = request.is_write();
                if writes && !replayed {
                    replayed = true;
                    if let Err(err) = self.write_unsaved(&mut ds, &tx) {
                        // Not handled below, but it still ends the worker.
                        self.quit |= matches!(request, Command::Close());
                        deferred_ack = Some((response_sender, commit_error(&err)));
                        aborted = Some(err);
                        break;
                    }
                }
                let retry_copy = if self.commit_failing {
                    None
                } else {
                    request.copy_for_retry()
                };
                let response = self.handle_request(request, &mut ds, &tx);
                // Some errors, a full disk among them, make SQLite roll back the
                // whole transaction. What followed would be committed one
                // statement at a time, and written a second time from `unsaved`.
                if writes && tx.is_autocommit() {
                    aborted = Some(match &response {
                        Err(err) => format!("{err:?}"),
                        Ok(_) => "the transaction was rolled back".to_string(),
                    });
                    deferred_ack = Some((response_sender, response));
                    break;
                }
                // Without a copy to write again, `Ok` has to wait for the commit.
                let uncopied = writes && retry_copy.is_none() && response.is_ok();
                if self.commit
                    || self.quit
                    || uncopied
                    || (writes
                        && (self.commit_failing
                            || self.uncommitted_events > MAX_UNCOMMITTED_EVENTS))
                {
                    deferred_ack = Some((response_sender, response));
                    break;
                }
                if response.is_ok() {
                    self.unsaved.extend(retry_copy);
                }
                response_sender.respond(response);

                // A reader's transaction pins a WAL snapshot from its first
                // read; holding it across requests would hide the writer's
                // commits for up to the batch window. One transaction per
                // request keeps every read current.
                if self.reader {
                    break;
                }
                // Once a read hits a damaged page, SQLite refuses to write or
                // commit in that transaction. Don't let one failed read take
                // back events that were already acknowledged.
                if self.beyond_repair {
                    break;
                }

                let commit_interval_passed: bool = last_commit_time.elapsed() > COMMIT_INTERVAL;
                if self.commit
                    || commit_interval_passed
                    || self.uncommitted_events > MAX_UNCOMMITTED_EVENTS
                    || self.quit
                    || damaged.load(Ordering::Acquire)
                {
                    break;
                };
            }
            if !replayed && aborted.is_none() {
                aborted = self.write_unsaved(&mut ds, &tx).err();
            }
            debug!(
                "Committing DB! Force commit {}, {} uncommitted events",
                self.commit, self.uncommitted_events
            );
            let wrote = total_changes(&tx) > changes_at_start;
            let had_writes = wrote || aborted.is_some() || !self.unsaved.is_empty();
            let committed = match aborted {
                Some(reason) => {
                    // Fails if SQLite already rolled back, which is fine.
                    let _ = tx.rollback();
                    Err(reason)
                }
                None => {
                    // By default a failed COMMIT is tried once more on drop. If
                    // that worked, the kept writes would be written twice.
                    tx.set_drop_behavior(DropBehavior::Rollback);
                    tx.commit().map_err(|err| err.to_string())
                }
            };
            match committed {
                Ok(()) => {
                    if wrote && self.commit_failing {
                        info!(
                            "Writing to the database works again, {} kept writes saved",
                            self.unsaved.len()
                        );
                        self.set_commit_failing(false);
                        if !self.unsaved.is_empty() {
                            // They were missing from reads until now.
                            self.repairs.fetch_add(1, Ordering::Release);
                        }
                    }
                    if !self.commit_failing {
                        self.unsaved.clear();
                    }
                    // Before acking Close: the caller may exit right after.
                    if self.quit && !read_only {
                        checkpoint_wal(&conn);
                    }
                    if let Some((sender, response)) = deferred_ack.take() {
                        sender.respond(response);
                    }
                }
                Err(err) => {
                    if !had_writes {
                        warn!("Failed to end a transaction without writes: {err}");
                    } else if !self.commit_failing {
                        error!(
                            "Failed to commit datastore transaction: {err}. Writes are refused \
                             until a commit succeeds, and {} already answered will be written \
                             again then",
                            self.unsaved.len()
                        );
                    } else {
                        debug!("Still failing to commit datastore transaction: {err}");
                    }
                    if had_writes {
                        self.set_commit_failing(true);
                    }
                    if self.quit && !self.unsaved.is_empty() {
                        error!(
                            "Shutting down with {} writes that could not be saved",
                            self.unsaved.len()
                        );
                    }
                    // Restore the pre-transaction engine. Reloading from the durable
                    // connection is not enough: if that read fails, keep-on-error would
                    // preserve the uncommitted engine (empty after a rolled-back delete).
                    self.privacy_engine = privacy_engine_at_tx_start;
                    // Writing the kept heartbeats again marks the same gaps again.
                    self.dropped_heartbeat = dropped_heartbeat_at_tx_start;
                    // Not re-read: after the clock went back, the event being
                    // extended is not the latest one in the bucket.
                    self.last_heartbeat = last_heartbeat_at_tx_start;
                    resync_after_failed_commit(&mut ds, &conn);
                    if let Some((sender, response)) = deferred_ack.take() {
                        sender.respond(match response {
                            // Refused before the commit, and for another reason.
                            Err(e) if !matches!(e, DatastoreError::InternalError(_)) => Err(e),
                            _ => commit_error(&err),
                        });
                    }
                }
            }
            if self.quit {
                break;
            };
        }
        info!("DB Worker thread finished");
    }

    fn set_commit_failing(&mut self, failing: bool) {
        self.commit_failing = failing;
        self.writes_failing.store(failing, Ordering::Release);
    }

    /// Write the requests again that were answered before a commit that failed.
    fn write_unsaved(
        &mut self,
        ds: &mut DatastoreInstance,
        tx: &Transaction,
    ) -> Result<(), String> {
        let unsaved = std::mem::take(&mut self.unsaved);
        let mut result = Ok(());
        for command in unsaved.iter().filter_map(Command::copy_for_retry) {
            match self.handle_request(command, ds, tx) {
                // Storage still fails: try all of them again later.
                Err(err @ DatastoreError::InternalError(_)) => result = Err(format!("{err:?}")),
                // Would fail every time, and must not hold back all writes.
                Err(err) if !tx.is_autocommit() => warn!("Could not write an event again: {err:?}"),
                Ok(_) if !tx.is_autocommit() => {}
                _ => result = Err("the transaction was rolled back".to_string()),
            }
            if result.is_err() {
                break;
            }
        }
        self.unsaved = unsaved;
        result
    }

    fn set_key_value(
        &mut self,
        ds: &mut DatastoreInstance,
        tx: &Transaction,
        key: &str,
        data: &str,
    ) -> Result<Response, DatastoreError> {
        ds.insert_key_value(tx, key, data)?;
        if key == PRIVACY_FILTERS_KEY {
            self.reload_privacy_engine(ds, tx);
        }
        Ok(Response::Empty())
    }

    fn handle_request(
        &mut self,
        request: Command,
        ds: &mut DatastoreInstance,
        tx: &Transaction,
    ) -> Result<Response, DatastoreError> {
        if self.reader {
            // The writer may have created, deleted or renamed buckets since
            // the cache was loaded: before any read that depends on the
            // bucket list, compare a one-row signature of the buckets table
            // and reload when it differs. Cheap compared to the read itself.
            let depends_on_buckets =
                matches!(request, Command::GetBuckets()) || request.read_bucket_id().is_some();
            if depends_on_buckets && ds.buckets_changed(tx).unwrap_or(true) {
                if let Err(e) = ds.reload_buckets(tx) {
                    warn!("Reader failed to reload bucket list: {e:?}");
                }
            }
        }
        match request {
            Command::ReloadBuckets() => match ds.reload_buckets(tx) {
                Ok(()) => Ok(Response::Empty()),
                Err(e) => Err(e),
            },
            Command::Export(bucket_id, start, end, mut file) => {
                let mut writer = BufWriter::new(&mut file);
                let name = ds.write_export(tx, bucket_id.as_deref(), start, end, &mut writer)?;
                writer.flush().map_err(|err| {
                    DatastoreError::InternalError(format!("Failed to flush export: {err}"))
                })?;
                drop(writer);
                Ok(Response::Export(file, name))
            }
            Command::ExportCsv(bucket_id, start, end, limit, mut file) => {
                let mut writer = BufWriter::new(&mut file);
                ds.write_events_csv(tx, &bucket_id, start, end, limit, &mut writer)?;
                writer.flush().map_err(|err| {
                    DatastoreError::InternalError(format!("Failed to flush CSV export: {err}"))
                })?;
                drop(writer);
                Ok(Response::ExportCsv(file))
            }
            Command::CreateBucket(mut bucket) => {
                // Attached events (import) must use the same privacy gate as
                // InsertEvents, or a new-bucket import stores data the rules
                // would drop or redact.
                if let Some(events) = bucket.events.take() {
                    let filtered = self
                        .privacy_engine
                        .filter_events(&bucket.id, events.take_inner());
                    if !filtered.is_empty() {
                        bucket.events = Some(TryVec::new(filtered));
                    }
                }
                match ds.create_bucket(tx, bucket) {
                    Ok(_) => {
                        self.commit = true;
                        Ok(Response::Empty())
                    }
                    Err(e) => Err(e),
                }
            }
            Command::CreateBucketWithEvents(bucket, events) => {
                if ds.bucket_exists(tx, &bucket.id)? {
                    return Ok(Response::CreateBucketConflict(bucket, events));
                }
                let filtered = if events.is_empty() {
                    events
                } else {
                    self.privacy_engine.filter_events(&bucket.id, events)
                };
                match ds.create_bucket_with_events(tx, bucket, filtered) {
                    Ok(_) => {
                        self.commit = true;
                        Ok(Response::Empty())
                    }
                    Err(e) => Err(e),
                }
            }
            Command::DeleteBucket(bucketname) => {
                // A bucket re-created under this id must not merge into the
                // deleted bucket's cached last event.
                self.last_heartbeat.remove(&bucketname);
                match ds.delete_bucket(tx, &bucketname) {
                    Ok(_) => {
                        self.commit = true;
                        Ok(Response::Empty())
                    }
                    Err(e) => Err(e),
                }
            }
            Command::GetBucket(bucketname) => match ds.get_bucket(&bucketname) {
                Ok(b) => Ok(Response::Bucket(b)),
                Err(e) => Err(e),
            },
            Command::GetBuckets() => Ok(Response::BucketMap(ds.get_buckets())),
            Command::InsertEvents(bucketname, events, commit) => {
                let filtered = self.privacy_engine.filter_events(&bucketname, events);
                if filtered.is_empty() {
                    return Ok(Response::EventList(vec![]));
                }
                match ds.insert_events(tx, &bucketname, filtered) {
                    Ok(events) => {
                        self.uncommitted_events += events.len();
                        self.last_heartbeat.insert(bucketname.to_string(), None); // invalidate last_heartbeat cache

                        // Manual timer changes must be durable before the UI confirms them.
                        self.commit |=
                            commit || ds.get_bucket(&bucketname)?._type == STOPWATCH_BUCKET_TYPE;
                        Ok(Response::EventList(events))
                    }
                    Err(e) => Err(e),
                }
            }
            Command::FilterEvents(bucketname, events) => Ok(Response::FilteredEvents(
                events
                    .into_iter()
                    .map(|e| self.privacy_engine.filter_event(&bucketname, e))
                    .collect(),
            )),
            Command::Heartbeat(bucketname, event, pulsetime, commit) => {
                self.commit |= commit;
                // Apply privacy filter to heartbeat
                let filtered = match self.privacy_engine.filter_event(&bucketname, event.clone()) {
                    Some(event) => event,
                    None => {
                        // Heartbeat dropped by filter — return last cached event so the
                        // watcher's heartbeat-merge state machine continues correctly.
                        // Fall back to the incoming event itself if no prior event is cached
                        // (avoids returning a zero-timestamp default Event).
                        let last = self
                            .last_heartbeat
                            .get(&bucketname)
                            .and_then(|e| e.clone())
                            .unwrap_or(event);
                        self.dropped_heartbeat.insert(bucketname);
                        return Ok(Response::Event(last));
                    }
                };
                let pulsetime = if self.dropped_heartbeat.contains(&bucketname) {
                    f64::NEG_INFINITY // never merges
                } else {
                    pulsetime
                };
                let result = if self.failed_heartbeat.remove(&bucketname) {
                    // Start a new event without reading the last one, or this
                    // watcher would never record anything again.
                    ds.insert_events(tx, &bucketname, vec![filtered])
                        .map(|mut events| {
                            let event = events.pop().unwrap();
                            self.last_heartbeat
                                .insert(bucketname.clone(), Some(event.clone()));
                            event
                        })
                } else {
                    ds.heartbeat(
                        tx,
                        &bucketname,
                        filtered,
                        pulsetime,
                        &mut self.last_heartbeat,
                    )
                };
                match result {
                    Ok(e) => {
                        self.dropped_heartbeat.remove(&bucketname);
                        self.uncommitted_events += 1;
                        self.commit |= ds.get_bucket(&bucketname)?._type == STOPWATCH_BUCKET_TYPE;
                        Ok(Response::Event(e))
                    }
                    Err(e) => {
                        if self.beyond_repair && matches!(e, DatastoreError::InternalError(_)) {
                            self.failed_heartbeat.insert(bucketname);
                        }
                        Err(e)
                    }
                }
            }
            Command::GetEvent(bucketname, event_id) => {
                match ds.get_event(tx, &bucketname, event_id) {
                    Ok(el) => Ok(Response::Event(el)),
                    Err(e) => Err(e),
                }
            }
            Command::GetEvents(bucketname, starttime_opt, endtime_opt, limit_opt, unclipped) => {
                let result = if unclipped {
                    ds.get_events_unclipped(tx, &bucketname, starttime_opt, endtime_opt, limit_opt)
                } else {
                    ds.get_events(tx, &bucketname, starttime_opt, endtime_opt, limit_opt)
                };
                match result {
                    Ok(el) => Ok(Response::EventList(el)),
                    Err(e) => Err(e),
                }
            }
            Command::GetEventCount(bucketname, starttime_opt, endtime_opt) => {
                match ds.get_event_count(tx, &bucketname, starttime_opt, endtime_opt) {
                    Ok(n) => Ok(Response::Count(n)),
                    Err(e) => Err(e),
                }
            }
            Command::DeleteEventsById(bucketname, event_ids, commit) => {
                self.commit |= commit;
                // The cached last event may be one of the deleted events; a
                // heartbeat merging into it would update a missing row. Drop
                // it even if the delete fails partway.
                self.last_heartbeat.remove(&bucketname);
                match ds.delete_events_by_id(tx, &bucketname, event_ids) {
                    Ok(()) => {
                        self.commit |= ds.get_bucket(&bucketname)?._type == STOPWATCH_BUCKET_TYPE;
                        Ok(Response::Empty())
                    }
                    Err(e) => Err(e),
                }
            }
            Command::ForceCommit() => {
                self.commit = true;
                Ok(Response::Empty())
            }
            Command::GetKeyValues(pattern) => match ds.get_key_values(tx, pattern.as_str()) {
                Ok(result) => Ok(Response::KeyValues(result)),
                Err(e) => Err(e),
            },
            Command::SetKeyValue(key, data) => {
                self.set_key_value(ds, tx, &key, &data)?;
                self.commit = true;
                Ok(Response::Empty())
            }
            Command::SetKeyValueAndCommit(key, data) => {
                self.set_key_value(ds, tx, &key, &data)?;
                self.commit = true;
                Ok(Response::Empty())
            }
            Command::SetJsonFieldAndCommit(key, field, value) => {
                // Read inside the worker's transaction: a caller-side snapshot
                // could overwrite settings changed by an intervening request.
                let existing = match ds.get_key_value(tx, &key) {
                    Ok(data) => serde_json::from_str(&data).unwrap_or(serde_json::Value::Null),
                    Err(DatastoreError::NoSuchKey(_)) => serde_json::Value::Null,
                    Err(err) => return Err(err),
                };
                let mut object = match existing {
                    serde_json::Value::Object(object) => object,
                    _ => Default::default(),
                };
                object.insert(field, value);
                self.set_key_value(ds, tx, &key, &serde_json::Value::Object(object).to_string())?;
                self.commit = true;
                Ok(Response::Empty())
            }
            Command::GetKeyValue(key) => match ds.get_key_value(tx, &key) {
                Ok(result) => Ok(Response::KeyValue(result)),
                Err(e) => Err(e),
            },
            Command::DeleteKeyValue(key) => match ds.delete_key_value(tx, &key) {
                Ok(()) => {
                    if key == PRIVACY_FILTERS_KEY {
                        self.reload_privacy_engine(ds, tx);
                    }
                    self.commit = true;
                    Ok(Response::Empty())
                }
                Err(e) => Err(e),
            },
            Command::RefreshPrivacyFilter() => {
                self.reload_privacy_engine(ds, tx);
                Ok(Response::Empty())
            }
            Command::RenameBucket(old_id, new_id) => {
                self.last_heartbeat.remove(&old_id);
                self.last_heartbeat.remove(&new_id);
                match ds.rename_bucket(tx, &old_id, &new_id) {
                    Ok(()) => {
                        if self.dropped_heartbeat.remove(&old_id) {
                            self.dropped_heartbeat.insert(new_id);
                        }
                        self.commit = true;
                        Ok(Response::Empty())
                    }
                    Err(e) => Err(e),
                }
            }
            Command::MigrateHostname(new_hostname) => {
                match ds.migrate_hostname(tx, &new_hostname) {
                    Ok(count) => {
                        if count > 0 {
                            self.commit = true;
                        }
                        Ok(Response::Count(count as i64))
                    }
                    Err(e) => Err(e),
                }
            }
            Command::MigrateTestBucketNames() => {
                // Renames buckets and moves events between them, possibly
                // partway before an error.
                self.last_heartbeat.clear();
                let new_ids: Vec<String> = self
                    .dropped_heartbeat
                    .iter()
                    .filter(|id| id.starts_with(OLD_ANDROID_PREFIX))
                    .map(|id| id.replacen(OLD_ANDROID_PREFIX, NEW_ANDROID_PREFIX, 1))
                    .collect();
                self.dropped_heartbeat.extend(new_ids);
                match ds.migrate_test_bucket_names(tx) {
                    Ok(count) => {
                        if count > 0 {
                            self.commit = true;
                        }
                        Ok(Response::Count(count as i64))
                    }
                    Err(e) => Err(e),
                }
            }
            Command::Close() => {
                self.quit = true;
                Ok(Response::Empty())
            }
        }
    }
}

impl Datastore {
    pub fn new(dbpath: String, legacy_import: bool) -> Self {
        Datastore::new_with_legacy_import_opts(
            dbpath,
            LegacyImportOptions {
                enabled: legacy_import,
                ..Default::default()
            },
        )
    }

    /// Like [`Datastore::new`], for a file that is only a copy of another
    /// database. If it is damaged it must be written anew: what is left of it
    /// would pass for the whole, and nobody would fill the gaps.
    pub fn new_without_salvage(dbpath: String) -> Self {
        Datastore::_new_with(
            DatastoreMethod::File(dbpath),
            LegacyImportOptions::default(),
            false,
        )
    }

    /// Like [`Datastore::new`], but with full control over the legacy
    /// import behavior (forcing it, overriding the lookup path). Used by
    /// `aw-server --import-legacy` / `--legacy-dbpath`.
    pub fn new_with_legacy_import_opts(
        dbpath: String,
        legacy_import_opts: LegacyImportOptions,
    ) -> Self {
        let method = DatastoreMethod::File(dbpath);
        Datastore::_new_internal(method, legacy_import_opts)
    }

    /// Open an existing database without writing to it.
    ///
    /// Uses `file:…?mode=ro&immutable=1`, never runs migrations, never sets
    /// `journal_mode`/`synchronous`. Returns `OldDbVersion` when
    /// `user_version` is outside
    /// `MIN_READ_COMPAT_DB_VERSION..=NEWEST_DB_VERSION` so a caller can skip
    /// that peer (ActivityWatch/aw-server-rust#693). Older versions in that
    /// range differ only in indexes, which queries adapt to.
    ///
    /// `immutable=1` means SQLite will not look at a peer's `-wal`/`-shm`.
    /// Committed-but-not-yet-checkpointed frames in that WAL are therefore
    /// invisible. aw-sync checkpoints on clean close, so the steady-state
    /// file is self-contained; this only bites mid-push. A stale-but-
    /// consistent snapshot is strictly better than a torn one, and dropping
    /// `immutable` would reintroduce `-shm` files in a foreign directory.
    pub fn open_read_only(dbpath: String) -> Result<Self, DatastoreError> {
        let version = probe_user_version(&dbpath)?;
        let supported = crate::MIN_READ_COMPAT_DB_VERSION..=crate::NEWEST_DB_VERSION;
        if !supported.contains(&version) {
            return Err(DatastoreError::OldDbVersion(format!(
                "Tried to open a database with an incompatible database version! \
                 Database has version {version} while the supported versions are {}..={}",
                crate::MIN_READ_COMPAT_DB_VERSION,
                crate::NEWEST_DB_VERSION
            )));
        }
        Ok(Datastore::_new_internal(
            DatastoreMethod::FileReadOnly(dbpath),
            LegacyImportOptions::default(),
        ))
    }

    /// Open a second, read-only handle on a database this process is also
    /// writing to, for serving reads (queries) without queueing behind the
    /// writer's worker. Unlike [`Datastore::open_read_only`] it shares the
    /// WAL, so it sees every committed transaction; the writer batches
    /// commits (15 s / 100 events), so call [`Datastore::force_commit`] on
    /// the writer first when the newest events matter. Buckets created after
    /// opening are picked up on a cache miss or via
    /// [`Datastore::reload_buckets`].
    ///
    /// The writer must have finished initializing (migrations, legacy import)
    /// before this is called, e.g. by awaiting any request on it.
    pub fn open_reader(dbpath: String) -> Result<Self, DatastoreError> {
        // Not `probe_user_version`: that opens `immutable`, which ignores the
        // WAL, and right after a migration the new version is only in the WAL.
        let conn = open_reader_connection(&dbpath).map_err(|e| {
            DatastoreError::InternalError(format!("reader open failed for {dbpath}: {e}"))
        })?;
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|e| {
                DatastoreError::InternalError(format!("user_version read failed for {dbpath}: {e}"))
            })?;
        // In rollback-journal mode a reader's shared lock blocks the writer's
        // commit; only share the file when it is in WAL mode.
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(|e| {
                DatastoreError::InternalError(format!("journal_mode read failed for {dbpath}: {e}"))
            })?;
        drop(conn);
        if journal_mode != "wal" {
            return Err(DatastoreError::InternalError(format!(
                "Reader requires WAL mode, database is in journal_mode={journal_mode}"
            )));
        }
        if version != crate::NEWEST_DB_VERSION {
            return Err(DatastoreError::OldDbVersion(format!(
                "Reader expects a fully migrated database (version {}), found version {version}",
                crate::NEWEST_DB_VERSION
            )));
        }
        Ok(Datastore::_new_internal(
            DatastoreMethod::FileReader(dbpath),
            LegacyImportOptions::default(),
        ))
    }

    pub fn new_in_memory(legacy_import: bool) -> Self {
        let method = DatastoreMethod::Memory();
        Datastore::_new_internal(
            method,
            LegacyImportOptions {
                enabled: legacy_import,
                ..Default::default()
            },
        )
    }

    /// Create an encrypted datastore using SQLCipher.
    ///
    /// Requires the `encryption` or `encryption-vendored` feature flag.
    /// Build with: `cargo build --no-default-features --features encryption`
    #[cfg(any(feature = "encryption", feature = "encryption-vendored"))]
    pub fn new_encrypted(dbpath: String, key: String, legacy_import: bool) -> Self {
        Datastore::new_encrypted_with_legacy_import_opts(
            dbpath,
            key,
            LegacyImportOptions {
                enabled: legacy_import,
                ..Default::default()
            },
        )
    }

    /// Like [`Datastore::new_encrypted`], but with full control over the
    /// legacy import behavior. See [`Datastore::new_with_legacy_import_opts`].
    #[cfg(any(feature = "encryption", feature = "encryption-vendored"))]
    pub fn new_encrypted_with_legacy_import_opts(
        dbpath: String,
        key: String,
        legacy_import_opts: LegacyImportOptions,
    ) -> Self {
        let method = DatastoreMethod::FileEncrypted(dbpath, zeroize::Zeroizing::new(key));
        Datastore::_new_internal(method, legacy_import_opts)
    }

    fn _new_internal(method: DatastoreMethod, legacy_import_opts: LegacyImportOptions) -> Self {
        Datastore::_new_with(method, legacy_import_opts, true)
    }

    fn _new_with(
        method: DatastoreMethod,
        legacy_import_opts: LegacyImportOptions,
        salvage: bool,
    ) -> Self {
        let (requester, responder) =
            request_channel::channel::<Command, Result<Response, DatastoreError>>();
        let repairs = Arc::new(AtomicU64::new(0));
        let worker_repairs = repairs.clone();
        let write_protected = Arc::new(AtomicBool::new(false));
        let worker_flag = write_protected.clone();
        let writes_failing = Arc::new(AtomicBool::new(false));
        let worker_writes_failing = writes_failing.clone();
        let _thread = thread::spawn(move || {
            let mut di = DatastoreWorker::new(responder, legacy_import_opts, worker_flag);
            di.repairs = worker_repairs;
            di.writes_failing = worker_writes_failing;
            di.salvage = salvage;
            di.work_loop(method);
        });
        Datastore {
            requester,
            write_protected,
            repairs,
            writes_failing,
        }
    }

    /// How often events came back since this datastore was opened without a
    /// new write: its file was repaired, or writes held back by a failed commit
    /// were saved. Anything read before may lack them.
    pub fn repairs(&self) -> u64 {
        self.repairs.load(Ordering::Acquire)
    }

    /// Whether the last commit failed, as on a full disk. Until one succeeds,
    /// new events are refused.
    pub fn writes_failing(&self) -> bool {
        self.writes_failing.load(Ordering::Acquire)
    }

    /// Send a command to the worker thread and wait for its response.
    ///
    /// Fails with `InternalError` instead of panicking when the worker thread
    /// is gone (e.g. it panicked on an earlier request), so callers such as
    /// HTTP endpoints can degrade to a 5xx response instead of crashing the
    /// request.
    fn request(&self, cmd: Command) -> Result<Response, DatastoreError> {
        let receiver = self.requester.request(cmd).map_err(|e| {
            DatastoreError::InternalError(format!(
                "Failed to send request, datastore worker is gone: {e:?}"
            ))
        })?;
        receiver.collect().map_err(|e| {
            DatastoreError::InternalError(format!(
                "Failed to receive response, datastore worker died while handling request: {e:?}"
            ))
        })?
    }

    /// Wait until the worker has opened the database (migrations and legacy
    /// import included). Returns `false` if it died doing so, which leaves a
    /// datastore that fails every request. A worker that answers with an error
    /// is alive.
    pub fn wait_until_open(&self) -> bool {
        self.requester
            .request(Command::GetBuckets())
            .is_ok_and(|receiver| receiver.collect().is_ok())
    }

    /// True when SQLite could only open the database read-only (a write-protected
    /// file or mount), so every write fails while reads still work. Meaningful
    /// once [`Datastore::wait_until_open`] has returned.
    pub fn is_write_protected(&self) -> bool {
        self.write_protected.load(Ordering::SeqCst)
    }

    pub fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        let cmd = Command::CreateBucket(bucket.clone());
        _unwrap_empty_response(self.request(cmd)?)
    }

    /// Create a bucket with attached events without cloning them.
    /// Returns `Ok(None)` if the bucket was created, or `Ok(Some((bucket, events)))`
    /// with the untouched inputs if the bucket already exists.
    pub fn create_bucket_with_events(
        &self,
        bucket: Bucket,
        events: Vec<Event>,
    ) -> Result<Option<(Bucket, Vec<Event>)>, DatastoreError> {
        let cmd = Command::CreateBucketWithEvents(bucket, events);
        match self.request(cmd)? {
            Response::Empty() => Ok(None),
            Response::CreateBucketConflict(bucket, events) => Ok(Some((bucket, events))),
            e => Err(DatastoreError::InternalError(format!(
                "Invalid response: {e:?}"
            ))),
        }
    }

    pub fn delete_bucket(&self, bucket_id: &str) -> Result<(), DatastoreError> {
        let cmd = Command::DeleteBucket(bucket_id.to_string());
        _unwrap_empty_response(self.request(cmd)?)
    }

    pub fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        let cmd = Command::GetBucket(bucket_id.to_string());
        match self.request(cmd)? {
            Response::Bucket(b) => Ok(b),
            _ => panic!("Invalid response"),
        }
    }

    pub fn get_buckets(&self) -> Result<HashMap<String, Bucket>, DatastoreError> {
        let cmd = Command::GetBuckets();
        match self.request(cmd)? {
            Response::BucketMap(bm) => Ok(bm),
            e => Err(DatastoreError::InternalError(format!(
                "Invalid response: {e:?}"
            ))),
        }
    }

    /// Write a consistent export to an empty temporary file. The file is
    /// returned only after serialization and flushing succeed. Event rows are
    /// serialized individually, including this worker's uncommitted writes.
    /// `start`/`end` limit the events to those overlapping that range, cut to it.
    pub fn export_to_file(
        &self,
        bucket_id: Option<&str>,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        file: File,
    ) -> Result<(File, Option<String>), DatastoreError> {
        match self.request(Command::Export(
            bucket_id.map(str::to_owned),
            start,
            end,
            file,
        ))? {
            Response::Export(file, name) => Ok((file, name)),
            _ => panic!("Invalid response"),
        }
    }

    /// Stream one bucket's events as CSV into `file`, one SQL row at a time.
    ///
    /// Same snapshot rules as [`Datastore::export_to_file`]: the worker writes
    /// including uncommitted events, and the file is returned only after
    /// serialization and flush succeed.
    pub fn export_csv_to_file(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
        file: File,
    ) -> Result<File, DatastoreError> {
        match self.request(Command::ExportCsv(
            bucket_id.to_owned(),
            start,
            end,
            limit,
            file,
        ))? {
            Response::ExportCsv(file) => Ok(file),
            _ => panic!("Invalid response"),
        }
    }

    pub fn insert_events(
        &self,
        bucket_id: &str,
        events: &[Event],
    ) -> Result<Vec<Event>, DatastoreError> {
        self.insert_events_with_commit(bucket_id, events, false)
    }

    /// Like [`Self::insert_events`], optionally awaiting this write's own commit.
    /// With `commit`, a failed commit is returned here. An insert/force_commit
    /// pair cannot report it: an insert of more than 100 events commits in its
    /// own batch, so the force_commit that follows commits an empty transaction.
    pub fn insert_events_with_commit(
        &self,
        bucket_id: &str,
        events: &[Event],
        commit: bool,
    ) -> Result<Vec<Event>, DatastoreError> {
        let cmd = Command::InsertEvents(bucket_id.to_string(), events.to_vec(), commit);
        match self.request(cmd)? {
            Response::EventList(events) => Ok(events),
            _ => panic!("Invalid response"),
        }
    }

    /// Preview what the privacy filter would store for each event (`None` = dropped),
    /// without inserting anything. Lets callers compare an incoming event against stored
    /// (already filtered) events while the rules still run exactly once, on insert.
    pub fn filter_events(
        &self,
        bucket_id: &str,
        events: &[Event],
    ) -> Result<Vec<Option<Event>>, DatastoreError> {
        let cmd = Command::FilterEvents(bucket_id.to_string(), events.to_vec());
        match self.request(cmd)? {
            Response::FilteredEvents(events) => Ok(events),
            _ => panic!("Invalid response"),
        }
    }

    pub fn heartbeat(
        &self,
        bucket_id: &str,
        heartbeat: Event,
        pulsetime: f64,
    ) -> Result<Event, DatastoreError> {
        self.heartbeat_with_commit(bucket_id, heartbeat, pulsetime, false)
    }

    /// Like [`Self::heartbeat`], optionally awaiting this write's own commit.
    pub fn heartbeat_with_commit(
        &self,
        bucket_id: &str,
        heartbeat: Event,
        pulsetime: f64,
        commit: bool,
    ) -> Result<Event, DatastoreError> {
        let cmd = Command::Heartbeat(bucket_id.to_string(), heartbeat, pulsetime, commit);
        match self.request(cmd)? {
            Response::Event(e) => Ok(e),
            _ => panic!("Invalid response"),
        }
    }

    pub fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, DatastoreError> {
        let cmd = Command::GetEvent(bucket_id.to_string(), event_id);
        match self.request(cmd)? {
            Response::Event(el) => Ok(el),
            _ => panic!("Invalid response"),
        }
    }

    pub fn get_events(
        &self,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
        limit_opt: Option<u64>,
    ) -> Result<Vec<Event>, DatastoreError> {
        let cmd = Command::GetEvents(
            bucket_id.to_string(),
            starttime_opt,
            endtime_opt,
            limit_opt,
            false,
        );
        match self.request(cmd)? {
            Response::EventList(el) => Ok(el),
            _ => panic!("Invalid response"),
        }
    }

    pub fn get_events_unclipped(
        &self,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
        limit_opt: Option<u64>,
    ) -> Result<Vec<Event>, DatastoreError> {
        let cmd = Command::GetEvents(
            bucket_id.to_string(),
            starttime_opt,
            endtime_opt,
            limit_opt,
            true,
        );
        match self.request(cmd)? {
            Response::EventList(el) => Ok(el),
            _ => panic!("Invalid response"),
        }
    }

    pub fn get_event_count(
        &self,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
    ) -> Result<i64, DatastoreError> {
        let cmd = Command::GetEventCount(bucket_id.to_string(), starttime_opt, endtime_opt);
        match self.request(cmd)? {
            Response::Count(n) => Ok(n),
            _ => panic!("Invalid response"),
        }
    }

    pub fn delete_events_by_id(
        &self,
        bucket_id: &str,
        event_ids: Vec<i64>,
    ) -> Result<(), DatastoreError> {
        self.delete_events_by_id_with_commit(bucket_id, event_ids, false)
    }

    /// Like [`Self::delete_events_by_id`], optionally awaiting this write's own commit.
    pub fn delete_events_by_id_with_commit(
        &self,
        bucket_id: &str,
        event_ids: Vec<i64>,
        commit: bool,
    ) -> Result<(), DatastoreError> {
        let cmd = Command::DeleteEventsById(bucket_id.to_string(), event_ids, commit);
        _unwrap_empty_response(self.request(cmd)?)
    }

    /// Re-read the bucket list (see [`Datastore::open_reader`]).
    pub fn reload_buckets(&self) -> Result<(), DatastoreError> {
        _unwrap_empty_response(self.request(Command::ReloadBuckets())?)
    }

    pub fn force_commit(&self) -> Result<(), DatastoreError> {
        let cmd = Command::ForceCommit();
        _unwrap_empty_response(self.request(cmd)?)
    }

    pub fn get_key_values(&self, pattern: &str) -> Result<HashMap<String, String>, DatastoreError> {
        let cmd = Command::GetKeyValues(pattern.to_string());
        match self.request(cmd)? {
            Response::KeyValues(value) => Ok(value),
            _ => panic!("Invalid response"),
        }
    }

    pub fn get_key_value(&self, key: &str) -> Result<String, DatastoreError> {
        let cmd = Command::GetKeyValue(key.to_string());
        match self.request(cmd)? {
            Response::KeyValue(kv) => Ok(kv),
            _ => panic!("Invalid response"),
        }
    }

    pub fn set_key_value(&self, key: &str, data: &str) -> Result<(), DatastoreError> {
        let cmd = Command::SetKeyValue(key.to_string(), data.to_string());
        _unwrap_empty_response(self.request(cmd)?)
    }

    /// Writes a setting and acknowledges only after its transaction commits.
    /// Unlike a separate set/force_commit pair, no batch commit can intervene.
    pub fn set_key_value_and_commit(&self, key: &str, data: &str) -> Result<(), DatastoreError> {
        let cmd = Command::SetKeyValueAndCommit(key.to_string(), data.to_string());
        _unwrap_empty_response(self.request(cmd)?)
    }

    /// Replaces one top-level JSON object field and commits before success.
    ///
    /// The read and write run as one worker request, preserving other fields
    /// from earlier requests (including uncommitted writes in this batch).
    /// Missing keys, malformed JSON and non-object JSON start as an empty
    /// object. Database read/write/commit errors are returned to the caller.
    /// `field` is a literal key, not a dotted path or JSON Pointer.
    /// A later whole-value replacement can still overwrite this update.
    pub fn set_json_field_and_commit(
        &self,
        key: &str,
        field: &str,
        value: serde_json::Value,
    ) -> Result<(), DatastoreError> {
        _unwrap_empty_response(self.request(Command::SetJsonFieldAndCommit(
            key.to_owned(),
            field.to_owned(),
            value,
        ))?)
    }

    pub fn delete_key_value(&self, key: &str) -> Result<(), DatastoreError> {
        let cmd = Command::DeleteKeyValue(key.to_string());
        _unwrap_empty_response(self.request(cmd)?)
    }

    pub fn refresh_privacy_filter(&self) -> Result<(), DatastoreError> {
        _unwrap_empty_response(self.request(Command::RefreshPrivacyFilter())?)
    }

    /// Renames a bucket from `old_id` to `new_id`.
    pub fn rename_bucket(&self, old_id: &str, new_id: &str) -> Result<(), DatastoreError> {
        let cmd = Command::RenameBucket(old_id.to_string(), new_id.to_string());
        _unwrap_empty_response(self.request(cmd)?)
    }

    /// Migrates all buckets whose hostname is "unknown" or "Unknown" to `new_hostname`.
    /// Returns the number of buckets updated.
    pub fn migrate_hostname(&self, new_hostname: &str) -> Result<usize, DatastoreError> {
        let cmd = Command::MigrateHostname(new_hostname.to_string());
        match self.request(cmd)? {
            Response::Count(n) => Ok(n as usize),
            _ => Err(DatastoreError::InternalError(
                "Unexpected response to MigrateHostname command".to_string(),
            )),
        }
    }

    /// Migrates all buckets whose name starts with `aw-watcher-android-test` to use
    /// `aw-watcher-android` instead (e.g. debug-build buckets from older app versions).
    /// Returns the number of buckets updated.
    pub fn migrate_test_bucket_names(&self) -> Result<usize, DatastoreError> {
        let cmd = Command::MigrateTestBucketNames();
        match self.request(cmd)? {
            Response::Count(n) => Ok(n as usize),
            _ => Err(DatastoreError::InternalError(
                "Unexpected response to MigrateTestBucketNames command".to_string(),
            )),
        }
    }

    // Should block until worker has stopped
    pub fn close(&self) {
        info!("Sending close request to database");
        match self.request(Command::Close()) {
            Ok(Response::Empty()) => (),
            Ok(_) => panic!("Invalid response"),
            // Worker already gone means there is nothing left to close
            Err(e) => warn!("Error closing database: {e:?}"),
        }
    }
}

#[cfg(test)]
mod resync_after_failed_commit_tests {
    use aw_models::Bucket;
    use rusqlite::Connection;

    use super::resync_after_failed_commit;
    use crate::{DatastoreError, DatastoreInstance};

    fn bucket(id: &str) -> Bucket {
        serde_json::from_value(serde_json::json!({
            "id": id, "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap()
    }

    #[test]
    fn drops_changes_the_database_does_not_hold() {
        let mut conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        let tx = conn.transaction().unwrap();
        ds.create_bucket(&tx, bucket("kept")).unwrap();
        tx.commit().unwrap();

        // A batch that does not reach the database, as after a failed commit.
        let tx = conn.transaction().unwrap();
        ds.create_bucket(&tx, bucket("rolled-back")).unwrap();
        ds.delete_bucket(&tx, "kept").unwrap();
        tx.rollback().unwrap();

        resync_after_failed_commit(&mut ds, &conn);
        assert!(ds.get_bucket("kept").is_ok());
        assert!(matches!(
            ds.get_bucket("rolled-back"),
            Err(DatastoreError::NoSuchBucket(_))
        ));
    }
}

#[cfg(test)]
mod sqlite_readonly_uri_tests {
    use super::sqlite_readonly_uri;

    #[test]
    fn posix_absolute() {
        assert_eq!(
            sqlite_readonly_uri("/var/lib/activitywatch/peer.db"),
            "file:/var/lib/activitywatch/peer.db?mode=ro&immutable=1"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn posix_path_with_literal_backslash_is_not_rewritten() {
        // A backslash is a valid POSIX filename character. Windows
        // normalisation is cfg!(windows)-gated so this path is passed
        // through untouched on Linux/macOS.
        assert_eq!(
            sqlite_readonly_uri(r"/home/erik/we\ird.db"),
            r"file:/home/erik/we\ird.db?mode=ro&immutable=1"
        );
    }

    #[test]
    #[cfg(windows)]
    fn windows_drive_letter() {
        assert_eq!(
            sqlite_readonly_uri(r"C:\Users\bob\peer.db"),
            "file:///C:/Users/bob/peer.db?mode=ro&immutable=1"
        );
    }

    #[test]
    #[cfg(windows)]
    fn windows_unc() {
        assert_eq!(
            sqlite_readonly_uri(r"\\server\share\peer.db"),
            "file:////server/share/peer.db?mode=ro&immutable=1"
        );
    }
}

#[cfg(test)]
mod integrity_tests {
    use super::{is_unreadable, quick_check, rebuild_indexes, salvage, Datastore};
    use crate::index_repair::replace_indexes;
    use crate::salvage::{name_finished, replace, replace_with};
    use aw_models::Event;
    use rusqlite::Connection;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn quick_check_passes_on_fresh_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.db").to_str().unwrap().to_string();
        let ds = Datastore::new(path.clone(), false);
        ds.force_commit().unwrap();
        assert_eq!(quick_check(&path).unwrap(), Vec::<String>::new());
        ds.close();
    }

    #[test]
    fn quick_check_reports_corrupt_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, data TEXT);
                 CREATE INDEX t_data ON t (data);",
            )
            .unwrap();
            let tx = conn.transaction().unwrap();
            for i in 0..2000 {
                tx.execute(
                    "INSERT INTO t (data) VALUES (?1)",
                    [format!("row {i:0>64}")],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        // Overwrite a stretch of b-tree pages (not the header page) with garbage.
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(4096 * 3)).unwrap();
        file.write_all(&[0xAB; 4096 * 4]).unwrap();
        drop(file);

        let problems = quick_check(path.to_str().unwrap()).unwrap();
        assert!(!problems.is_empty(), "corruption went unreported");
    }

    /// A closed database with 5000 events, one page of it overwritten: the
    /// root of the table or index `name`.
    fn damaged_db(dir: &tempfile::TempDir, name: &str) -> String {
        let path = dir.path().join("test.db").to_str().unwrap().to_string();
        let ds = Datastore::new(path.clone(), false);
        let bucket = serde_json::json!({
            "id": "b", "type": "t", "client": "c", "hostname": "h"
        });
        ds.create_bucket(&serde_json::from_value(bucket).unwrap())
            .unwrap();
        let events = (0..5000).map(|i| event(i * 60)).collect::<Vec<_>>();
        ds.insert_events("b", &events).unwrap();
        ds.close();
        overwrite_root(&path, name);
        path
    }

    fn overwrite_root(path: &str, name: &str) {
        let conn = Connection::open(path).unwrap();
        let page: u64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        overwrite_page(path, page);
    }

    fn overwrite_page(path: &str, page: u64) {
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.seek(SeekFrom::Start((page - 1) * 4096)).unwrap();
        file.write_all(&[0; 4096]).unwrap();
    }

    fn event(second: i64) -> Event {
        Event {
            id: None,
            timestamp: chrono::DateTime::from_timestamp(1_700_000_000 + second, 0).unwrap(),
            duration: chrono::Duration::seconds(30),
            data: serde_json::Map::new(),
        }
    }

    fn copies(dir: &tempfile::TempDir) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_str().unwrap().contains(".corrupt-"))
            .filter(|path| !path.to_str().unwrap().ends_with("-wal"))
            .collect()
    }

    #[test]
    fn damaged_index_is_rebuilt_without_losing_events() {
        for index in [
            "bucket_id_index",
            "events_bucketrow_starttime_endtime_index",
            "events_bucketrow_endtime_starttime_index",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = damaged_db(&dir, index);
            assert!(!quick_check(&path).unwrap().is_empty());

            let ds = Datastore::new(path.clone(), false);
            // The check runs in the background, and the worker repairs after
            // the first request that follows it.
            for _ in 0..600 {
                let _ = ds.get_buckets();
                if !copies(&dir).is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            ds.insert_events("b", &[event(5000 * 60)]).unwrap();
            let events = ds.get_events("b", None, None, None).unwrap();
            assert_eq!(events.len(), 5001, "{index}");
            assert_eq!(ds.repairs(), 1, "{index}");
            ds.close();

            assert_eq!(quick_check(&path).unwrap(), Vec::<String>::new(), "{index}");
            let copies = copies(&dir);
            assert_eq!(copies.len(), 1, "{index}");
            let copy = copies[0].to_str().unwrap();
            assert!(!quick_check(copy).unwrap().is_empty(), "{index}");
        }
    }

    #[test]
    fn leftover_pages_do_not_cause_another_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = damaged_db(&dir, "bucket_id_index");
        let mut conn = Connection::open(&path).unwrap();
        // Without the VACUUM, as when that fails.
        assert!(replace_indexes(&mut conn, &path).unwrap().is_some());
        assert!(!quick_check(&path).unwrap().is_empty());

        assert!(rebuild_indexes(&mut conn, &path).unwrap().is_none());
        assert_eq!(quick_check(&path).unwrap(), Vec::<String>::new());
        assert_eq!(copies(&dir).len(), 1);
    }

    /// Events that can't be read must not look like events that aren't there.
    #[test]
    fn unreadable_events_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db").to_str().unwrap().to_string();
        let ds = Datastore::new(path.clone(), false);
        // "between" shares the damaged page.
        for id in ["damaged", "between", "whole"] {
            let bucket = serde_json::json!({
                "id": id, "type": "t", "client": "c", "hostname": "h"
            });
            ds.create_bucket(&serde_json::from_value(bucket).unwrap())
                .unwrap();
            let mut events = (0..5000).map(|i| event(i * 60)).collect::<Vec<_>>();
            let marker = format!("newest of {id}");
            events[4999].data.insert("title".into(), marker.into());
            ds.insert_events(id, &events).unwrap();
        }
        ds.close();
        let marker = b"newest of damaged";
        let file = std::fs::read(&path).unwrap();
        let at = file.windows(marker.len()).position(|w| w == marker);
        overwrite_page(&path, at.unwrap() as u64 / 4096 + 1);

        let ds = Datastore::new(path, false);
        assert!(ds.get_events("damaged", None, None, None).is_err());
        assert!(ds.get_events("damaged", None, None, Some(1)).is_err());
        assert_eq!(
            ds.get_events("whole", None, None, None).unwrap().len(),
            5000
        );
        // Older events, for which the damaged page isn't read.
        let end = Some(event(1000 * 60).timestamp);
        let older = ds.get_events("damaged", None, end, None).unwrap();
        assert_eq!(older.len(), 1001);
        ds.close();
    }

    #[test]
    fn damaged_table_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = damaged_db(&dir, "events");
        let before = std::fs::read(&path).unwrap();

        let mut conn = Connection::open(&path).unwrap();
        assert!(rebuild_indexes(&mut conn, &path).is_err());
        drop(conn);

        assert!(std::fs::read(&path).unwrap() == before);
        assert!(copies(&dir).is_empty());
    }

    /// A closed database with 5000 events of which some data is long enough to
    /// fill many pages, and a setting.
    fn full_db(dir: &tempfile::TempDir) -> String {
        let path = dir.path().join("test.db").to_str().unwrap().to_string();
        let ds = Datastore::new(path.clone(), false);
        let bucket = serde_json::json!({
            "id": "b", "type": "t", "client": "c", "hostname": "h"
        });
        ds.create_bucket(&serde_json::from_value(bucket).unwrap())
            .unwrap();
        ds.set_key_value("settings.test", "\"kept\"").unwrap();
        let mut events = (0..5000).map(|i| event(i * 60)).collect::<Vec<_>>();
        for (i, event) in events.iter_mut().enumerate() {
            let title = format!("window {i:0>100}");
            event.data.insert("title".into(), title.into());
        }
        ds.insert_events("b", &events).unwrap();
        ds.close();
        path
    }

    fn overwrite_page_with(path: &str, marker: &str) {
        let file = std::fs::read(path).unwrap();
        let marker = marker.as_bytes();
        let at = file.windows(marker.len()).position(|w| w == marker);
        overwrite_page(path, at.unwrap() as u64 / 4096 + 1);
    }

    /// After a power-off in the middle of a write the file can end too early,
    /// and SQLite refuses to read any of it.
    #[test]
    fn cut_off_file_is_salvaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        file.set_len(len - 3 * 4096 - 100).unwrap();
        drop(file);
        assert!(is_unreadable(&path));

        let ds = Datastore::new_without_salvage(path.clone());
        assert!(!ds.wait_until_open());
        assert!(copies(&dir).is_empty());

        let ds = Datastore::new(path.clone(), false);
        let saved = ds.get_events("b", None, None, None).unwrap();
        assert!((4800..=5000).contains(&saved.len()), "{}", saved.len());
        assert_eq!(ds.get_key_value("settings.test").unwrap(), "\"kept\"");
        // Goes on recording, without giving out a lost event's number again.
        let new = ds.insert_events("b", &[event(5000 * 60)]).unwrap();
        assert!(new[0].id.unwrap() > 5000);
        ds.close();
        assert_eq!(quick_check(&path).unwrap(), Vec::<String>::new());
        assert_eq!(copies(&dir).len(), 1);

        // The next start finds nothing to do.
        let ds = Datastore::new(path, false);
        let events = ds.get_events("b", None, None, None).unwrap();
        assert_eq!(events.len(), saved.len() + 1);
        ds.close();
        assert_eq!(copies(&dir).len(), 1);
    }

    /// Rebuilding the indexes is not enough here, and without this one the
    /// server can't load its buckets.
    #[test]
    fn damaged_index_and_events_are_salvaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        overwrite_page_with(&path, &format!("window {:0>100}", 2500));
        let conn = Connection::open(&path).unwrap();
        let index = "SELECT rootpage FROM sqlite_master
                     WHERE name = 'events_bucketrow_endtime_starttime_index'";
        let page = conn.query_row(index, [], |row| row.get(0)).unwrap();
        drop(conn);
        overwrite_page(&path, page);

        let ds = Datastore::new(path.clone(), false);
        let saved = ds.get_events("b", None, None, None).unwrap().len();
        assert!((4900..5000).contains(&saved), "{saved}");
        ds.close();
        assert_eq!(quick_check(&path).unwrap(), Vec::<String>::new());
        assert_eq!(copies(&dir).len(), 1);
    }

    /// Without the settings the privacy filters would be gone.
    #[test]
    fn nothing_changes_if_buckets_or_settings_are_lost() {
        for table in ["buckets", "key_value"] {
            let dir = tempfile::tempdir().unwrap();
            let path = damaged_db(&dir, table);
            let before = std::fs::read(&path).unwrap();
            let error = salvage(&path).err().unwrap();
            assert!(error.contains(table), "{error}");
            assert!(std::fs::read(&path).unwrap() == before);
            let files = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(files, 1, "{table}");
        }
    }

    /// SQLite returns the damaged text without an error, and the server would
    /// start without any filters.
    #[test]
    fn nothing_changes_if_the_privacy_filters_are_damaged() {
        for (filters, readable) in [("[]", true), ("[\u{1}", false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            let conn = Connection::open(&path).unwrap();
            let insert = "INSERT INTO key_value (key, value, last_modified) VALUES (?1, ?2, 0)";
            conn.execute(insert, [super::PRIVACY_FILTERS_KEY, filters])
                .unwrap();
            conn.close().unwrap();
            let before = std::fs::read(&path).unwrap();
            let result = salvage(&path);
            assert_eq!(result.is_ok(), readable, "{filters:?}");
            if let Err(error) = result {
                assert!(error.contains("privacy filters"), "{error}");
                assert!(std::fs::read(&path).unwrap() == before);
                assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
            }
        }
    }

    /// Damage inside one rule leaves the rest readable, but what that rule keeps
    /// out would be recorded.
    #[test]
    fn one_damaged_privacy_filter_stops_the_salvage() {
        let good = r#"{"enabled":true,"field":"title","pattern":"secret","action":"drop"}"#;
        let bad = good.replace("secret", "(secret");
        let good_only = format!("[{good}]");
        let one_bad = format!("[{good},{bad}]");
        let set = |path: &str, filters: &str| {
            let conn = Connection::open(path).unwrap();
            let insert = "INSERT OR REPLACE INTO key_value (key, value, last_modified)
                          VALUES (?1, ?2, 0)";
            conn.execute(insert, [super::PRIVACY_FILTERS_KEY, filters])
                .unwrap();
            conn.close().unwrap();
        };
        for (filters, opens) in [(&good_only, true), (&one_bad, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            set(&path, filters);
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(file.metadata().unwrap().len() - 3 * 4096)
                .unwrap();
            drop(file);
            let before = std::fs::read(&path).unwrap();
            let ds = Datastore::new(path.clone(), false);
            assert_eq!(ds.wait_until_open(), opens, "{filters}");
            if !opens {
                assert!(std::fs::read(&path).unwrap() == before);
                assert!(copies(&dir).is_empty());
            }
        }

        // The same for a new file that was finished before the computer stopped.
        for (filters, opens) in [(&good_only, true), (&one_bad, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            set(&path, filters);
            let done = format!("{path}.salvaged");
            let copy = format!("{path}.corrupt-test");
            let (wal, copy_wal) = (format!("{path}-wal"), format!("{copy}-wal"));
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 DELETE FROM events WHERE id = 1;",
            )
            .unwrap();
            conn.execute("VACUUM INTO ?1", [&done]).unwrap();
            std::fs::copy(&path, &copy).unwrap();
            std::fs::copy(&wal, &copy_wal).unwrap();
            crate::salvage::record_source(&path, &copy).unwrap();
            conn.close().unwrap();
            std::fs::copy(&copy, &path).unwrap();
            std::fs::copy(&copy_wal, &wal).unwrap();
            let before = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
            set(&done, &one_bad);

            let ds = Datastore::new(path.clone(), false);
            assert_eq!(ds.wait_until_open(), opens, "{filters}");
            if opens {
                // Read again from the damaged file, where the rules are whole.
                let found = ds.get_key_value(super::PRIVACY_FILTERS_KEY).unwrap();
                assert_eq!(&found, filters);
                assert_eq!(ds.get_event_count("b", None, None).unwrap(), 4999);
                ds.close();
            } else {
                let after = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
                assert!(after == before);
            }
        }
    }

    /// `sqlite3 .dump` leaves the version out, so a restored file has 0.
    #[test]
    fn restored_database_without_a_version_is_salvaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 0).unwrap();
        conn.close().unwrap();
        overwrite_page_with(&path, &format!("window {:0>100}", 2500));
        let saved = salvage(&path).unwrap().events;
        assert!((4900..5000).contains(&saved), "{saved}");
        let ds = Datastore::new(path, false);
        assert_eq!(ds.get_key_value("settings.test").unwrap(), "\"kept\"");
        ds.close();
    }

    /// Otherwise it would be written back in the format of this version.
    #[test]
    fn database_of_a_newer_version_is_not_salvaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        conn.close().unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(salvage(&path).err().unwrap().contains("newer"));
        assert!(std::fs::read(&path).unwrap() == before);
        assert!(copies(&dir).is_empty());
    }

    /// Damage the number of event `id`, so that it reads `wrong`.
    fn renumber(path: &str, id: u16, wrong: u16) {
        let varint = |id: u16| [0x80 | (id >> 7) as u8, (id & 0x7f) as u8];
        let mut file = std::fs::read(path).unwrap();
        let marker = format!("window {:0>100}", id - 1);
        let at = file
            .windows(marker.len())
            .position(|w| w == marker.as_bytes())
            .unwrap();
        // The number is in front of the event.
        let start = at - 60;
        let number = file[start..at].windows(2).position(|w| w == varint(id));
        let number = start + number.unwrap();
        file[number..number + 2].copy_from_slice(&varint(wrong));
        std::fs::write(path, file).unwrap();
    }

    #[test]
    fn event_with_a_wrong_number_does_not_stop_the_salvage() {
        // Read before, still to come, and more than there are.
        for wrong in [100, 4500, 16383] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            renumber(&path, 2501, wrong);
            // The others are all there.
            let copy = format!("{path}2");
            std::fs::copy(&path, &copy).unwrap();
            assert!(salvage(&copy).unwrap().events >= 4998, "{wrong}");

            // Then a page that can't be read.
            overwrite_page_with(&path, &format!("window {:0>100}", 4000));
            let saved = salvage(&path).unwrap().events;
            assert!((4900..5000).contains(&saved), "{wrong}: {saved}");
        }
    }

    /// Nothing between the two shows that the number was wrong.
    #[test]
    fn wrong_number_just_before_a_damaged_page_hides_no_events() {
        let dir = tempfile::tempdir().unwrap();
        let whole = full_db(&dir);
        let path = format!("{whole}2");
        // One of these is the last event on the page before.
        for id in 3960..4001 {
            std::fs::copy(&whole, &path).unwrap();
            renumber(&path, id, 4500);
            overwrite_page_with(&path, &format!("window {:0>100}", 4000));
            let saved = salvage(&path).unwrap().events;
            assert!((4900..5000).contains(&saved), "{id}: {saved}");
        }
    }

    #[test]
    fn damage_at_the_start_middle_and_end_is_salvaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        for i in [0, 2499, 4999] {
            overwrite_page_with(&path, &format!("window {i:0>100}"));
        }
        let saved = salvage(&path).unwrap().events;
        assert!((4800..5000).contains(&saved), "{saved}");
    }

    /// If the page above all events is lost there is nothing to start with.
    #[test]
    fn nothing_changes_if_no_event_can_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = damaged_db(&dir, "events");
        let before = std::fs::read(&path).unwrap();
        assert!(salvage(&path).err().unwrap().contains("any events"));
        assert!(std::fs::read(&path).unwrap() == before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn events_with_unusual_numbers_and_durations_are_salvaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "INSERT INTO events (id, bucketrow, starttime, endtime, data)
             SELECT -7, id, 5, 5, '{}' FROM buckets UNION ALL
             SELECT 0, id, 5, 5, '{}' FROM buckets UNION ALL
             SELECT 6000, id, 9, 5, '{}' FROM buckets;",
        )
        .unwrap();
        conn.close().unwrap();
        assert_eq!(salvage(&path).unwrap().events, 5003);
    }

    #[test]
    fn events_are_salvaged_without_the_number_of_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let conn = Connection::open(&path).unwrap();
        conn.execute("DELETE FROM sqlite_sequence", []).unwrap();
        conn.close().unwrap();
        assert_eq!(salvage(&path).unwrap().events, 5000);

        // The page it is on can't be read, and neither can some events.
        for damaged in [vec![4999], vec![4095], vec![4095, 4999]] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            overwrite_root(&path, "sqlite_sequence");
            for i in &damaged {
                overwrite_page_with(&path, &format!("window {i:0>100}"));
            }
            let saved = salvage(&path).unwrap().events;
            assert!((4900..5000).contains(&saved), "{damaged:?}: {saved}");
        }
    }

    #[test]
    fn a_low_sequence_does_not_hide_readable_events() {
        for damaged_event in [2500, 4999] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE sqlite_sequence SET seq = 100 WHERE name = 'events'",
                [],
            )
            .unwrap();
            conn.close().unwrap();
            overwrite_page_with(&path, &format!("window {:0>100}", damaged_event));
            let saved = salvage(&path).unwrap().events;
            assert!((4900..5000).contains(&saved), "{saved}");
            let ds = Datastore::new(path, false);
            let inserted = ds.insert_events("b", &[event(5000 * 60)]).unwrap();
            assert!(inserted[0].id.unwrap() > 5000, "{damaged_event}");
            ds.close();
        }
    }

    #[test]
    fn event_with_damaged_data_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let mut file = std::fs::read(&path).unwrap();
        let data = format!("{{\"title\":\"window {:0>100}", 2500);
        let at = file.windows(data.len()).position(|w| w == data.as_bytes());
        file[at.unwrap()] = b'x';
        std::fs::write(&path, file).unwrap();
        assert_eq!(salvage(&path).unwrap().events, 4999);
        let ds = Datastore::new(path, false);
        assert_eq!(ds.get_events("b", None, None, None).unwrap().len(), 4999);
        ds.close();
    }

    #[test]
    fn only_one_process_salvages() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        #[cfg(unix)]
        let path = {
            let link = format!("{path}-link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            link
        };
        let whole = std::fs::read(&path).unwrap();
        std::fs::write(&path, &whole[..whole.len() - 8192]).unwrap();
        let salvages: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || super::salvage_or_panic(&path))
            })
            .collect();
        for salvage in salvages {
            salvage.join().unwrap();
        }
        assert_eq!(copies(&dir).len(), 1);
    }

    #[test]
    fn nothing_changes_if_no_event_makes_sense() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let conn = Connection::open(&path).unwrap();
        conn.execute("UPDATE events SET data = 'x'", []).unwrap();
        conn.close().unwrap();
        assert!(salvage(&path).err().unwrap().contains("any events"));
        assert!(copies(&dir).is_empty());
    }

    #[test]
    fn recording_goes_on_after_a_very_high_number() {
        for damaged in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "INSERT INTO events (id, bucketrow, starttime, endtime, data)
                 SELECT 1 << 62, id, 5, 5, '{}' FROM buckets;
                 DELETE FROM sqlite_sequence;",
            )
            .unwrap();
            conn.close().unwrap();
            if damaged {
                overwrite_page_with(&path, &format!("window {:0>100}", 4999));
            }
            salvage(&path).unwrap();
            let ds = Datastore::new(path, false);
            ds.insert_events("b", &[event(9_000_000)]).unwrap();
            ds.force_commit().unwrap();
            ds.close();
        }
    }

    #[test]
    fn the_only_copy_of_the_wal_is_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db").to_str().unwrap().to_string();
        let copy = format!("{path}.corrupt-1");
        let done = format!("{path}.salvaged");
        let copy_wal = format!("{copy}-wal");
        for file in [&path, &copy, &copy_wal, &done] {
            std::fs::write(file, "x").unwrap();
        }
        crate::salvage::clean_up(&path, &copy);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
        // With the WAL back in its place they are not needed.
        std::fs::write(format!("{path}-wal"), "x").unwrap();
        crate::salvage::clean_up(&path, &copy);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// The computer stopped again after the WAL was removed.
    #[test]
    fn interrupted_salvage_is_finished() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let done = format!("{path}.salvaged");
        std::fs::copy(&path, &done).unwrap();
        // In the damaged file there is one event less.
        let conn = Connection::open(&path).unwrap();
        conn.execute("DELETE FROM events WHERE id = 1", []).unwrap();
        conn.close().unwrap();
        let older = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let set_modified = |path: &str, time| {
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };
        let damaged = std::fs::read(&path).unwrap();

        set_modified(&path, older);
        let copy = format!("{path}.corrupt-test");
        std::fs::copy(&path, &copy).unwrap();
        crate::salvage::record_source(&path, &copy).unwrap();
        let resumed = salvage(&path).unwrap();
        assert_eq!(resumed.events, 5000);
        assert_eq!(resumed.copy, std::path::PathBuf::from(&copy));
        assert!(!std::path::Path::new(&done).exists());

        // Source contents, not timestamps, decide whether the file is current.
        std::fs::rename(&path, &done).unwrap();
        std::fs::write(&path, &damaged).unwrap();
        set_modified(&done, older);
        std::fs::write(format!("{path}.salvaged-source"), b"invalid receipt").unwrap();
        assert_eq!(salvage(&path).unwrap().events, 4999);
        assert!(!std::path::Path::new(&done).exists());
        assert!(std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .contains("salvaged-stale-")));
    }

    #[test]
    fn startup_resumes_unfinished_replacement_even_if_checkpoint_is_healthy() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let done = format!("{path}.salvaged");
        // `.salvaged` has all 5000 events (including those recovered from the removed WAL).
        std::fs::copy(&path, &done).unwrap();
        // The main database is a healthy older checkpoint with one fewer event and no WAL.
        let conn = Connection::open(&path).unwrap();
        conn.execute("DELETE FROM events WHERE id = 1", []).unwrap();
        conn.close().unwrap();
        let older = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(older).unwrap();
        drop(file);

        let copy = format!("{path}.corrupt-test");
        std::fs::copy(&path, &copy).unwrap();
        crate::salvage::record_source(&path, &copy).unwrap();
        assert!(!is_unreadable(&path));
        let ds = Datastore::new(path.clone(), false);
        assert_eq!(ds.get_event_count("b", None, None).unwrap(), 5000);
        ds.close();
        assert!(!std::path::Path::new(&done).exists());
    }

    #[test]
    fn startup_preserves_a_restored_backup_with_an_old_mtime() {
        for with_receipt in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            let done = format!("{path}.salvaged");
            let stale = std::fs::read(&path).unwrap();
            if with_receipt {
                let copy = format!("{path}.corrupt-test");
                std::fs::copy(&path, &copy).unwrap();
                crate::salvage::record_source(&path, &copy).unwrap();
            }
            // A restored backup has data absent from the stale salvage, but cp -p
            // and backup tools can give it a modification time older than `done`.
            let ds = Datastore::new(path.clone(), false);
            ds.insert_events("b", &[event(5000 * 60)]).unwrap();
            ds.close();
            std::fs::write(&done, stale).unwrap();
            let older = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(older).unwrap();
            drop(file);
            let restored = std::fs::read(&path).unwrap();
            let ds = Datastore::new(path.clone(), false);
            assert_eq!(ds.get_event_count("b", None, None).unwrap(), 5001);
            ds.close();
            assert_eq!(std::fs::read(&path).unwrap(), restored);
            assert!(std::path::Path::new(&done).exists());
            // Comparing with it reads the whole database, so not on every start.
            assert!(!std::path::Path::new(&format!("{path}.salvaged-source")).exists());
        }
    }

    #[test]
    fn interrupted_salvage_resumes_before_the_source_wal_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let done = format!("{path}.salvaged");
        let copy = format!("{path}.corrupt-test");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; DELETE FROM events WHERE id=1;",
        )
        .unwrap();
        conn.execute("VACUUM INTO ?1", [&done]).unwrap();
        std::fs::copy(&path, &copy).unwrap();
        std::fs::copy(format!("{path}-wal"), format!("{copy}-wal")).unwrap();
        crate::salvage::record_source(&path, &copy).unwrap();
        conn.close().unwrap();
        // Closing the fixture checkpoints it; restore the pre-checkpoint state
        // to model an exit between publishing `done` and unlinking the WAL.
        std::fs::copy(&copy, &path).unwrap();
        std::fs::copy(format!("{copy}-wal"), format!("{path}-wal")).unwrap();
        assert!(crate::salvage::has_unfinished_replacement(&path));
        // A later SQLite commit can change only the WAL, not the main file.
        let conn = Connection::open(&path).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        conn.execute("DELETE FROM events WHERE id=2", []).unwrap();
        conn.close().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(&copy).unwrap());
        assert!(!crate::salvage::has_unfinished_replacement(&path));
        std::fs::copy(format!("{copy}-wal"), format!("{path}-wal")).unwrap();
        assert!(crate::salvage::has_unfinished_replacement(&path));
        let ds = Datastore::new(path.clone(), false);
        assert_eq!(ds.get_event_count("b", None, None).unwrap(), 4999);
        ds.close();
        assert!(!std::path::Path::new(&done).exists());
    }

    /// After a power cut the old WAL must not be there beside the new file:
    /// SQLite would apply it.
    #[test]
    fn removed_wal_is_synced_before_the_new_file_takes_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db").to_str().unwrap().to_string();
        let (new, copy) = (format!("{path}.salvaged"), format!("{path}.corrupt-1"));
        let (wal, copy_wal) = (format!("{path}-wal"), format!("{copy}-wal"));
        let read = |file: &str| std::fs::read_to_string(file).ok();
        let fill = || {
            for (file, text) in [
                (&path, "old"),
                (&wal, "wal"),
                (&copy, "old"),
                (&copy_wal, "wal"),
                (&new, "new"),
            ] {
                std::fs::write(file, text).unwrap();
            }
        };

        fill();
        let synced = std::cell::RefCell::new(vec![]);
        replace_with(&path, &new, &copy, |_| {
            synced.borrow_mut().push((read(&wal), read(&path).unwrap()));
            Ok(())
        })
        .unwrap();
        let expected = [(None, "old".to_string()), (None, "new".to_string())];
        assert_eq!(*synced.borrow(), expected);

        // If that is not possible, everything stays as it was, however often it
        // is tried.
        fill();
        let failing = |_: &str| Err(std::io::Error::other("no sync"));
        for attempt in 1..=3 {
            assert!(replace_with(&path, &new, &copy, failing).is_err());
            assert_eq!(read(&path).unwrap(), "old");
            assert_eq!(read(&wal).as_deref(), Some("wal"), "attempt {attempt}");
            assert_eq!(read(&new).unwrap(), "new");
        }
        // The copy is complete again afterwards.
        replace_with(&path, &new, &copy, |_| Ok(())).unwrap();
        assert_eq!((read(&wal), read(&copy_wal)), (None, Some("wal".into())));
    }

    /// The new file was damaged as well before it could take its place. The
    /// events that were only in the removed WAL are still in the copy of it.
    #[test]
    fn damaged_new_file_does_not_replace_the_database() {
        for wal_removed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            let done = format!("{path}.salvaged");
            let copy = format!("{path}.corrupt-test");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 INSERT INTO events (id, bucketrow, starttime, endtime, data)
                 SELECT 6000, id, 5, 9, '{}' FROM buckets;",
            )
            .unwrap();
            conn.execute("VACUUM INTO ?1", [&done]).unwrap();
            std::fs::copy(&path, &copy).unwrap();
            std::fs::copy(format!("{path}-wal"), format!("{copy}-wal")).unwrap();
            crate::salvage::record_source(&path, &copy).unwrap();
            conn.close().unwrap();
            std::fs::copy(&copy, &path).unwrap();
            if !wal_removed {
                std::fs::copy(format!("{copy}-wal"), format!("{path}-wal")).unwrap();
            }
            overwrite_root(&done, "key_value");

            let ds = Datastore::new(path.clone(), false);
            assert_eq!(ds.get_key_value("settings.test").unwrap(), "\"kept\"");
            let count = ds.get_event_count("b", None, None).unwrap();
            assert_eq!(count, 5001, "WAL removed: {wal_removed}");
            ds.close();
            assert_eq!(quick_check(&path).unwrap(), Vec::<String>::new());
            assert!(!std::path::Path::new(&done).exists());
        }
    }

    /// Every search from a lower number than there is ends at the first page.
    #[test]
    fn damaged_first_page_does_not_hide_negative_numbers() {
        for lowest in [1, -2499] {
            let dir = tempfile::tempdir().unwrap();
            let path = full_db(&dir);
            let conn = Connection::open(&path).unwrap();
            // In two steps, because the numbers must stay unique.
            conn.execute("UPDATE events SET id = id + 100000", [])
                .unwrap();
            conn.execute("UPDATE events SET id = id - 100001 + ?1", [lowest])
                .unwrap();
            conn.execute_batch("VACUUM").unwrap();
            conn.close().unwrap();
            overwrite_page_with(&path, &format!("window {:0>100}", 0));
            // Below this nothing is searched.
            let conn = Connection::open(&path).unwrap();
            let found = crate::salvage::lowest_id(&conn).unwrap();
            conn.close().unwrap();
            assert!((lowest..lowest + 100).contains(&found), "{lowest}: {found}");
            assert!(lowest < 1 || found == 1, "{found}");
            let saved = salvage(&path).unwrap().events;
            assert!((4900..5000).contains(&saved), "{lowest}: {saved}");
        }
    }

    #[test]
    fn a_stale_candidate_does_not_prevent_later_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let done = format!("{path}.salvaged");
        std::fs::copy(&path, &done).unwrap();
        let stale = std::fs::read(&done).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        file.set_len(len - 3 * 4096 - 100).unwrap();
        drop(file);
        let ds = Datastore::new(path, false);
        assert!(ds.get_event_count("b", None, None).unwrap() >= 4900);
        ds.close();
        let archived = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains("salvaged-stale-")
            })
            .unwrap();
        assert_eq!(std::fs::read(archived.path()).unwrap(), stale);
    }

    #[test]
    fn damaged_max_sequence_does_not_exhaust_autoincrement() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'events'",
            [i64::MAX],
        )
        .unwrap();
        conn.close().unwrap();

        assert_eq!(salvage(&path).unwrap().events, 5000);
        let ds = Datastore::new(path, false);
        let inserted = ds.insert_events("b", &[event(5000 * 60)]).unwrap();
        assert!(inserted[0].id.unwrap() > 5000);
        ds.close();
    }

    #[test]
    fn numbers_are_not_reused_if_no_event_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let conn = Connection::open(&path).unwrap();
        conn.execute("DELETE FROM events", []).unwrap();
        conn.close().unwrap();
        assert_eq!(salvage(&path).unwrap().events, 0);
        let ds = Datastore::new(path, false);
        let new = ds.insert_events("b", &[event(0)]).unwrap();
        assert_eq!(new[0].id, Some(5001));
        ds.close();
    }

    #[test]
    fn database_in_use_is_not_salvaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        // A server that keeps running with a damaged page of events.
        let running = Datastore::new(path.clone(), false);
        running.insert_events("b", &[event(5000 * 60)]).unwrap();
        running.force_commit().unwrap();
        let error = salvage(&path).err();
        running.insert_events("b", &[event(5001 * 60)]).unwrap();
        running.close();
        let ds = Datastore::new(path.clone(), false);
        assert_eq!(ds.get_event_count("b", None, None).unwrap(), 5002);
        ds.close();
        assert!(error.unwrap().contains("using it"));
        // Nothing is left of the attempt, and it works once the server is gone.
        assert_eq!(copies(&dir).len(), 0);
        assert_eq!(salvage(&path).unwrap().events, 5002);
    }

    #[test]
    fn interrupted_salvages_do_not_pile_up_copies() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        // What is left when the computer stops while the events are read.
        for name in ["salvaging", "salvaging-copy", "salvaging-copy-wal"] {
            std::fs::write(format!("{path}.{name}"), "old").unwrap();
        }
        assert_eq!(salvage(&path).unwrap().events, 5000);
        assert_eq!(copies(&dir).len(), 1);
        assert!(!std::path::Path::new(&format!("{path}.salvaging-copy")).exists());
        assert!(!std::path::Path::new(&format!("{path}.salvaging-copy-wal")).exists());
    }

    #[test]
    fn new_file_is_finished_only_after_its_copy() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(file("new"), "new").unwrap();
        // Without the copy, the next start must not use the new file.
        let name = || name_finished(&file("partial"), &file("copy"), &file("new"), &file("done"));
        assert!(name().is_err());
        assert!(!std::path::Path::new(&file("done")).exists());
        std::fs::write(file("partial"), "old").unwrap();
        name().unwrap();
        assert_eq!(std::fs::read(file("copy")).unwrap(), b"old");
        assert_eq!(std::fs::read(file("done")).unwrap(), b"new");
    }

    #[test]
    fn failed_replacement_puts_the_wal_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        // A file can't take the place of a folder.
        std::fs::create_dir(file("db")).unwrap();
        // Different contents, to see that the WAL was removed and then put back.
        for name in ["db-wal", "copy-wal", "new"] {
            std::fs::write(file(name), name).unwrap();
        }
        assert!(replace(&file("db"), &file("new"), &file("copy")).is_err());
        assert_eq!(std::fs::read(file("db-wal")).unwrap(), b"copy-wal");
        assert!(!std::path::Path::new(&file("copy-wal")).exists());
    }

    #[test]
    fn salvage_keeps_events_that_are_only_in_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        let ds = Datastore::new(path.clone(), false);
        ds.insert_events("b", &[event(5000 * 60)]).unwrap();
        ds.force_commit().unwrap();
        // As a power-off would leave it.
        let crashed = dir.path().join("crashed.db").to_str().unwrap().to_string();
        std::fs::copy(&path, &crashed).unwrap();
        std::fs::copy(format!("{path}-wal"), format!("{crashed}-wal")).unwrap();
        ds.close();
        overwrite_page_with(&crashed, &format!("window {:0>100}", 2500));

        let saved = salvage(&crashed).unwrap();
        assert!((4900..5001).contains(&saved.events), "{}", saved.events);
        assert!(!std::path::Path::new(&format!("{crashed}-wal")).exists());
        let ds = Datastore::new(crashed, false);
        let newest = ds.get_events("b", None, None, Some(1)).unwrap();
        assert_eq!(newest[0].timestamp, event(5000 * 60).timestamp);
        ds.close();
    }

    #[cfg(unix)]
    #[test]
    fn salvage_keeps_links_and_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = full_db(&dir);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&path, &link).unwrap();

        let saved = salvage(link.to_str().unwrap()).unwrap();
        assert_eq!((saved.events, saved.lost), (5000, Some(0)));
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        // The database, the link and the copy.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
        for file in [std::path::Path::new(&path), &saved.copy] {
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
    }

    #[test]
    fn close_truncates_wal_while_another_connection_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.db");
        let path_str = path.to_str().unwrap().to_string();
        let ds = Datastore::new(path_str.clone(), false);
        ds.set_key_value("test.key", "value").unwrap();
        ds.force_commit().unwrap();

        // A second open connection stops SQLite's last-close auto-checkpoint,
        // as a reader (aw-sync, the integrity check) would in production.
        // `Connection::open` is lazy: only a first read makes the reader take
        // its WAL-mode shared lock. Without it the worker's connection is the
        // last one and deletes the WAL when dropped, which races the assert
        // below (Close is acked before the connection drops).
        let reader = Connection::open(&path).unwrap();
        reader
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap();
        let wal = dir.path().join("wal.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        ds.close();
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    }

    /// A request that fails on a damaged page must not undo the others, nor stop
    /// its own watcher for good.
    #[test]
    fn recording_goes_on_beside_a_damaged_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db").to_str().unwrap().to_string();
        let ds = Datastore::new(path.clone(), false);
        // "between" shares the page that gets damaged.
        for id in ["damaged", "between", "whole"] {
            let bucket = serde_json::json!({
                "id": id, "type": "t", "client": "c", "hostname": "h"
            });
            ds.create_bucket(&serde_json::from_value(bucket).unwrap())
                .unwrap();
            let mut events = (0..5000).map(|i| event(i * 60)).collect::<Vec<_>>();
            let marker = format!("newest of {id}");
            events[4999].data.insert("title".into(), marker.into());
            ds.insert_events(id, &events).unwrap();
        }
        ds.close();
        let marker = b"newest of damaged";
        let mut file = std::fs::read(&path).unwrap();
        let at = file.windows(marker.len()).position(|w| w == marker);
        let page = at.unwrap() / 4096 * 4096;
        file[page..page + 4096].fill(0);
        std::fs::write(&path, file).unwrap();

        let ds = Datastore::new(path, false);
        let kept_after_a_failed_read = |minute: i64| {
            let new = event(minute * 60);
            let start = Some(new.timestamp);
            if ds.insert_events("whole", &[new]).is_err() {
                return false;
            }
            let _ = ds.get_events("damaged", None, None, None);
            // Fails if the read has spoiled the transaction, and ends it.
            let _ = ds.force_commit();
            ds.get_events("whole", start, None, None).unwrap().len() == 1
        };
        // The worker learns of the damage from the check in the background, and
        // ends the transaction it is in, so that event is kept in any case.
        assert!((6000..6200).any(|minute| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            kept_after_a_failed_read(minute)
        }));
        for minute in 7000..7005 {
            assert!(kept_after_a_failed_read(minute));
            // Nothing was lost, so nobody has to be told.
            assert!(ds.get_events("damaged", None, None, None).is_err());
            let _ = ds.get_bucket("whole");
            assert!(!ds.writes_failing());
        }

        // The first heartbeat needs the event on the damaged page. The watcher
        // sends it again. That event stays the newest one, as after the clock was
        // set back, so the later heartbeats must not look it up again.
        let heartbeat = |second: i64| ds.heartbeat("damaged", event(second - 6000), 60.0);
        assert!(heartbeat(0).is_err());
        for second in [0, 10, 20] {
            heartbeat(second).unwrap();
            // Somebody looks at the damaged time in between.
            assert!(ds.get_events("damaged", None, None, None).is_err());
        }
        let end = Some(event(-3000).timestamp);
        let recorded = ds.get_events("damaged", None, end, None).unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].duration, chrono::Duration::seconds(50));
        ds.close();
    }
}
