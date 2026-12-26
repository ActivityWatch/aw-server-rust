use std::sync::Arc;

use crate::datastore::DatastoreInstance;
use rusqlite::Connection;

/// Key in the `key_value` table tracking legacy (Python aw-server) import state.
///
/// - [`LEGACY_IMPORT_STATE_IN_PROGRESS`]: written before the import loop begins.
///   If the process is killed mid-import, the next startup sees this value and
///   automatically resumes the idempotent import.
/// - [`LEGACY_IMPORT_STATE_DONE`]: written once the import completes (or when
///   no legacy database existed on first init).
pub const LEGACY_IMPORT_STATE_KEY: &str = "legacy_import_state";
pub const LEGACY_IMPORT_STATE_IN_PROGRESS: &str = "in_progress";
/// Key holding the source database of an unfinished import: the
/// `--legacy-dbpath` it was started with, or an empty string for the default
/// path. Written before [`LEGACY_IMPORT_STATE_IN_PROGRESS`].
pub const LEGACY_IMPORT_SOURCE_KEY: &str = "legacy_import_source";
/// Returned errors are often transient (a locked database), so one is retried on
/// the next launch: the marker becomes `in_progress:<failures so far>`. After this
/// many failed launches it becomes [`LEGACY_IMPORT_STATE_FAILED`].
pub const LEGACY_IMPORT_MAX_ATTEMPTS: u32 = 3;
pub const LEGACY_IMPORT_STATE_DONE: &str = "done";
/// Recorded when an import returned an error or panicked. Unlike
/// `in_progress` it is not retried automatically (that would fail on every
/// startup); `aw-server --import-legacy` still runs it explicitly.
pub const LEGACY_IMPORT_STATE_FAILED: &str = "failed";

/// Failed launches recorded in an `in_progress[:<n>]` marker, or `None` when the
/// marker is not an unfinished import (done, failed, absent or unparseable).
pub(crate) fn legacy_import_failures(state: &str) -> Option<u32> {
    let rest = state.strip_prefix(LEGACY_IMPORT_STATE_IN_PROGRESS)?;
    if rest.is_empty() {
        return Some(0);
    }
    rest.strip_prefix(':')?.parse().ok()
}

/// Progress snapshot reported during a legacy (Python aw-server) database import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyImportProgress {
    pub buckets_done: usize,
    pub buckets_total: usize,
    pub events_done: u64,
    pub events_total: u64,
}

/// Callback invoked periodically during legacy import with updated progress.
pub type LegacyImportProgressCallback = Arc<dyn Fn(LegacyImportProgress) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum LegacyDatastoreImportError {
    #[allow(dead_code)]
    SQLPrepareError(String),
    #[allow(dead_code)]
    SQLMapError(String),
    #[allow(dead_code)]
    Import(String),
}

/// Imports a legacy (Python aw-server) database into `new_ds`, if one is
/// found. Returns `Ok(true)` if an import was performed (even if it merged
/// zero new events into an already-imported bucket), `Ok(false)` if no
/// legacy database was found to import.
///
/// `legacy_db_path_override` overrides the default
/// `peewee-sqlite.v2.db` lookup location (see `--legacy-dbpath` in aw-server).
#[cfg(test)]
pub fn legacy_import(
    new_ds: &mut DatastoreInstance,
    new_conn: &Connection,
    legacy_db_path_override: Option<&str>,
) -> Result<bool, LegacyDatastoreImportError> {
    import::legacy_import_with_progress(new_ds, new_conn, legacy_db_path_override, None)
}

/// Same as [`legacy_import`], but invokes `on_progress` as batches and buckets
/// are imported.
pub fn legacy_import_with_progress(
    new_ds: &mut DatastoreInstance,
    new_conn: &Connection,
    legacy_db_path_override: Option<&str>,
    on_progress: Option<&LegacyImportProgressCallback>,
) -> Result<bool, LegacyDatastoreImportError> {
    import::legacy_import_with_progress(new_ds, new_conn, legacy_db_path_override, on_progress)
}

#[cfg(not(target_os = "android"))]
mod import {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use rusqlite::types::ToSql;
    use rusqlite::{Connection, Transaction, TransactionBehavior};

    use chrono::DateTime;
    use chrono::Duration;
    use chrono::Utc;

    use aw_models::Bucket;
    use aw_models::BucketMetadata;
    use aw_models::Event;

    use crate::datastore::DatastoreInstance;
    use crate::DatastoreError;

    use super::{LegacyDatastoreImportError, LegacyImportProgress, LegacyImportProgressCallback};

    /// Maximum number of events held in memory and committed per batch during
    /// legacy import. Keeps both RSS and SQLite WAL size bounded on multi-GB
    /// Python aw-server databases.
    const LEGACY_IMPORT_BATCH_SIZE: usize = 5_000;

    fn dbfile_path(override_path: Option<&str>) -> PathBuf {
        match override_path {
            Some(p) => PathBuf::from(p),
            None => default_dbfile_path(),
        }
    }

    /// Where python aw-server keeps its database: platformdirs
    /// `user_data_dir("activitywatch")`. On Windows that is
    /// `%LOCALAPPDATA%\\activitywatch\\activitywatch` (appauthor defaults to
    /// appname), not Roaming `%APPDATA%` (what `dirs::data_dir()` returns).
    fn default_dbfile_path() -> PathBuf {
        #[cfg(windows)]
        let root = dirs::data_local_dir()
            .expect("Unable to read user data dir")
            .join("activitywatch")
            .join("activitywatch");
        #[cfg(not(windows))]
        let root = dirs::data_dir()
            .expect("Unable to read user data dir")
            .join("activitywatch");
        root.join("aw-server").join("peewee-sqlite.v2.db")
    }

    /// Dedup identity tuple for an event: (timestamp, duration_ns, canonical
    /// data JSON). Mirrors the identity used by the manual bucket-import
    /// endpoint (`aw-server/src/endpoints/import.rs`), so a re-run of the
    /// legacy import is idempotent instead of panicking on
    /// `BucketAlreadyExists` or duplicating events.
    fn event_identity(event: &Event) -> Option<(DateTime<Utc>, i64, String)> {
        let duration_ns = event.duration.num_nanoseconds()?;
        let sorted: std::collections::BTreeMap<_, _> = event.data.iter().collect();
        let data_json = serde_json::to_string(&sorted).ok()?;
        Some((event.timestamp, duration_ns, data_json))
    }

    /// Filters out events that are already present in `bucket_id`, matched
    /// by `event_identity`. Each stored event accounts for one candidate, so
    /// identical rows in the legacy database are all kept. Only queries the
    /// time range the candidate events span, so this stays cheap on a bucket
    /// with a long history.
    fn dedup_against_existing(
        ds: &mut DatastoreInstance,
        conn: &Connection,
        bucket_id: &str,
        events: Vec<Event>,
    ) -> Result<Vec<Event>, LegacyDatastoreImportError> {
        if events.is_empty() {
            return Ok(events);
        }
        // An event with a negative duration ends before it starts, so its end can lie
        // before every timestamp in the batch: span both ends of each event.
        let bounds = || {
            events
                .iter()
                .flat_map(|e| [e.timestamp, e.calculate_endtime()])
        };
        let start = bounds().min().unwrap();
        let end = bounds().max().unwrap();
        let existing = ds
            .get_events_unclipped(conn, bucket_id, Some(start), Some(end), None)
            .map_err(|err| {
                LegacyDatastoreImportError::SQLMapError(format!(
                    "Failed to fetch existing events for dedup in '{bucket_id}': {err:?}"
                ))
            })?;
        let mut stored: HashMap<_, usize> = HashMap::new();
        for identity in existing.iter().filter_map(event_identity) {
            *stored.entry(identity).or_default() += 1;
        }
        Ok(events
            .into_iter()
            .filter(|e| match event_identity(e) {
                Some(identity) => match stored.get_mut(&identity) {
                    Some(copies) if *copies > 0 => {
                        *copies -= 1;
                        false
                    }
                    _ => true,
                },
                // Can't compute an identity (e.g. non-representable duration) — keep
                // it rather than silently drop a legacy event.
                None => true,
            })
            .collect())
    }

    /// The row was read, but a column does not hold what it should. Any other
    /// error means that SQLite could not read on.
    fn is_unreadable_column(err: &rusqlite::Error) -> bool {
        matches!(
            err,
            rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::Utf8Error(..)
        )
    }

    fn get_legacy_buckets(conn: &Connection) -> Result<Vec<Bucket>, LegacyDatastoreImportError> {
        let mut stmt = match conn
            .prepare("SELECT key, id, type, client, hostname, created FROM bucketmodel")
        {
            Ok(stmt) => stmt,
            Err(err) => return Err(LegacyDatastoreImportError::SQLPrepareError(err.to_string())),
        };
        let unknown = || "unknown".to_string();
        let bucket_rows = match stmt.query_map(&[] as &[&dyn ToSql], |row| {
            Ok(Bucket {
                bid: row.get(0)?,
                id: row.get(1)?,
                // A damaged description is no reason to lose the bucket's events.
                _type: row.get(2).unwrap_or_else(|_| unknown()),
                client: row.get(3).unwrap_or_else(|_| unknown()),
                hostname: row.get(4).unwrap_or_else(|_| unknown()),
                created: row.get(5).unwrap_or(None),
                data: json_map! {},
                events: None,
                last_updated: None,
                metadata: BucketMetadata {
                    start: None,
                    end: None,
                },
            })
        }) {
            Ok(buckets) => buckets,
            Err(err) => {
                return Err(LegacyDatastoreImportError::SQLMapError(format!(
                    "Failed to query get_legacy_buckets SQL statement: {err:?}"
                )))
            }
        };

        let mut buckets = Vec::new();
        for bucket_res in bucket_rows {
            match bucket_res {
                Ok(bucket) => buckets.push(bucket),
                // Without a key or a name its events can't be assigned to anything.
                Err(err) if is_unreadable_column(&err) => {
                    warn!("Skipping unreadable legacy bucket: {err}");
                }
                Err(err) => {
                    return Err(LegacyDatastoreImportError::SQLMapError(format!(
                        "Failed to read legacy buckets: {err}"
                    )))
                }
            }
        }
        Ok(buckets)
    }

    /// Counts the events of `buckets`, the ones the import will visit. Events of
    /// deleted buckets (peewee does not enforce the foreign key) and of buckets
    /// that were skipped as unreadable would leave progress below 100%.
    fn count_legacy_events(
        conn: &Connection,
        buckets: &[Bucket],
    ) -> Result<u64, LegacyDatastoreImportError> {
        let count_error = |err: rusqlite::Error| {
            LegacyDatastoreImportError::SQLMapError(format!(
                "Failed to count legacy events: {err:?}"
            ))
        };
        let mut stmt = conn
            .prepare(
                "SELECT bucket_id, COUNT(*) FROM eventmodel \
                 WHERE bucket_id IN (SELECT key FROM bucketmodel) \
                 GROUP BY bucket_id",
            )
            .map_err(count_error)?;
        let counts = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .and_then(|rows| rows.collect::<Result<HashMap<i64, i64>, _>>())
            .map_err(count_error)?;
        Ok(buckets
            .iter()
            .filter_map(|bucket| counts.get(&bucket.bid?))
            .map(|&count| count as u64)
            .sum())
    }

    /// Stores the events of `batch` that `bucket_id` does not have yet.
    ///
    /// Without an outer transaction each batch commits on its own, so that a
    /// multi-GB import does not grow the WAL. The write lock is taken before
    /// looking for stored events: a second server started during the import
    /// works on the same batches, also in a bucket that this one created.
    fn insert_batch(
        new_ds: &mut DatastoreInstance,
        new_conn: &Connection,
        bucket_id: &str,
        batch: Vec<Event>,
    ) -> Result<usize, LegacyDatastoreImportError> {
        if batch.is_empty() {
            return Ok(0);
        }
        let import_error = |action: &str, err: &dyn std::fmt::Debug| {
            LegacyDatastoreImportError::Import(format!(
                "Failed to {action} bucket '{bucket_id}': {err:?}"
            ))
        };
        let tx = if new_conn.is_autocommit() {
            Some(
                Transaction::new_unchecked(new_conn, TransactionBehavior::Immediate)
                    .map_err(|err| import_error("start transaction for", &err))?,
            )
        } else {
            None
        };
        let to_insert = dedup_against_existing(new_ds, new_conn, bucket_id, batch)?;
        let inserted = to_insert.len();
        if inserted > 0 {
            new_ds
                .insert_events(new_conn, bucket_id, to_insert)
                .map_err(|err| import_error("insert events to", &err))?;
        }
        if let Some(tx) = tx {
            tx.commit()
                .map_err(|err| import_error("commit batch for", &err))?;
        }
        Ok(inserted)
    }

    #[allow(clippy::too_many_arguments)]
    fn import_bucket_events_batched(
        legacy_conn: &Connection,
        new_ds: &mut DatastoreInstance,
        new_conn: &Connection,
        bucket: &Bucket,
        batch_size: usize,
        buckets_done: usize,
        buckets_total: usize,
        events_done: &mut u64,
        events_total: u64,
        on_progress: Option<&LegacyImportProgressCallback>,
    ) -> Result<(usize, usize), LegacyDatastoreImportError> {
        let bucket_key = bucket.bid.unwrap();
        // Sorted by the moment, not by the text: one moment can be written in several
        // ways (another UTC offset), and its events have to come one after another.
        let mut stmt = match legacy_conn.prepare(
            "
                SELECT timestamp, duration, datastr, julianday(timestamp) AS moment
                FROM eventmodel
                WHERE bucket_id = ?1
                ORDER BY moment DESC
            ;",
        ) {
            Ok(stmt) => stmt,
            Err(err) => return Err(LegacyDatastoreImportError::SQLPrepareError(err.to_string())),
        };

        let rows = match stmt.query_map([&bucket_key], |row| {
            let timestamp_str: String = row.get(0)?;
            let duration_float: f64 = row.get(1)?;
            let data_str: String = row.get(2)?;
            let moment: Option<f64> = row.get(3)?;
            Ok((timestamp_str, duration_float, data_str, moment))
        }) {
            Ok(rows) => rows,
            Err(err) => {
                return Err(LegacyDatastoreImportError::SQLMapError(format!(
                    "Failed to query legacy events SQL statement: {err:?}"
                )))
            }
        };

        let mut batch: Vec<Event> = Vec::with_capacity(batch_size.min(LEGACY_IMPORT_BATCH_SIZE));
        let mut last_moment: Option<f64> = None;
        let mut total_parsed: usize = 0;
        let mut total_inserted: usize = 0;
        let mut rows_since_flush: u64 = 0;

        for row in rows {
            rows_since_flush += 1;
            match row {
                Ok((timestamp_str, duration_float, data_str, moment)) => {
                    let timestamp_str = timestamp_str.replace(' ', "T");
                    let timestamp = match DateTime::parse_from_rfc3339(&timestamp_str) {
                        Ok(timestamp) => timestamp.with_timezone(&Utc),
                        Err(err) => {
                            warn!(
                                "Skipping event with invalid timestamp {} in bucket {}: {}",
                                timestamp_str, bucket_key, err
                            );
                            continue;
                        }
                    };

                    let duration_ns = match aw_models::seconds_to_nanos(duration_float) {
                        Some(ns) => ns,
                        None => {
                            warn!(
                                "Skipping event with invalid duration {} in bucket {}",
                                duration_float, bucket_key
                            );
                            continue;
                        }
                    };

                    let data: serde_json::map::Map<String, serde_json::Value> =
                        match serde_json::from_str(&data_str) {
                            Ok(data) => data,
                            Err(err) => {
                                warn!(
                                    "Unable to parse JSON data in event from bucket {}\n{}\n{}",
                                    bucket_key, err, data_str
                                );
                                continue;
                            }
                        };

                    // Events of one moment stay in one batch, so that identical ones
                    // are counted together when looking for stored events. SQLite's
                    // moments are exact to the millisecond, so compare those: events
                    // within one millisecond come in any order.
                    if batch.len() >= batch_size && moment != last_moment {
                        let to_flush = std::mem::take(&mut batch);
                        total_inserted += insert_batch(new_ds, new_conn, &bucket.id, to_flush)?;
                        // The current row belongs to the next batch.
                        *events_done += rows_since_flush - 1;
                        rows_since_flush = 1;
                        if let Some(cb) = on_progress {
                            cb(LegacyImportProgress {
                                buckets_done,
                                buckets_total,
                                events_done: *events_done,
                                events_total,
                            });
                        }
                        info!(
                            "Legacy import progress: bucket '{}' ({}/{} buckets, {}/{} events)",
                            bucket.id, buckets_done, buckets_total, *events_done, events_total
                        );
                    }

                    batch.push(Event {
                        id: None,
                        timestamp,
                        duration: Duration::nanoseconds(duration_ns),
                        data,
                    });
                    last_moment = moment;
                    total_parsed += 1;
                }
                Err(err) if is_unreadable_column(&err) => {
                    warn!("Skipping corrupt event in bucket {}: {}", bucket_key, err);
                }
                // SQLite could not read on, so the rest of the bucket is missing:
                // not a finished import.
                Err(err) => {
                    return Err(LegacyDatastoreImportError::SQLMapError(format!(
                        "Failed to read legacy events in bucket {bucket_key}: {err}"
                    )))
                }
            }
        }

        if !batch.is_empty() || rows_since_flush > 0 {
            total_inserted += insert_batch(new_ds, new_conn, &bucket.id, batch)?;
            *events_done += rows_since_flush;
        }

        Ok((total_parsed, total_inserted))
    }

    pub fn legacy_import_with_progress(
        new_ds: &mut DatastoreInstance,
        new_conn: &Connection,
        legacy_db_path_override: Option<&str>,
        on_progress: Option<&LegacyImportProgressCallback>,
    ) -> Result<bool, LegacyDatastoreImportError> {
        legacy_import_with_batch_size(
            new_ds,
            new_conn,
            legacy_db_path_override,
            LEGACY_IMPORT_BATCH_SIZE,
            on_progress,
        )
    }

    pub(super) fn legacy_import_with_batch_size(
        new_ds: &mut DatastoreInstance,
        new_conn: &Connection,
        legacy_db_path_override: Option<&str>,
        batch_size: usize,
        on_progress: Option<&LegacyImportProgressCallback>,
    ) -> Result<bool, LegacyDatastoreImportError> {
        let batch_size = batch_size.max(1);
        let legacy_db_path = dbfile_path(legacy_db_path_override);
        info!(
            "Checking for legacy (Python aw-server) database at {}",
            legacy_db_path.display()
        );
        if !legacy_db_path.exists() {
            info!(
                "No legacy database found at {}, skipping import",
                legacy_db_path.display()
            );
            return Ok(false);
        }
        info!(
            "Found legacy database at {}, importing",
            legacy_db_path.display()
        );
        // A returned error is retried on the next launch; a panic is not. Opening
        // can fail transiently (a file another process has locked).
        let legacy_conn = Connection::open(&legacy_db_path).map_err(|err| {
            LegacyDatastoreImportError::Import(format!(
                "Unable to open legacy db file at {}: {err}",
                legacy_db_path.display()
            ))
        })?;

        let buckets = get_legacy_buckets(&legacy_conn)?;
        let buckets_total = buckets.len();
        let events_total = count_legacy_events(&legacy_conn, &buckets)?;
        let mut events_done: u64 = 0;

        info!(
            "Legacy database has {} bucket(s) and {} event(s) to import",
            buckets_total, events_total
        );
        if let Some(cb) = on_progress {
            cb(LegacyImportProgress {
                buckets_done: 0,
                buckets_total,
                events_done: 0,
                events_total,
            });
        }

        for (idx, bucket) in buckets.iter().enumerate() {
            let bucket_existed = match new_ds.create_bucket(new_conn, bucket.clone()) {
                Ok(_) => false,
                Err(DatastoreError::BucketAlreadyExists(_)) => {
                    // Another server may have created it after this one read the list.
                    if new_ds.get_bucket(&bucket.id).is_err() {
                        new_ds.reload_buckets(new_conn).map_err(|err| {
                            LegacyDatastoreImportError::Import(format!(
                                "Failed to read bucket '{}': {err:?}",
                                bucket.id
                            ))
                        })?;
                    }
                    true
                }
                Err(err) => {
                    return Err(LegacyDatastoreImportError::Import(format!(
                        "Failed to create bucket '{}': {:?}",
                        bucket.id, err
                    )));
                }
            };

            let (num_events, inserted) = import_bucket_events_batched(
                &legacy_conn,
                new_ds,
                new_conn,
                bucket,
                batch_size,
                idx,
                buckets_total,
                &mut events_done,
                events_total,
                on_progress,
            )?;

            if bucket_existed {
                info!(
                    "Bucket '{}' already existed; merged {} new event(s), skipped {} already-present event(s)",
                    bucket.id,
                    inserted,
                    num_events.saturating_sub(inserted)
                );
            } else {
                info!(
                    "Imported legacy bucket '{}' ({} events)",
                    bucket.id, num_events
                );
            }

            if let Some(cb) = on_progress {
                cb(LegacyImportProgress {
                    buckets_done: idx + 1,
                    buckets_total,
                    events_done,
                    events_total,
                });
            }
        }
        Ok(true)
    }

    /// Pins where python aw-server's database is looked for. Derived from the
    /// environment, not the `dirs` crate, so a dependency change that moves
    /// it (as #562 did on Windows) fails here instead of silently skipping
    /// the import for every migrating user. Must equal the Python side's
    /// pin: aw-core `tests/test_dirs_pinned.py` `test_peewee_db_path_is_pinned`
    /// (see also <https://docs.activitywatch.net/en/latest/directories.html>).
    #[test]
    fn test_legacy_dbfile_path_is_pinned() {
        #[cfg(windows)]
        let expected = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap())
            .join("activitywatch")
            .join("activitywatch");
        #[cfg(target_os = "macos")]
        let expected = PathBuf::from(std::env::var("HOME").unwrap())
            .join("Library/Application Support/activitywatch");
        #[cfg(target_os = "linux")]
        let expected = std::env::var("XDG_DATA_HOME")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".local/share"))
            .join("activitywatch");
        assert_eq!(
            dbfile_path(None),
            expected.join("aw-server").join("peewee-sqlite.v2.db")
        );
    }

    /* This test is disabled because it requires manual set-up of a old aw-server database
     * Can be run with:
     * cargo test --features legacy_import,legacy_import_tests */
    #[test]
    #[cfg_attr(not(feature = "legacy_import_tests"), ignore)]
    fn test_legacy_import() {
        assert!(dbfile_path(None).exists());
        let mut new_conn =
            Connection::open_in_memory().expect("Unable to open corrupt legacy db file");
        let mut ds = DatastoreInstance::new(&mut new_conn, true).unwrap();
        assert!(
            ds.ensure_legacy_import(&new_conn, None, false).unwrap(),
            "Failed to ensure legacy import"
        );
        let buckets = ds.get_buckets();
        assert!(!buckets.is_empty());
        let mut num_events = 0;
        for (bucket_id, _bucket) in buckets {
            let events = ds
                .get_events(&new_conn, &bucket_id, None, None, Some(1000))
                .unwrap();
            num_events += events.len();
        }
        assert!(num_events > 0);
    }

    #[cfg(test)]
    mod fixture_tests {
        use super::*;
        use crate::legacy_import::legacy_import;
        use serde_json::json;

        /// Creates a legacy aw-server (Python/peewee) sqlite db at `path`
        /// with the `bucketmodel`/`eventmodel` schema `get_legacy_buckets`
        /// and `get_legacy_events` expect, plus one bucket and the given
        /// events.
        fn write_fixture_legacy_db(path: &std::path::Path, events: &[(&str, f64, &str)]) {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE bucketmodel (
                    key INTEGER PRIMARY KEY,
                    id TEXT,
                    type TEXT,
                    client TEXT,
                    hostname TEXT,
                    created TEXT
                );
                CREATE TABLE eventmodel (
                    id INTEGER PRIMARY KEY,
                    bucket_id INTEGER,
                    timestamp TEXT,
                    duration REAL,
                    datastr TEXT
                );
                ",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO bucketmodel (id, type, client, hostname, created) \
                 VALUES ('aw-watcher-afk_testhost', 'afkstatus', 'aw-watcher-afk', 'testhost', '2026-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
            let bucket_key = conn.last_insert_rowid();
            for (timestamp, duration, data) in events {
                conn.execute(
                    "INSERT INTO eventmodel (bucket_id, timestamp, duration, datastr) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![bucket_key, timestamp, duration, data],
                )
                .unwrap();
            }
        }

        /// Runs an import that panics halfway.
        fn import_with_a_panic(
            ds: &mut DatastoreInstance,
            conn: &Connection,
            path: &std::path::Path,
            force: bool,
        ) {
            let on_progress: LegacyImportProgressCallback =
                std::sync::Arc::new(|_| panic!("made to panic"));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ds.ensure_legacy_import_with_progress(
                    conn,
                    path.to_str(),
                    force,
                    Some(&on_progress),
                )
            }));
            assert!(result.is_err());
        }

        fn count_events(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
                .unwrap()
        }

        fn new_datastore() -> (Connection, DatastoreInstance) {
            let conn = Connection::open_in_memory().unwrap();
            let ds = DatastoreInstance::new(&conn, true).unwrap();
            (conn, ds)
        }

        #[test]
        fn no_legacy_db_found_is_not_an_error() {
            let tmp = tempfile::tempdir().unwrap();
            let missing_path = tmp.path().join("does-not-exist.db");
            let (conn, mut ds) = new_datastore();
            let imported =
                legacy_import(&mut ds, &conn, Some(missing_path.to_str().unwrap())).unwrap();
            assert!(!imported);
            assert!(ds.get_buckets().is_empty());
        }

        #[test]
        fn imports_buckets_and_events_from_fixture_db() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(
                &legacy_path,
                &[
                    ("2026-01-01 10:00:00+00:00", 5.0, r#"{"status": "afk"}"#),
                    (
                        "2026-01-01 10:01:00+00:00",
                        10.0,
                        r#"{"status": "not-afk"}"#,
                    ),
                ],
            );
            let (conn, mut ds) = new_datastore();
            let imported =
                legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap())).unwrap();
            assert!(imported);

            let buckets = ds.get_buckets();
            assert_eq!(buckets.len(), 1);
            let bucket_id = buckets.keys().next().unwrap().clone();
            assert_eq!(bucket_id, "aw-watcher-afk_testhost");

            let events = ds.get_events(&conn, &bucket_id, None, None, None).unwrap();
            assert_eq!(events.len(), 2);
        }

        #[test]
        fn bucket_creation_failure_returns_import_error() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let (conn, mut ds) = new_datastore();
            // A missing destination table fails bucket creation without being
            // classified as BucketAlreadyExists (as a constraint error would).
            conn.execute_batch("DROP TABLE buckets;").unwrap();

            let result = legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap()));
            match result {
                Err(LegacyDatastoreImportError::Import(message)) => {
                    assert!(message.contains("Failed to create bucket 'aw-watcher-afk_testhost'"));
                    assert!(message.contains("no such table: buckets"));
                }
                other => panic!("expected a returned bucket creation error, got {other:?}"),
            }
        }

        fn assert_event_insertion_failure_returns_import_error(existing_bucket: bool) {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let (conn, mut ds) = new_datastore();
            if existing_bucket {
                let legacy_conn = Connection::open(&legacy_path).unwrap();
                let bucket = get_legacy_buckets(&legacy_conn).unwrap().remove(0);
                ds.create_bucket(&conn, bucket).unwrap();
            }
            conn.execute_batch(
                "CREATE TRIGGER fail_event_insert BEFORE INSERT ON events
                 BEGIN SELECT RAISE(ABORT, 'injected event write failure'); END;",
            )
            .unwrap();

            let result = legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap()));
            match result {
                Err(LegacyDatastoreImportError::Import(message)) => {
                    assert!(
                        message.contains(
                            "Failed to insert events to bucket 'aw-watcher-afk_testhost'"
                        ),
                        "{message}"
                    );
                    assert!(
                        message.contains("injected event write failure"),
                        "{message}"
                    );
                }
                other => panic!("expected a returned event insertion error, got {other:?}"),
            }
            assert!(ds
                .get_events(&conn, "aw-watcher-afk_testhost", None, None, None)
                .unwrap()
                .is_empty());
        }

        #[test]
        fn event_insertion_failure_in_new_bucket_returns_import_error() {
            assert_event_insertion_failure_returns_import_error(false);
        }

        #[test]
        fn event_insertion_failure_in_existing_bucket_returns_import_error() {
            assert_event_insertion_failure_returns_import_error(true);
        }

        #[test]
        fn datastore_remains_importable_after_failed_event_insertion() {
            // Pins the recovery contract: a failed import returns Err without
            // leaving the datastore in a state where a later import cannot
            // succeed. Retry takes the bucket-already-exists merge path.
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let (conn, mut ds) = new_datastore();
            conn.execute_batch(
                "CREATE TRIGGER fail_event_insert BEFORE INSERT ON events
                 BEGIN SELECT RAISE(ABORT, 'injected event write failure'); END;",
            )
            .unwrap();

            let result = legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap()));
            assert!(
                matches!(result, Err(LegacyDatastoreImportError::Import(_))),
                "expected a returned import error, got {result:?}"
            );

            conn.execute_batch("DROP TRIGGER fail_event_insert;")
                .unwrap();
            let retried = legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap()));
            assert!(retried.is_ok(), "retry import failed: {retried:?}");
            let events = ds
                .get_events(&conn, "aw-watcher-afk_testhost", None, None, None)
                .unwrap();
            assert_eq!(events.len(), 1, "expected the event after retry");
        }

        #[test]
        fn legacy_dbpath_override_is_honored_over_default_location() {
            // Regression guard for #546: without an override, a custom
            // location (e.g. a testing fixture, or a non-default XDG data
            // dir) is silently never found.
            let tmp = tempfile::tempdir().unwrap();
            let custom_path = tmp.path().join("custom-name.db");
            write_fixture_legacy_db(&custom_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let (conn, mut ds) = new_datastore();
            let imported =
                legacy_import(&mut ds, &conn, Some(custom_path.to_str().unwrap())).unwrap();
            assert!(imported);
            assert_eq!(ds.get_buckets().len(), 1);
        }

        #[test]
        fn forced_reimport_into_existing_bucket_is_idempotent() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(
                &legacy_path,
                &[
                    ("2026-01-01 10:00:00+00:00", 5.0, r#"{"status": "afk"}"#),
                    (
                        "2026-01-01 10:01:00+00:00",
                        10.0,
                        r#"{"status": "not-afk"}"#,
                    ),
                ],
            );
            let (conn, mut ds) = new_datastore();
            assert!(legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap())).unwrap());

            // Simulates `aw-server --import-legacy` run again on a datastore
            // that already imported this exact legacy db: must not panic on
            // BucketAlreadyExists, and must not duplicate events.
            assert!(legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap())).unwrap());

            let bucket_id = ds.get_buckets().keys().next().unwrap().clone();
            let events = ds.get_events(&conn, &bucket_id, None, None, None).unwrap();
            assert_eq!(events.len(), 2, "re-import must not duplicate events");
        }

        #[test]
        fn forced_reimport_merges_only_new_events() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(
                &legacy_path,
                &[("2026-01-01 10:00:00+00:00", 5.0, r#"{"n": 1}"#)],
            );
            let (conn, mut ds) = new_datastore();
            assert!(legacy_import(&mut ds, &conn, Some(legacy_path.to_str().unwrap())).unwrap());

            // A later legacy export of the same bucket, with one new event
            // added alongside the one already imported.
            let legacy_path_v2 = tmp.path().join("legacy-v2.db");
            write_fixture_legacy_db(
                &legacy_path_v2,
                &[
                    ("2026-01-01 10:00:00+00:00", 5.0, r#"{"n": 1}"#),
                    ("2026-01-01 10:05:00+00:00", 5.0, r#"{"n": 2}"#),
                ],
            );
            assert!(legacy_import(&mut ds, &conn, Some(legacy_path_v2.to_str().unwrap())).unwrap());

            let bucket_id = ds.get_buckets().keys().next().unwrap().clone();
            let events = ds.get_events(&conn, &bucket_id, None, None, None).unwrap();
            assert_eq!(
                events.len(),
                2,
                "only the genuinely new event should be merged in"
            );
        }

        #[test]
        fn batched_import_reports_progress_and_imports_all_events() {
            use std::sync::{Arc, Mutex};

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy-multi.db");
            let conn_legacy = Connection::open(&legacy_path).unwrap();
            conn_legacy
                .execute_batch(
                    "
                    CREATE TABLE bucketmodel (
                        key INTEGER PRIMARY KEY,
                        id TEXT,
                        type TEXT,
                        client TEXT,
                        hostname TEXT,
                        created TEXT
                    );
                    CREATE TABLE eventmodel (
                        id INTEGER PRIMARY KEY,
                        bucket_id INTEGER,
                        timestamp TEXT,
                        duration REAL,
                        datastr TEXT
                    );
                    INSERT INTO bucketmodel (key, id, type, client, hostname, created) VALUES
                        (1, 'bucket-a', 'test', 'client', 'host', '2026-01-01T00:00:00+00:00'),
                        (2, 'bucket-b', 'test', 'client', 'host', '2026-01-01T00:00:00+00:00');
                    INSERT INTO eventmodel (bucket_id, timestamp, duration, datastr) VALUES
                        (1, '2026-01-01 10:00:00+00:00', 1.0, '{\"n\": 1}'),
                        (1, '2026-01-01 10:01:00+00:00', 1.0, '{\"n\": 2}'),
                        (1, '2026-01-01 10:02:00+00:00', 1.0, '{\"n\": 3}'),
                        (1, '2026-01-01 10:03:00+00:00', 1.0, '{\"n\": 4}'),
                        (1, '2026-01-01 10:04:00+00:00', 1.0, '{\"n\": 5}'),
                        (2, '2026-01-01 11:00:00+00:00', 2.0, '{\"n\": 6}'),
                        (2, '2026-01-01 11:01:00+00:00', 2.0, '{\"n\": 7}');
                    ",
                )
                .unwrap();

            let (conn, mut ds) = new_datastore();
            let updates = Arc::new(Mutex::new(Vec::new()));
            let updates_cb = Arc::clone(&updates);
            let cb: LegacyImportProgressCallback = Arc::new(move |p| {
                updates_cb.lock().unwrap().push(p);
            });

            assert!(legacy_import_with_batch_size(
                &mut ds,
                &conn,
                Some(legacy_path.to_str().unwrap()),
                2,
                Some(&cb),
            )
            .unwrap());

            assert_eq!(
                ds.get_events(&conn, "bucket-a", None, None, None)
                    .unwrap()
                    .len(),
                5
            );
            assert_eq!(
                ds.get_events(&conn, "bucket-b", None, None, None)
                    .unwrap()
                    .len(),
                2
            );

            let snapshots = updates.lock().unwrap();
            assert_eq!(
                snapshots.first().unwrap(),
                &LegacyImportProgress {
                    buckets_done: 0,
                    buckets_total: 2,
                    events_done: 0,
                    events_total: 7,
                }
            );
            assert_eq!(
                snapshots.last().unwrap(),
                &LegacyImportProgress {
                    buckets_done: 2,
                    buckets_total: 2,
                    events_done: 7,
                    events_total: 7,
                }
            );
            // Batch size 2 over 5 events in bucket-a must emit intermediate
            // progress before bucket-a finishes.
            assert!(
                snapshots
                    .iter()
                    .any(|p| p.buckets_done == 0 && p.events_done == 2),
                "expected intermediate batch progress, got: {snapshots:?}"
            );
            for pair in snapshots.windows(2) {
                assert!(pair[1].events_done >= pair[0].events_done);
                assert!(pair[1].buckets_done >= pair[0].buckets_done);
            }
        }

        #[test]
        fn interrupted_import_resumes_on_next_launch_without_duplicates() {
            use std::sync::{Arc, Mutex};

            use crate::{
                Datastore, LegacyImportOptions, LEGACY_IMPORT_STATE_DONE,
                LEGACY_IMPORT_STATE_IN_PROGRESS, LEGACY_IMPORT_STATE_KEY,
            };

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            let target_path = tmp.path().join("target.db");

            // Legacy DB with 2 buckets and 5 events total.
            let conn_legacy = Connection::open(&legacy_path).unwrap();
            conn_legacy
                .execute_batch(
                    "
                    CREATE TABLE bucketmodel (
                        key INTEGER PRIMARY KEY,
                        id TEXT,
                        type TEXT,
                        client TEXT,
                        hostname TEXT,
                        created TEXT
                    );
                    CREATE TABLE eventmodel (
                        id INTEGER PRIMARY KEY,
                        bucket_id INTEGER,
                        timestamp TEXT,
                        duration REAL,
                        datastr TEXT
                    );
                    INSERT INTO bucketmodel (key, id, type, client, hostname, created) VALUES
                        (1, 'bucket-a', 'test', 'client', 'host', '2026-01-01T00:00:00+00:00'),
                        (2, 'bucket-b', 'test', 'client', 'host', '2026-01-01T00:00:00+00:00');
                    INSERT INTO eventmodel (bucket_id, timestamp, duration, datastr) VALUES
                        (1, '2026-01-01 10:00:00+00:00', 1.0, '{\"n\": 1}'),
                        (1, '2026-01-01 10:01:00+00:00', 1.0, '{\"n\": 2}'),
                        (1, '2026-01-01 10:02:00+00:00', 1.0, '{\"n\": 3}'),
                        (2, '2026-01-01 11:00:00+00:00', 2.0, '{\"n\": 4}'),
                        (2, '2026-01-01 11:01:00+00:00', 2.0, '{\"n\": 5}');
                    ",
                )
                .unwrap();

            // Simulate a process killed mid-import: target.db already exists,
            // bucket-a has only 2 of its 3 events, bucket-b is missing, and
            // legacy_import_state is still "in_progress".
            {
                let conn = Connection::open(&target_path).unwrap();
                let mut ds = DatastoreInstance::new(&conn, true).unwrap();
                ds.insert_key_value(
                    &conn,
                    LEGACY_IMPORT_STATE_KEY,
                    LEGACY_IMPORT_STATE_IN_PROGRESS,
                )
                .unwrap();
                ds.create_bucket(
                    &conn,
                    Bucket {
                        bid: None,
                        id: "bucket-a".to_string(),
                        _type: "test".to_string(),
                        client: "client".to_string(),
                        hostname: "host".to_string(),
                        created: Some(
                            DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
                                .unwrap()
                                .with_timezone(&Utc),
                        ),
                        data: json_map! {},
                        events: None,
                        last_updated: None,
                        metadata: BucketMetadata {
                            start: None,
                            end: None,
                        },
                    },
                )
                .unwrap();
                let partial_events = vec![
                    Event {
                        id: None,
                        timestamp: DateTime::parse_from_rfc3339("2026-01-01T10:00:00+00:00")
                            .unwrap()
                            .with_timezone(&Utc),
                        duration: Duration::seconds(1),
                        data: json_map! {"n": 1},
                    },
                    Event {
                        id: None,
                        timestamp: DateTime::parse_from_rfc3339("2026-01-01T10:01:00+00:00")
                            .unwrap()
                            .with_timezone(&Utc),
                        duration: Duration::seconds(1),
                        data: json_map! {"n": 2},
                    },
                ];
                ds.insert_events(&conn, "bucket-a", partial_events).unwrap();
            }

            // Relaunch with force=false: must detect "in_progress", resume,
            // dedup bucket-a, import bucket-b, and mark "done".
            let progress = Arc::new(Mutex::new(Vec::new()));
            let progress_cb = Arc::clone(&progress);
            {
                let ds = Datastore::new_with_legacy_import_opts(
                    target_path.to_str().unwrap().into(),
                    LegacyImportOptions {
                        enabled: true,
                        force: false,
                        db_path_override: Some(legacy_path.to_str().unwrap().into()),
                        on_progress: Some(Arc::new(move |p| {
                            progress_cb.lock().unwrap().push(p);
                        })),
                    },
                );
                assert_eq!(ds.get_event_count("bucket-a", None, None).unwrap(), 3);
                assert_eq!(ds.get_event_count("bucket-b", None, None).unwrap(), 2);
                assert_eq!(
                    ds.get_key_value(LEGACY_IMPORT_STATE_KEY).unwrap(),
                    LEGACY_IMPORT_STATE_DONE
                );
            }
            assert_eq!(
                progress.lock().unwrap().last().unwrap(),
                &LegacyImportProgress {
                    buckets_done: 2,
                    buckets_total: 2,
                    events_done: 5,
                    events_total: 5,
                }
            );

            // Next launch with force=false: marker is "done", so import is skipped.
            let second_progress = Arc::new(Mutex::new(Vec::new()));
            let second_progress_cb = Arc::clone(&second_progress);
            {
                let ds = Datastore::new_with_legacy_import_opts(
                    target_path.to_str().unwrap().into(),
                    LegacyImportOptions {
                        enabled: true,
                        force: false,
                        db_path_override: Some(legacy_path.to_str().unwrap().into()),
                        on_progress: Some(Arc::new(move |p| {
                            second_progress_cb.lock().unwrap().push(p);
                        })),
                    },
                );
                assert_eq!(ds.get_event_count("bucket-a", None, None).unwrap(), 3);
                assert_eq!(ds.get_event_count("bucket-b", None, None).unwrap(), 2);
            }
            assert!(
                second_progress.lock().unwrap().is_empty(),
                "completed import must not re-run on subsequent launch"
            );
        }

        #[test]
        fn import_is_refused_when_the_in_progress_marker_cannot_be_written() {
            use crate::LEGACY_IMPORT_STATE_KEY;

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let (conn, mut ds) = new_datastore();
            // A write failure on the marker (e.g. a locked database) must stop the
            // import: batches committed without a marker could never be resumed.
            conn.execute_batch("PRAGMA query_only = ON;").unwrap();

            let result = ds.ensure_legacy_import(&conn, Some(legacy_path.to_str().unwrap()), false);
            assert!(result.is_err());
            conn.execute_batch("PRAGMA query_only = OFF;").unwrap();
            assert!(ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).is_err());
            let bucket_rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM buckets", [], |row| row.get(0))
                .unwrap();
            assert_eq!(bucket_rows, 0);
        }

        #[test]
        fn interrupted_import_stays_pending_while_its_source_is_missing() {
            use crate::{
                LEGACY_IMPORT_STATE_DONE, LEGACY_IMPORT_STATE_IN_PROGRESS, LEGACY_IMPORT_STATE_KEY,
            };

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let missing = tmp.path().join("not-here.db");
            let (conn, ds) = new_datastore();
            ds.insert_key_value(
                &conn,
                LEGACY_IMPORT_STATE_KEY,
                LEGACY_IMPORT_STATE_IN_PROGRESS,
            )
            .unwrap();
            let mut ds = DatastoreInstance::new(&conn, false).unwrap();

            // Relaunch without the `--legacy-dbpath` the interrupted run used.
            let result = ds.ensure_legacy_import(&conn, Some(missing.to_str().unwrap()), false);
            assert_eq!(result, Ok(false));
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                LEGACY_IMPORT_STATE_IN_PROGRESS
            );

            // A later launch that can find the source still resumes.
            let result = ds.ensure_legacy_import(&conn, Some(legacy_path.to_str().unwrap()), false);
            assert_eq!(result, Ok(true));
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                LEGACY_IMPORT_STATE_DONE
            );
        }

        #[test]
        fn panicking_import_is_not_retried_on_the_next_launch() {
            use crate::{LEGACY_IMPORT_STATE_FAILED, LEGACY_IMPORT_STATE_KEY};

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[]);
            let legacy = legacy_path.to_str().unwrap();
            let (conn, mut ds) = new_datastore();

            import_with_a_panic(&mut ds, &conn, &legacy_path, false);
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                LEGACY_IMPORT_STATE_FAILED
            );

            // Next launch: the datastore is no longer fresh and must skip the import
            // instead of panicking again.
            let mut relaunched = DatastoreInstance::new(&conn, false).unwrap();
            assert_eq!(
                relaunched.ensure_legacy_import(&conn, Some(legacy), false),
                Ok(false)
            );
        }

        #[test]
        fn returned_error_is_retried_then_fails_after_the_attempt_limit() {
            use crate::{
                LEGACY_IMPORT_MAX_ATTEMPTS, LEGACY_IMPORT_STATE_FAILED,
                LEGACY_IMPORT_STATE_IN_PROGRESS, LEGACY_IMPORT_STATE_KEY,
            };

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let legacy = legacy_path.to_str().unwrap();
            let (conn, mut ds) = new_datastore();
            // Every attempt returns an error (no destination `buckets` table).
            conn.execute_batch("DROP TABLE buckets;").unwrap();

            for failures in 1..LEGACY_IMPORT_MAX_ATTEMPTS {
                assert!(ds.ensure_legacy_import(&conn, Some(legacy), false).is_err());
                // first_init is false after the first call, so only the marker
                // can request the retry on the following ones.
                assert_eq!(
                    ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                    format!("{LEGACY_IMPORT_STATE_IN_PROGRESS}:{failures}")
                );
            }
            assert!(ds.ensure_legacy_import(&conn, Some(legacy), false).is_err());
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                LEGACY_IMPORT_STATE_FAILED
            );
            // Out of attempts: a later launch skips instead of failing again.
            assert_eq!(
                ds.ensure_legacy_import(&conn, Some(legacy), false),
                Ok(false)
            );
        }

        #[test]
        fn temporary_error_resumes_on_the_next_launch() {
            use crate::{LEGACY_IMPORT_STATE_DONE, LEGACY_IMPORT_STATE_KEY};

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let legacy = legacy_path.to_str().unwrap();
            let (conn, mut ds) = new_datastore();
            // The destination is unusable for this launch.
            conn.execute_batch("ALTER TABLE buckets RENAME TO buckets_away;")
                .unwrap();
            assert!(ds.ensure_legacy_import(&conn, Some(legacy), false).is_err());

            // The next launch finds the table again and finishes the import.
            conn.execute_batch("ALTER TABLE buckets_away RENAME TO buckets;")
                .unwrap();
            let mut relaunched = DatastoreInstance::new(&conn, false).unwrap();
            assert_eq!(
                relaunched.ensure_legacy_import(&conn, Some(legacy), false),
                Ok(true)
            );
            assert_eq!(
                relaunched
                    .get_key_value(&conn, LEGACY_IMPORT_STATE_KEY)
                    .unwrap(),
                LEGACY_IMPORT_STATE_DONE
            );
        }

        #[test]
        fn empty_datastore_without_a_marker_does_not_get_deleted_history_back() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            // An install from before the marker existed: initialized, no buckets
            // because the user deleted them, and no `legacy_import_state`.
            let (conn, _) = new_datastore();
            let mut ds = DatastoreInstance::new(&conn, false).unwrap();

            let result = ds.ensure_legacy_import(&conn, Some(legacy_path.to_str().unwrap()), false);
            assert_eq!(result, Ok(false));
            assert!(ds.get_buckets().is_empty());
        }

        #[test]
        fn resume_reads_the_source_the_interrupted_import_started_with() {
            use crate::{
                LEGACY_IMPORT_SOURCE_KEY, LEGACY_IMPORT_STATE_DONE, LEGACY_IMPORT_STATE_KEY,
            };

            let tmp = tempfile::tempdir().unwrap();
            let archive = tmp.path().join("archive.db");
            write_fixture_legacy_db(&archive, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let other = tmp.path().join("other.db");
            write_fixture_legacy_db(&other, &[("2026-02-01 10:00:00+00:00", 5.0, "{}")]);
            let (conn, ds) = new_datastore();
            // State left by a run started with `--legacy-dbpath archive.db`.
            ds.insert_key_value(&conn, LEGACY_IMPORT_SOURCE_KEY, archive.to_str().unwrap())
                .unwrap();
            ds.insert_key_value(&conn, LEGACY_IMPORT_STATE_KEY, "in_progress")
                .unwrap();
            let mut ds = DatastoreInstance::new(&conn, false).unwrap();

            // Relaunch with a different override: the archive is still the source.
            let result = ds.ensure_legacy_import(&conn, Some(other.to_str().unwrap()), false);
            assert_eq!(result, Ok(true));
            let events = ds
                .get_events(&conn, "aw-watcher-afk_testhost", None, None, None)
                .unwrap();
            assert_eq!(events.len(), 1);
            // archive.db's event (January), not other.db's (February).
            assert_eq!(events[0].timestamp.format("%Y-%m").to_string(), "2026-01");
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                LEGACY_IMPORT_STATE_DONE
            );
        }

        #[test]
        fn relative_legacy_dbpath_is_recorded_as_an_absolute_source() {
            use crate::LEGACY_IMPORT_SOURCE_KEY;

            // `--legacy-dbpath archive.db`, then a resume from another directory:
            // the recorded source must not depend on the working directory.
            let cwd = std::env::current_dir().unwrap();
            // Next to the test binary: writable even when the source tree is not, and
            // on Windows on the same drive, without which no relative path exists.
            let exe = std::env::current_exe().unwrap();
            let tmp = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
            let archive = tmp.path().join("archive.db");
            write_fixture_legacy_db(&archive, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            let (levels_up, shared) = cwd
                .ancestors()
                .enumerate()
                .find(|(_, dir)| archive.starts_with(dir))
                .unwrap();
            let relative: PathBuf = std::iter::repeat_n("..", levels_up)
                .collect::<PathBuf>()
                .join(archive.strip_prefix(shared).unwrap());
            assert!(relative.is_relative());
            // The same file spelled differently must record the same source.
            let dotted = format!("./{}", relative.display());

            let mut recorded_sources = Vec::new();
            for spelling in [relative.to_str().unwrap(), dotted.as_str()] {
                let (conn, mut ds) = new_datastore();
                let result = ds.ensure_legacy_import(&conn, Some(spelling), false);
                assert_eq!(result, Ok(true));
                recorded_sources.push(ds.get_key_value(&conn, LEGACY_IMPORT_SOURCE_KEY).unwrap());
            }
            assert_eq!(recorded_sources[0], recorded_sources[1]);
            assert_eq!(
                std::path::Path::new(&recorded_sources[0]),
                archive.canonicalize().unwrap().as_path()
            );
        }

        #[test]
        fn forced_import_of_another_file_leaves_the_unfinished_import_pending() {
            use crate::{
                LEGACY_IMPORT_SOURCE_KEY, LEGACY_IMPORT_STATE_IN_PROGRESS, LEGACY_IMPORT_STATE_KEY,
            };

            let tmp = tempfile::tempdir().unwrap();
            let archive = tmp.path().join("archive.db");
            let other = tmp.path().join("other.db");
            write_fixture_legacy_db(&other, &[("2026-02-01 10:00:00+00:00", 5.0, "{}")]);
            let (conn, ds) = new_datastore();
            ds.insert_key_value(&conn, LEGACY_IMPORT_SOURCE_KEY, archive.to_str().unwrap())
                .unwrap();
            ds.insert_key_value(&conn, LEGACY_IMPORT_STATE_KEY, "in_progress")
                .unwrap();
            let mut ds = DatastoreInstance::new(&conn, false).unwrap();

            let result = ds.ensure_legacy_import(&conn, Some(other.to_str().unwrap()), true);
            assert_eq!(result, Ok(true));
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                LEGACY_IMPORT_STATE_IN_PROGRESS
            );
        }

        #[test]
        fn failed_forced_import_of_another_file_keeps_the_pending_retries() {
            use crate::{LEGACY_IMPORT_SOURCE_KEY, LEGACY_IMPORT_STATE_KEY};

            let tmp = tempfile::tempdir().unwrap();
            let archive = tmp.path().join("archive.db");
            let garbage = tmp.path().join("garbage.db");
            std::fs::write(&garbage, b"not a sqlite database, long enough to be read").unwrap();
            let (conn, ds) = new_datastore();
            ds.insert_key_value(&conn, LEGACY_IMPORT_SOURCE_KEY, archive.to_str().unwrap())
                .unwrap();
            ds.insert_key_value(&conn, LEGACY_IMPORT_STATE_KEY, "in_progress")
                .unwrap();
            let mut ds = DatastoreInstance::new(&conn, false).unwrap();

            for _ in 0..crate::LEGACY_IMPORT_MAX_ATTEMPTS {
                let result = ds.ensure_legacy_import(&conn, Some(garbage.to_str().unwrap()), true);
                assert_eq!(result, Err(()));
            }
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                "in_progress"
            );
        }

        #[test]
        fn panicking_forced_import_of_another_file_keeps_the_unfinished_import() {
            use crate::{LEGACY_IMPORT_SOURCE_KEY, LEGACY_IMPORT_STATE_KEY};

            let tmp = tempfile::tempdir().unwrap();
            let archive = tmp.path().join("archive.db");
            let broken = tmp.path().join("broken.db");
            write_fixture_legacy_db(&broken, &[]);
            let (conn, ds) = new_datastore();
            ds.insert_key_value(&conn, LEGACY_IMPORT_SOURCE_KEY, archive.to_str().unwrap())
                .unwrap();
            ds.insert_key_value(&conn, LEGACY_IMPORT_STATE_KEY, "in_progress")
                .unwrap();
            let mut ds = DatastoreInstance::new(&conn, false).unwrap();

            import_with_a_panic(&mut ds, &conn, &broken, true);
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                "in_progress"
            );
        }

        #[test]
        fn unreadable_events_are_skipped_and_the_rest_is_imported() {
            use crate::{LEGACY_IMPORT_STATE_DONE, LEGACY_IMPORT_STATE_KEY};

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(
                &legacy_path,
                &[
                    ("2026-01-01 10:00:00+00:00", 5.0, "{}"),
                    ("not-a-timestamp", 5.0, "{}"),
                    ("2026-01-01 11:00:00+00:00", 5.0, "{}"),
                    ("2026-01-01 12:00:00+00:00", 5.0, "{}"),
                ],
            );
            let legacy_conn = Connection::open(&legacy_path).unwrap();
            legacy_conn
                .execute(
                    "UPDATE eventmodel SET duration = NULL WHERE timestamp LIKE '% 11:%'",
                    [],
                )
                .unwrap();
            drop(legacy_conn);

            let (conn, mut ds) = new_datastore();
            let result = ds.ensure_legacy_import(&conn, Some(legacy_path.to_str().unwrap()), false);
            assert_eq!(result, Ok(true));
            assert_eq!(
                ds.get_key_value(&conn, LEGACY_IMPORT_STATE_KEY).unwrap(),
                LEGACY_IMPORT_STATE_DONE
            );
            let events = ds
                .get_events(&conn, "aw-watcher-afk_testhost", None, None, None)
                .unwrap();
            assert_eq!(events.len(), 2);
        }

        #[test]
        fn reimport_does_not_double_events_with_a_negative_duration() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(
                &legacy_path,
                &[
                    ("2026-01-01 10:00:00+00:00", -5.0, "{}"),
                    ("2026-01-01 11:00:00+00:00", 5.0, "{}"),
                ],
            );
            let legacy = legacy_path.to_str().unwrap();
            let (conn, mut ds) = new_datastore();
            for _ in 0..2 {
                assert_eq!(ds.ensure_legacy_import(&conn, Some(legacy), true), Ok(true));
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(count, 2);
            }
        }

        #[test]
        fn a_second_server_during_the_import_stores_nothing_twice() {
            use std::sync::{Arc, Mutex};

            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(
                &legacy_path,
                &[
                    ("2026-01-01 10:00:00+00:00", 5.0, "{}"),
                    ("2026-01-01 11:00:00+00:00", 5.0, "{}"),
                    ("2026-01-01 12:00:00+00:00", 5.0, "{}"),
                    ("2026-01-01 13:00:00+00:00", 5.0, "{}"),
                ],
            );
            Connection::open(&legacy_path)
                .unwrap()
                .execute_batch(
                    "INSERT INTO bucketmodel (key, id, type, client, hostname) \
                         VALUES (2, 'second', 't', 'c', 'h');
                     INSERT INTO eventmodel (bucket_id, timestamp, duration, datastr) \
                         VALUES (2, '2026-01-01 10:00:00+00:00', 5.0, '{}');",
                )
                .unwrap();
            let legacy = legacy_path.to_str().unwrap().to_string();

            // Both open the new database before either has created a bucket.
            let new_path = tmp.path().join("new.db");
            let conn = Connection::open(&new_path).unwrap();
            let mut ds = DatastoreInstance::new(&conn, true).unwrap();
            let other_conn = Connection::open(&new_path).unwrap();
            let other_ds = DatastoreInstance::new(&other_conn, true).unwrap();

            // The other server does its whole import after the first batch of this one.
            let other = Mutex::new(Some((other_conn, other_ds)));
            let other_legacy = legacy.clone();
            let on_progress: LegacyImportProgressCallback = Arc::new(move |p| {
                if p.events_done == 0 {
                    return;
                }
                if let Some((conn, mut ds)) = other.lock().unwrap().take() {
                    legacy_import_with_batch_size(&mut ds, &conn, Some(&other_legacy), 2, None)
                        .unwrap();
                    assert_eq!(count_events(&conn), 5);
                }
            });
            legacy_import_with_batch_size(&mut ds, &conn, Some(&legacy), 2, Some(&on_progress))
                .unwrap();
            assert_eq!(count_events(&conn), 5);
        }

        #[test]
        fn identical_events_survive_an_interrupted_import() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            let same = ("2026-01-01 11:00:00+00:00", 5.0, "{}");
            write_fixture_legacy_db(
                &legacy_path,
                &[
                    ("2026-01-01 10:00:00+00:00", 5.0, "{}"),
                    same,
                    same,
                    ("2026-01-01 12:00:00+00:00", 5.0, "{}"),
                ],
            );
            let legacy = legacy_path.to_str();
            let (conn, mut ds) = new_datastore();
            // Batches of two would separate the identical events.
            let on_progress: LegacyImportProgressCallback = std::sync::Arc::new(|p| {
                assert_eq!(p.events_done, 0, "interrupted after the first batch");
            });
            let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                legacy_import_with_batch_size(&mut ds, &conn, legacy, 2, Some(&on_progress))
            }));
            assert!(interrupted.is_err());
            assert_eq!(count_events(&conn), 3);

            for _ in 0..2 {
                legacy_import_with_batch_size(&mut ds, &conn, legacy, 2, None).unwrap();
                assert_eq!(count_events(&conn), 4);
            }
        }

        #[test]
        fn identical_events_written_differently_are_all_imported() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            // The first and the last are the same moment. Sorted as text, the
            // other one comes between them and batches of two separate them.
            write_fixture_legacy_db(
                &legacy_path,
                &[
                    ("2026-01-01 12:00:00+02:00", 5.0, "{}"),
                    ("2026-01-01 11:00:00+00:00", 5.0, "{}"),
                    ("2026-01-01 10:00:00+00:00", 5.0, "{}"),
                ],
            );
            let (conn, mut ds) = new_datastore();
            for _ in 0..2 {
                legacy_import_with_batch_size(&mut ds, &conn, legacy_path.to_str(), 2, None)
                    .unwrap();
                assert_eq!(count_events(&conn), 3);
            }
        }

        #[test]
        fn a_damaged_bucket_row_does_not_stop_the_import() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            Connection::open(&legacy_path)
                .unwrap()
                .execute_batch(
                    "UPDATE bucketmodel SET client = NULL, created = 'never';
                     INSERT INTO bucketmodel (key, id, type, client, hostname) \
                         VALUES (2, NULL, 't', 'c', 'h');",
                )
                .unwrap();
            let (conn, mut ds) = new_datastore();
            assert_eq!(
                ds.ensure_legacy_import(&conn, legacy_path.to_str(), false),
                Ok(true)
            );
            assert_eq!(count_events(&conn), 1);
            let buckets = ds.get_buckets();
            assert_eq!(buckets.len(), 1);
            assert_eq!(buckets["aw-watcher-afk_testhost"].client, "unknown");
        }

        #[test]
        fn progress_total_ignores_events_of_deleted_and_unreadable_buckets() {
            let tmp = tempfile::tempdir().unwrap();
            let legacy_path = tmp.path().join("legacy.db");
            write_fixture_legacy_db(&legacy_path, &[("2026-01-01 10:00:00+00:00", 5.0, "{}")]);
            // peewee does not enforce the foreign key: events outlive their bucket.
            let legacy_conn = Connection::open(&legacy_path).unwrap();
            legacy_conn
                .execute(
                    "INSERT INTO eventmodel (bucket_id, timestamp, duration, datastr) \
                     VALUES (999, '2026-01-01 11:00:00+00:00', 1.0, '{}')",
                    [],
                )
                .unwrap();
            // A bucket without a name is skipped, and its events with it.
            legacy_conn
                .execute_batch(
                    "INSERT INTO bucketmodel (key, id) VALUES (2, NULL);
                     INSERT INTO eventmodel (bucket_id, timestamp, duration, datastr) \
                         VALUES (2, '2026-01-01 12:00:00+00:00', 1.0, '{}');",
                )
                .unwrap();
            drop(legacy_conn);

            let (conn, mut ds) = new_datastore();
            let progress = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = progress.clone();
            let callback: crate::LegacyImportProgressCallback =
                std::sync::Arc::new(move |p| sink.lock().unwrap().push(p));
            let imported = ds.ensure_legacy_import_with_progress(
                &conn,
                Some(legacy_path.to_str().unwrap()),
                false,
                Some(&callback),
            );
            assert_eq!(imported, Ok(true));
            let last = progress.lock().unwrap().last().cloned().unwrap();
            assert_eq!(last.events_total, 1);
            assert_eq!(last.events_done, last.events_total);
        }
    }
}

#[cfg(target_os = "android")]
mod import {
    use super::{LegacyDatastoreImportError, LegacyImportProgressCallback};
    use crate::datastore::DatastoreInstance;
    use rusqlite::Connection;

    pub fn legacy_import_with_progress(
        _new_ds: &mut DatastoreInstance,
        _new_conn: &Connection,
        _legacy_db_path_override: Option<&str>,
        _on_progress: Option<&LegacyImportProgressCallback>,
    ) -> Result<bool, LegacyDatastoreImportError> {
        info!("Legacy import is not supported on Android, skipping");
        Ok(false)
    }
}
