use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::DateTime;
use chrono::Duration;
use chrono::Utc;

use rusqlite::Connection;

use serde_json::value::Value;

use aw_models::Bucket;
use aw_models::BucketMetadata;
use aw_models::Event;

use rusqlite::params;
use rusqlite::types::ToSql;
use rusqlite::OptionalExtension;

use super::DatastoreError;

/// Bucket names of old Android versions, see `migrate_test_bucket_names`.
pub(crate) const OLD_ANDROID_PREFIX: &str = "aw-watcher-android-test";
pub(crate) const NEW_ANDROID_PREFIX: &str = "aw-watcher-android";

fn _get_db_version(conn: &Connection) -> i32 {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

/// Infer the schema version of a populated database whose `user_version` is 0.
///
/// `sqlite3 .dump` (the documented corruption-recovery path) does not carry
/// `PRAGMA user_version`, so a restored database reports 0 even though its
/// tables exist. Re-running the v0 migrations on it panics (duplicate column,
/// table already exists). Returns 0 for a genuinely empty database.
pub(crate) fn _infer_db_version(conn: &Connection) -> i32 {
    let has = |kind: &str, name: &str| -> bool {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2",
            params![kind, name],
            |_| Ok(()),
        )
        .is_ok()
    };
    if !has("table", "buckets") || !has("table", "events") {
        return 0;
    }
    let has_column = |col: &str| -> bool {
        conn.query_row(
            "SELECT 1 FROM pragma_table_info('buckets') WHERE name = ?1",
            params![col],
            |_| Ok(()),
        )
        .is_ok()
    };
    if !has_column("data") && !has_column("data_deprecated") {
        return 1;
    }
    if !has_column("data_deprecated") {
        return 2;
    }
    if !has("table", "key_value") {
        return 3;
    }
    if has("index", "events_bucketrow_endtime_starttime_index") {
        6
    } else if has("index", "events_bucketrow_starttime_endtime_index") {
        5
    } else {
        4
    }
}

/*
 * ### Database version changelog ###
 * 0: Uninitialized database
 * 1: Initialized database
 * 2: Added 'data' field to 'buckets' table
 * 3: see: https://github.com/ActivityWatch/aw-server-rust/pull/52
 * 4: Added 'key_value' table for storing key - value pairs
 * 5: Replaced single-column events indexes with a composite index
 * 6: Added an endtime-first index for recent interval reads
 */
pub const NEWEST_DB_VERSION: i32 = 6;

/// Oldest version a read-only open (aw-sync pulling a peer db) accepts.
///
/// v4, v5 and v6 have identical tables and columns; v5 and v6 only changed
/// indexes. A read-only connection cannot migrate, so queries adapt to the
/// indexes the file has (see [`events_source`]) instead of rejecting it.
///
/// Rule for future migrations: if a migration changes tables or columns that
/// reads depend on, bump this to the new version. If it only adds or drops
/// indexes, leave it alone and teach [`events_source`] about the new index.
pub const MIN_READ_COMPAT_DB_VERSION: i32 = 4;

/// The `FROM` source for event range reads, with an `INDEXED BY` hint only
/// when this database version is guaranteed to have that index.
///
/// `INDEXED BY` on a missing index is a prepare error, not a hint that
/// SQLite ignores. Writable databases are always migrated to
/// [`NEWEST_DB_VERSION`], but a read-only peer db (aw-sync pull) can be older:
/// v4 has only the single-column indexes, v5 lacks the endtime-first index.
pub(crate) fn events_source(db_version: i32, prefer_endtime: bool) -> &'static str {
    if db_version >= 6 && prefer_endtime {
        "events INDEXED BY events_bucketrow_endtime_starttime_index"
    } else if db_version >= 5 {
        "events INDEXED BY events_bucketrow_starttime_endtime_index"
    } else {
        "events"
    }
}

// A timestamp index forces a full bucket scan and sort on every page.
// NOT INDEXED still permits the INTEGER PRIMARY KEY seek, across all schemas.
const ROWID_PAGE_SQL: &str = "SELECT id, starttime, endtime, data FROM events NOT INDEXED \
     WHERE bucketrow = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3";

fn _create_tables(conn: &Connection, version: i32) -> bool {
    let mut first_init = false;

    if version < 1 {
        first_init = true;
        _migrate_v0_to_v1(conn);
    }

    if version < 2 {
        _migrate_v1_to_v2(conn);
    }

    if version < 3 {
        _migrate_v2_to_v3(conn);
    }

    if version < 4 {
        _migrate_v3_to_v4(conn);
    }

    if version < 5 {
        _migrate_v4_to_v5(conn);
    }

    if version < 6 {
        _migrate_v5_to_v6(conn);
    }

    first_init
}

fn _migrate_v0_to_v1(conn: &Connection) {
    /* Set up bucket table */
    conn.execute(
        "
        CREATE TABLE IF NOT EXISTS buckets (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT UNIQUE NOT NULL,
            type TEXT NOT NULL,
            client TEXT NOT NULL,
            hostname TEXT NOT NULL,
            created TEXT NOT NULL
        )",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to create buckets table");

    /* Set up index for bucket table */
    conn.execute(
        "CREATE INDEX IF NOT EXISTS bucket_id_index ON buckets(id)",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to create buckets index");

    /* Set up events table */
    conn.execute(
        "
        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            bucketrow INTEGER NOT NULL,
            starttime INTEGER NOT NULL,
            endtime INTEGER NOT NULL,
            data TEXT NOT NULL,
            FOREIGN KEY (bucketrow) REFERENCES buckets(id)
        )",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to create events table");

    /* Set up index for events table */
    conn.execute(
        "CREATE INDEX IF NOT EXISTS events_bucketrow_index ON events(bucketrow)",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to create events_bucketrow index");
    conn.execute(
        "CREATE INDEX IF NOT EXISTS events_starttime_index ON events(starttime)",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to create events_starttime index");
    conn.execute(
        "CREATE INDEX IF NOT EXISTS events_endtime_index ON events(endtime)",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to create events_endtime index");

    /* Update database version */
    conn.pragma_update(None, "user_version", 1)
        .expect("Failed to update database version!");
}

fn _migrate_v1_to_v2(conn: &Connection) {
    info!("Upgrading database to v2, adding data field to buckets");
    conn.execute(
        "ALTER TABLE buckets ADD COLUMN data TEXT DEFAULT '{}';",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to upgrade database when adding data field to buckets");

    conn.pragma_update(None, "user_version", 2)
        .expect("Failed to update database version!");
}

fn _migrate_v2_to_v3(conn: &Connection) {
    // For details about why this migration was necessary, see: https://github.com/ActivityWatch/aw-server-rust/pull/52
    info!("Upgrading database to v3, replacing the broken data field for buckets");

    // Rename column, marking it as deprecated
    match conn.execute(
        "ALTER TABLE buckets RENAME COLUMN data TO data_deprecated;",
        &[] as &[&dyn ToSql],
    ) {
        Ok(_) => (),
        // This error is okay, it still has the intended effects
        Err(rusqlite::Error::ExecuteReturnedResults) => (),
        Err(e) => panic!("Unexpected error: {e:?}"),
    };

    // Create new correct column
    conn.execute(
        "ALTER TABLE buckets ADD COLUMN data TEXT NOT NULL DEFAULT '{}';",
        &[] as &[&dyn ToSql],
    )
    .expect("Failed to upgrade database when adding new data field to buckets");

    conn.pragma_update(None, "user_version", 3)
        .expect("Failed to update database version!");
}

fn _migrate_v3_to_v4(conn: &Connection) {
    info!("Upgrading database to v4, adding table for key-value storage");
    conn.execute(
        "CREATE TABLE IF NOT EXISTS key_value (
        key TEXT PRIMARY KEY,
        value TEXT,
        last_modified NUMBER NOT NULL
    );",
        [],
    )
    .expect("Failed to upgrade db and add key-value storage table");

    conn.pragma_update(None, "user_version", 4)
        .expect("Failed to update database version!");
}

fn _migrate_v4_to_v5(conn: &Connection) {
    info!(
        "Upgrading database to v5, replacing single-column events indexes with a composite index"
    );
    // Every event query filters on bucketrow and a starttime/endtime range,
    // ordered by starttime. A composite index serves the seek, the range scan
    // and the ORDER BY in one pass (with endtime checked from the index
    // without fetching the row), where the single-column indexes could only
    // cover one predicate and left the rest as scan + sort. Dropping them
    // also makes inserts cheaper (one index to maintain instead of three).
    //
    // starttime is DESC so a forward scan yields the query's newest-first
    // order with equal-timestamp events in rowid (insertion) order, matching
    // the ordering callers observed before this index existed.
    //
    // The drops run before the create so the pages they free are reused to
    // build the new index within the same transaction; creating first would
    // permanently grow the database file by the new index's size.
    conn.execute_batch(
        "
        BEGIN EXCLUSIVE TRANSACTION;
        DROP INDEX IF EXISTS events_bucketrow_index;
        DROP INDEX IF EXISTS events_starttime_index;
        DROP INDEX IF EXISTS events_endtime_index;
        CREATE INDEX IF NOT EXISTS events_bucketrow_starttime_endtime_index
            ON events(bucketrow, starttime DESC, endtime);
        PRAGMA user_version = 5;
        COMMIT;
    ",
    )
    .expect("Failed to run v5 migration transaction");
}

fn _migrate_v5_to_v6(conn: &Connection) {
    conn.execute_batch(
        "BEGIN EXCLUSIVE TRANSACTION;
         CREATE INDEX IF NOT EXISTS events_bucketrow_endtime_starttime_index
             ON events(bucketrow, endtime, starttime DESC);
         PRAGMA user_version = 6;
         COMMIT;",
    )
    .expect("Failed to run v6 migration transaction");
}

// Both indexes can bound only one of the two interval predicates. Use the
// bucket's time span as a cheap selectivity estimate; this affects performance,
// never which rows qualify. Limited queries retain their ordered starttime scan
// so LIMIT can stop early without sorting all matching rows.
pub(crate) fn prefer_endtime_index(
    bucket: &Bucket,
    start: i64,
    end: i64,
    limit: Option<u64>,
) -> bool {
    if limit.is_some() {
        return false;
    }
    match (
        bucket
            .metadata
            .start
            .and_then(|dt| dt.timestamp_nanos_opt()),
        bucket.metadata.end.and_then(|dt| dt.timestamp_nanos_opt()),
    ) {
        (Some(first), Some(last)) => {
            let first = i128::from(first);
            let last = i128::from(last);
            // Clamp unbounded ranges to the bucket span, so a full-bucket
            // export keeps its ordered scan. Require a substantial advantage
            // to offset sorting the endtime index's matching rows.
            let start_scan = (i128::from(end).min(last) - first).max(0);
            let end_scan = (last - i128::from(start).max(first)).max(0);
            end_scan * 4 < start_scan
        }
        _ => false,
    }
}

/// How [`DatastoreInstance::get_events_inner`] clips events and treats a
/// corrupt event row. Recovery unions must use `UnclippedStrict` so a partially
/// read source rolls back instead of committing truncated history.
#[derive(Clone, Copy)]
enum EventRead {
    /// Clip events to the query range; tolerate corrupt rows (`get_events`).
    Clipped,
    /// No clipping; tolerate corrupt rows (`get_events_unclipped`).
    Unclipped,
    /// No clipping; propagate corrupt rows (`get_events_unclipped_strict`).
    UnclippedStrict,
}

/// Query plan for interval range reads (`endtime >= start AND starttime <= end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IntervalQueryPlan {
    /// Scan the starttime-first index with both lower and upper bounds on
    /// `starttime`, derived from the bucket's cached max event duration.
    /// Already ordered by `(starttime DESC, endtime ASC, id ASC)`.
    BoundedStarttime { lower_start_ns: i64 },
    /// Unbounded lower starttime scan (starttime-first index on v5+, table scan on v4).
    UnboundedStarttime,
    /// Scan the endtime-first index (v6+), sorting matched rows in SQLite.
    EndtimeIndex,
}

/// Per-bucket upper bound on `endtime - starttime` (in nanoseconds), invalidated
/// automatically whenever another connection commits (`PRAGMA data_version`) or
/// raw SQL mutates this connection outside `DatastoreInstance` (`total_changes`).
struct DurationBoundCache {
    data_version: i64,
    total_changes: i64,
    /// Keyed by `bucket.bid`. `Some(d)` means every row in the bucket satisfies
    /// `endtime - starttime <= d` (`d >= 0`). `None` means a row's duration
    /// overflowed signed 64-bit nanoseconds (treat as unbounded).
    max_duration_ns: HashMap<i64, Option<i64>>,
    /// Number of uncached medium-range endtime-index queries seen per bucket
    /// under the current `(data_version, total_changes)` generation.
    recent_queries: HashMap<i64, u32>,
}

impl DurationBoundCache {
    fn new() -> Self {
        Self {
            data_version: -1,
            total_changes: -1,
            max_duration_ns: HashMap::new(),
            recent_queries: HashMap::new(),
        }
    }
}

fn read_data_version(conn: &Connection) -> Option<i64> {
    conn.prepare_cached("PRAGMA data_version")
        .ok()?
        .query_row([], |row| row.get(0))
        .ok()
}

fn read_total_changes(conn: &Connection) -> Option<i64> {
    conn.prepare_cached("SELECT total_changes()")
        .ok()?
        .query_row([], |row| row.get(0))
        .ok()
}

fn compute_max_duration_ns(conn: &Connection, bid: i64) -> Option<Option<i64>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT max(endtime - starttime)
             FROM events INDEXED BY events_bucketrow_starttime_endtime_index
             WHERE bucketrow = ?1",
        )
        .ok()?;
    stmt.query_row([bid], |row| match row.get_ref(0)? {
        rusqlite::types::ValueRef::Null => Ok(Some(0)),
        rusqlite::types::ValueRef::Integer(d) => Ok(Some(d.max(0))),
        // Integer subtraction overflow promotes to REAL in SQLite; treat as unbounded.
        rusqlite::types::ValueRef::Real(_) => Ok(None),
        _ => Ok(None),
    })
    .ok()
}

pub struct DatastoreInstance {
    buckets_cache: HashMap<String, Bucket>,
    /// `(count, max id, names)` of the buckets table when `buckets_cache` was
    /// loaded; lets a reader detect creates, deletes and renames by another
    /// connection with one cheap query.
    buckets_signature: (i64, i64, String),
    first_init: bool,
    pub db_version: i32,
    duration_cache: RefCell<DurationBoundCache>,
    /// Set by the connection's rollback hook, which owns the other reference.
    /// SQLite keeps one hook per connection, so a count below 2 means another
    /// instance replaced ours and rollbacks can no longer be seen.
    rolled_back: Arc<AtomicBool>,
}

/// Nanoseconds since the epoch for a time filter, clamped to `i64` for dates chrono can't
/// express in nanoseconds (before 1677 or after 2262), so such a bound means "no limit"
/// instead of panicking the datastore worker. Bounds that can't match anything are
/// caught first by [`filter_excludes_everything`].
pub(crate) fn filter_nanos(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_nanos_opt().unwrap_or(if dt.timestamp() < 0 {
        i64::MIN
    } else {
        i64::MAX
    })
}

/// Fails on the first event whose start or end can't be stored.
pub fn validate_event_times(events: &[Event]) -> Result<(), DatastoreError> {
    for event in events {
        event_nanos(event)?;
    }
    Ok(())
}

/// Start and end of an event as stored: nanoseconds since the epoch. An event
/// that starts or ends outside that range (1677-2262) can't be stored and is
/// rejected, instead of panicking the datastore worker.
fn event_nanos(event: &Event) -> Result<(i64, i64), DatastoreError> {
    let invalid = || {
        DatastoreError::InvalidEvent(format!(
            "Event at {} with duration {}s is outside the supported time range (1677-2262)",
            event.timestamp,
            event.duration.num_milliseconds() as f64 / 1000.0
        ))
    };
    let start = event.timestamp.timestamp_nanos_opt().ok_or_else(invalid)?;
    let duration = event.duration.num_nanoseconds().ok_or_else(invalid)?;
    let end = start.checked_add(duration).ok_or_else(invalid)?;
    Ok((start, end))
}

/// Explicit IDs may replace events only in their owning bucket. A new bucket
/// has no row ID yet, so every existing event ID belongs to another bucket.
fn validate_event_ids(
    conn: &Connection,
    bucket_id: &str,
    bucketrow: Option<i64>,
    events: &[Event],
) -> Result<(), DatastoreError> {
    for event in events {
        let Some(id) = event.id else { continue };
        let owner: Option<i64> = conn
            .query_row("SELECT bucketrow FROM events WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|err| {
                DatastoreError::InternalError(format!(
                    "Failed to look up owner of event {id}: {err}"
                ))
            })?;
        if owner.is_some() && owner != bucketrow {
            return Err(DatastoreError::InvalidEvent(format!(
                "Event id {id} belongs to a different bucket than '{bucket_id}'"
            )));
        }
    }
    Ok(())
}

/// Whether a time filter can't match any stored event: a start after 2262 or an end
/// before 1677, beyond the range event times are stored in.
pub(crate) fn filter_excludes_everything(
    starttime_opt: Option<DateTime<Utc>>,
    endtime_opt: Option<DateTime<Utc>>,
) -> bool {
    let out_of_range = |dt: &DateTime<Utc>| dt.timestamp_nanos_opt().is_none();
    starttime_opt.is_some_and(|dt| out_of_range(&dt) && dt.timestamp() > 0)
        || endtime_opt.is_some_and(|dt| out_of_range(&dt) && dt.timestamp() < 0)
}

fn _datetime_from_nanos(ns: i64) -> DateTime<Utc> {
    // Euclidean division so a negative (pre-epoch) timestamp still yields a
    // subnanos remainder in [0, 1_000_000_000) instead of a negative value
    // that wraps to a bogus u32 and makes `from_timestamp` return None.
    let seconds = ns.div_euclid(1_000_000_000);
    let subnanos = ns.rem_euclid(1_000_000_000) as u32;
    DateTime::from_timestamp(seconds, subnanos).unwrap()
}

/// Parse an event from a row selected as `id, starttime, endtime, data`.
///
/// When `clip` is set to `(starttime_filter_ns, endtime_filter_ns)`, the event is
/// clamped to that query range.
pub(crate) fn parse_event_row(
    row: &rusqlite::Row,
    clip: Option<(i64, i64)>,
) -> rusqlite::Result<Event> {
    let id = row.get(0)?;
    let mut starttime_ns: i64 = row.get(1)?;
    let mut endtime_ns: i64 = row.get(2)?;
    let data_str: String = row.get(3)?;

    if let Some((starttime_filter_ns, endtime_filter_ns)) = clip {
        if starttime_ns < starttime_filter_ns {
            starttime_ns = starttime_filter_ns
        }
        if endtime_ns > endtime_filter_ns {
            endtime_ns = endtime_filter_ns
        }
    }
    let duration_ns = endtime_ns - starttime_ns;

    let data: serde_json::map::Map<String, Value> =
        serde_json::from_str(&data_str).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
        })?;

    Ok(Event {
        id: Some(id),
        timestamp: _datetime_from_nanos(starttime_ns),
        duration: Duration::nanoseconds(duration_ns),
        data,
    })
}

/// Legacy-bucket events that overlap no other event in either bucket, so they can
/// be moved into the destination bucket without creating overlapping records.
///
/// Two events overlap when `a.starttime < b.endtime AND b.starttime < a.endtime`
/// (strict, matching the datastore's overlap semantics elsewhere). Events are
/// read once ordered by `starttime`. A sweep keeps still-open events in a
/// min-heap keyed by `endtime`. A positive-duration event overlaps every
/// still-open event, so those are marked in O(1) via an epoch counter rather
/// than scanning the heap (which would be quadratic for stacked histories).
/// Zero-duration events are the only case that still scans, and they never stay
/// in the open set. The pass is O(n log n).
fn movable_legacy_event_ids(
    conn: &Connection,
    legacy_bid: Option<i64>,
    destination_bid: Option<i64>,
) -> rusqlite::Result<Vec<i64>> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    struct Span {
        id: i64,
        starttime: i64,
        endtime: i64,
        legacy: bool,
    }

    let mut stmt = conn.prepare(
        "SELECT id, starttime, endtime, bucketrow FROM events
         WHERE bucketrow IN (?1, ?2)
         ORDER BY starttime ASC, id ASC",
    )?;
    let spans = stmt
        .query_map(params![legacy_bid, destination_bid], |row| {
            let bucketrow: Option<i64> = row.get(3)?;
            Ok(Span {
                id: row.get(0)?,
                starttime: row.get(1)?,
                endtime: row.get(2)?,
                legacy: bucketrow == legacy_bid,
            })
        })?
        .collect::<rusqlite::Result<Vec<Span>>>()?;

    let mut overlaps = vec![false; spans.len()];
    // Open events: (endtime, index, epoch-at-push). Epoch marks the whole
    // concurrent set in O(1) when a later positive-duration event overlaps it.
    let mut open: BinaryHeap<Reverse<(i64, usize, u32)>> = BinaryHeap::new();
    let mut epoch: u32 = 0;
    for (i, span) in spans.iter().enumerate() {
        // Events that ended at or before this start can never overlap this or
        // any later event (later events start no earlier than this one).
        while let Some(Reverse((endtime, j, pushed_epoch))) = open.peek().copied() {
            if endtime <= span.starttime {
                open.pop();
                if pushed_epoch < epoch {
                    overlaps[j] = true;
                }
            } else {
                break;
            }
        }
        if !open.is_empty() {
            if span.endtime > span.starttime {
                // Positive duration: every remaining open event `j` has
                // `j.starttime <= span.starttime < span.endtime` and
                // `span.starttime < j.endtime`, so they all overlap.
                overlaps[i] = true;
                epoch += 1;
            } else {
                // Zero-duration: overlaps open events that started strictly
                // earlier, but not same-start positive-duration events
                // (`j.starttime < span.endtime` fails when starttimes match).
                let mut overlapped = false;
                for Reverse((_, j, _)) in open.iter() {
                    if spans[*j].starttime < span.starttime {
                        overlaps[*j] = true;
                        overlapped = true;
                    }
                }
                if overlapped {
                    overlaps[i] = true;
                }
            }
        }
        open.push(Reverse((span.endtime, i, epoch)));
    }
    while let Some(Reverse((_, j, pushed_epoch))) = open.pop() {
        if pushed_epoch < epoch {
            overlaps[j] = true;
        }
    }

    Ok(spans
        .iter()
        .zip(overlaps.iter())
        .filter(|(span, overlapping)| span.legacy && !**overlapping)
        .map(|(span, _)| span.id)
        .collect())
}

/// Reassign the given events to `bucket_bid`, in batches so the statement stays
/// well under SQLite's bound-parameter limit.
fn move_events_to_bucket(
    conn: &Connection,
    bucket_bid: Option<i64>,
    event_ids: &[i64],
) -> rusqlite::Result<()> {
    const BATCH: usize = 500;
    for chunk in event_ids.chunks(BATCH) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("UPDATE events SET bucketrow = ?1 WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut values: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 1);
        values.push(&bucket_bid);
        for id in chunk {
            values.push(id);
        }
        stmt.execute(values.as_slice())?;
    }
    Ok(())
}

impl DatastoreInstance {
    pub fn new(
        conn: &Connection,
        migrate_enabled: bool,
    ) -> Result<DatastoreInstance, DatastoreError> {
        let mut first_init = false;
        let mut db_version = _get_db_version(conn);

        // `sqlite3 .dump` (the documented corruption-recovery path) drops
        // `PRAGMA user_version`, so a restored file reports 0 while its schema
        // is at some real version. Infer it and use that: a read-only open
        // (aw-sync pulling a peer db) must not reject the file as unsupported,
        // and a writable open must not re-run v0 migrations on it. Only a
        // writable open persists the inferred version; a read-only one cannot.
        if db_version == 0 {
            let inferred = _infer_db_version(conn);
            if inferred > 0 {
                if migrate_enabled {
                    warn!(
                        "Database has user_version 0 but a populated schema (restored from a \
                         dump?), treating it as v{inferred}"
                    );
                    conn.pragma_update(None, "user_version", inferred)
                        .expect("Failed to update database version!");
                }
                db_version = inferred;
            }
        }

        if migrate_enabled {
            first_init = _create_tables(conn, db_version);
            // Queries pick index hints from this, so it must describe the
            // migrated file, not the version it had before this open.
            db_version = _get_db_version(conn);
        } else if db_version < 0 {
            return Err(DatastoreError::Uninitialized(
                "Tried to open an uninitialized datastore with migration disabled".to_string(),
            ));
        } else if !(MIN_READ_COMPAT_DB_VERSION..=NEWEST_DB_VERSION).contains(&db_version) {
            return Err(DatastoreError::OldDbVersion(format!(
                "\
                Tried to open an database with an incompatible database version!
                Database has version {db_version} while the supported versions are \
                {MIN_READ_COMPAT_DB_VERSION}..={NEWEST_DB_VERSION}"
            )));
        }

        let mut ds = DatastoreInstance {
            buckets_cache: HashMap::new(),
            buckets_signature: (0, 0, String::new()),
            first_init,
            db_version,
            duration_cache: RefCell::new(DurationBoundCache::new()),
            rolled_back: Arc::new(AtomicBool::new(false)),
        };
        ds.get_stored_buckets(conn)?;
        let rolled_back = Arc::clone(&ds.rolled_back);
        conn.rollback_hook(Some(move || rolled_back.store(true, Ordering::Relaxed)));
        Ok(ds)
    }

    /// The cache, emptied first if anything could have made its bounds too small.
    ///
    /// A bound computed after a delete is too small once that delete is rolled
    /// back, and a rollback moves neither `data_version` nor `total_changes`, so
    /// the rollback hook reports it. `ROLLBACK TO` a savepoint does not fire the
    /// hook; this crate uses no savepoints.
    fn sync_duration_cache(&self, conn: &Connection) -> Option<RefMut<'_, DurationBoundCache>> {
        if Arc::strong_count(&self.rolled_back) < 2 {
            return None;
        }
        let dv = read_data_version(conn)?;
        let tc = read_total_changes(conn)?;
        let mut cache = self.duration_cache.borrow_mut();
        if self.rolled_back.swap(false, Ordering::Relaxed) {
            *cache = DurationBoundCache::new();
        }
        if cache.data_version != dv || cache.total_changes != tc {
            cache.max_duration_ns.clear();
            cache.recent_queries.clear();
            cache.data_version = dv;
            cache.total_changes = tc;
        }
        Some(cache)
    }

    fn on_write_events(
        &self,
        bid: i64,
        rows_changed: i64,
        durations: impl IntoIterator<Item = Option<i64>>,
    ) {
        let mut cache = self.duration_cache.borrow_mut();
        if cache.max_duration_ns.is_empty() && cache.recent_queries.is_empty() {
            return;
        }
        if let Some(entry) = cache.max_duration_ns.get_mut(&bid) {
            for dur in durations {
                match dur {
                    Some(d) => {
                        let d = d.max(0);
                        if let Some(cur) = entry {
                            if d > *cur {
                                *cur = d;
                            }
                        }
                    }
                    None => *entry = None,
                }
            }
        }
        // Advance our expected total_changes by the exact rows this write
        // touched. If raw SQL mutated the connection beforehand, the sum still
        // won't match SQLite's total_changes() on the next read, preserving
        // invalidation without any extra SQL queries on the write hot path.
        cache.total_changes = cache.total_changes.saturating_add(rows_changed);
    }

    fn on_delete_rows(&self, remove_bid: Option<i64>, rows_changed: i64) {
        let mut cache = self.duration_cache.borrow_mut();
        if cache.max_duration_ns.is_empty() && cache.recent_queries.is_empty() {
            return;
        }
        if let Some(bid) = remove_bid {
            cache.max_duration_ns.remove(&bid);
            cache.recent_queries.remove(&bid);
        }
        cache.total_changes = cache.total_changes.saturating_add(rows_changed);
    }

    /// Choose the index and optional `starttime` lower bound for an interval query
    /// `endtime >= start AND starttime <= end`.
    ///
    /// For any bucket whose maximum event duration is `D_max`, every event with
    /// `endtime >= start` must satisfy `starttime >= start - D_max`. Adding that
    /// lower bound turns an unbounded scan over `events_bucketrow_starttime_endtime_index`
    /// into a narrow range scan that is already in `(starttime DESC, endtime ASC, id ASC)`
    /// order (no `TEMP B-TREE FOR ORDER BY`).
    pub(crate) fn plan_interval_query(
        &self,
        conn: &Connection,
        bucket: &Bucket,
        start: i64,
        end: i64,
        limit_opt: Option<u64>,
    ) -> IntervalQueryPlan {
        let Some(bid) = bucket.bid else {
            return IntervalQueryPlan::UnboundedStarttime;
        };
        if self.db_version < 5 || start == i64::MIN {
            return IntervalQueryPlan::UnboundedStarttime;
        }

        let span_bounds = bucket
            .metadata
            .start
            .and_then(|dt| dt.timestamp_nanos_opt())
            .zip(bucket.metadata.end.and_then(|dt| dt.timestamp_nanos_opt()));

        let fallback_plan = || -> IntervalQueryPlan {
            if self.db_version >= 6 && prefer_endtime_index(bucket, start, end, limit_opt) {
                return IntervalQueryPlan::EndtimeIndex;
            }
            IntervalQueryPlan::UnboundedStarttime
        };

        // Outside a transaction each statement takes its own snapshot, so a
        // commit from another connection can land between the bound check and
        // the event query (or between the duration scan and caching it). The
        // worker always reads inside a transaction; direct callers in
        // autocommit mode keep the old plan.
        if conn.is_autocommit() {
            return fallback_plan();
        }

        // Classify whether an uncached query warrants computing max_duration
        // (or counting towards repeated medium-range endtime scans). When the
        // cache has no entry for this bucket and the query is already cheap
        // (e.g. cold Today 1d or cold limited queries), skip the PRAGMA checks.
        let (compute_now, count_medium_recent) = match span_bounds {
            Some((first, last)) => {
                let first = i128::from(first);
                let last = i128::from(last);
                let span = (last - first).max(0);
                let start_scan = (i128::from(end).min(last) - first).max(0);
                let end_scan = (last - i128::from(start).max(first)).max(0);
                let use_end = self.db_version >= 6 && end_scan * 4 < start_scan;
                let uncached_scan = if limit_opt.is_some() {
                    0
                } else if use_end {
                    end_scan
                } else {
                    start_scan
                };
                const SEVEN_DAYS_NS: i128 = 7 * 86_400 * 1_000_000_000;
                if span == 0 {
                    (false, false)
                } else if uncached_scan * 8 >= span {
                    (true, false)
                } else if limit_opt.is_none() && use_end && end_scan > SEVEN_DAYS_NS {
                    (false, true)
                } else {
                    (false, false)
                }
            }
            None => (false, false),
        };

        if !compute_now
            && !count_medium_recent
            && !self
                .duration_cache
                .borrow()
                .max_duration_ns
                .contains_key(&bid)
        {
            return fallback_plan();
        }

        let Some(mut cache) = self.sync_duration_cache(conn) else {
            return fallback_plan();
        };

        let cached_max_dur = match cache.max_duration_ns.get(&bid).copied() {
            Some(v) => Some(v),
            None => {
                let should_compute = if compute_now {
                    true
                } else if count_medium_recent {
                    let hits = cache.recent_queries.entry(bid).or_insert(0);
                    *hits += 1;
                    *hits >= 2
                } else {
                    false
                };
                if should_compute {
                    drop(cache);
                    if let Some(max_dur) = compute_max_duration_ns(conn, bid) {
                        if let Some(mut cache) = self.sync_duration_cache(conn) {
                            cache.max_duration_ns.insert(bid, max_dur);
                        }
                        Some(max_dur)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };

        let Some(Some(max_dur)) = cached_max_dur else {
            return fallback_plan();
        };

        let lower_start_ns = start.saturating_sub(max_dur);
        // Even with a duration bound, a single outlier multi-year event can make
        // the bounded starttime range wide while the endtime tail is tiny.
        if self.db_version >= 6 {
            if let Some((first, last)) = span_bounds {
                let first = i128::from(first);
                let last = i128::from(last);
                let bounded_start_scan =
                    (i128::from(end).min(last) - i128::from(lower_start_ns).max(first)).max(0);
                let end_scan = (last - i128::from(start).max(first)).max(0);
                if limit_opt.is_none() && end_scan * 4 < bounded_start_scan {
                    return IntervalQueryPlan::EndtimeIndex;
                }
            }
        }

        IntervalQueryPlan::BoundedStarttime { lower_start_ns }
    }

    /// Re-read the bucket list from the database. A reader instance
    /// ([`crate::DatastoreMethod::FileReader`]) keeps a cache that goes stale
    /// when the writer creates, deletes, renames or imports buckets.
    pub fn reload_buckets(&mut self, conn: &Connection) -> Result<(), DatastoreError> {
        self.get_stored_buckets(conn)
    }

    fn read_buckets_signature(conn: &Connection) -> Result<(i64, i64, String), DatastoreError> {
        conn.query_row(
            "SELECT count(*), coalesce(max(id), 0), coalesce(group_concat(name, char(10)), '') \
             FROM (SELECT id, name FROM buckets ORDER BY id)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| DatastoreError::InternalError(format!("Failed to read bucket signature: {e}")))
    }

    /// Whether buckets were created, deleted or renamed since the cache was
    /// loaded (ids are AUTOINCREMENT, so a delete-and-recreate changes
    /// `max(id)`; the name list catches renames).
    pub fn buckets_changed(&self, conn: &Connection) -> Result<bool, DatastoreError> {
        Ok(Self::read_buckets_signature(conn)? != self.buckets_signature)
    }

    fn get_stored_buckets(&mut self, conn: &Connection) -> Result<(), DatastoreError> {
        // Read before the list so a concurrent change lands in the next check.
        let signature = Self::read_buckets_signature(conn)?;
        // min()/max() over a join reads every event. With the v6 indexes, one seek
        // per bucket gives the same bounds; older read-only dbs keep the join.
        let sql = if self.db_version >= 6 {
            "
            SELECT  buckets.id, buckets.name, buckets.type, buckets.client,
                    buckets.hostname, buckets.created,
                    (SELECT starttime
                     FROM events INDEXED BY events_bucketrow_starttime_endtime_index
                     WHERE bucketrow = buckets.id
                     ORDER BY starttime ASC
                     LIMIT 1),
                    (SELECT endtime
                     FROM events INDEXED BY events_bucketrow_endtime_starttime_index
                     WHERE bucketrow = buckets.id
                     ORDER BY endtime DESC
                     LIMIT 1),
                    buckets.data
            FROM buckets
            ;"
        } else {
            "
            SELECT  buckets.id, buckets.name, buckets.type, buckets.client,
                    buckets.hostname, buckets.created,
                    min(events.starttime), max(events.endtime),
                    buckets.data
            FROM buckets
            LEFT OUTER JOIN events ON buckets.id = events.bucketrow
            GROUP BY buckets.id
            ;"
        };
        let mut stmt = match conn.prepare_cached(sql) {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare get_stored_buckets SQL statement: {err}"
                )))
            }
        };
        let buckets = match stmt.query_map(&[] as &[&dyn ToSql], |row| {
            let opt_start_ns: Option<i64> = row.get(6)?;
            // Pre-epoch timestamps are valid; see `_datetime_from_nanos`.
            let opt_start = opt_start_ns.map(_datetime_from_nanos);

            let opt_end_ns: Option<i64> = row.get(7)?;
            let opt_end = opt_end_ns.map(_datetime_from_nanos);

            // If data column is not set (possible on old installations), use an empty map as default
            let data_str: String = row.get(8)?;
            let data_json = match serde_json::from_str(&data_str) {
                Ok(data) => data,
                Err(e) => {
                    return Err(rusqlite::Error::InvalidColumnName(format!(
                        "Failed to parse data to JSON: {e:?}"
                    )))
                }
            };

            Ok(Bucket {
                bid: row.get(0)?,
                id: row.get(1)?,
                _type: row.get(2)?,
                client: row.get(3)?,
                hostname: row.get(4)?,
                created: row.get(5)?,
                data: data_json,
                metadata: BucketMetadata {
                    start: opt_start,
                    end: opt_end,
                },
                events: None,
                last_updated: None,
            })
        }) {
            Ok(buckets) => buckets,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to query get_stored_buckets SQL statement: {err:?}"
                )))
            }
        };
        let mut new_cache = HashMap::new();
        for bucket in buckets {
            match bucket {
                Ok(b) => {
                    new_cache.insert(b.id.clone(), b);
                }
                Err(e) => {
                    return Err(DatastoreError::InternalError(format!(
                        "Failed to parse bucket from SQLite, database is corrupt! {e:?}"
                    )))
                }
            }
        }
        self.buckets_cache = new_cache;
        self.buckets_signature = signature;
        Ok(())
    }

    /// Imports a legacy (Python aw-server) database, if one is found.
    ///
    /// By default this only runs once, the first time the datastore is
    /// created (`first_init`) — if aw-server-rust had already run before,
    /// nothing happens and nothing is logged beyond an INFO line explaining
    /// why the import was skipped (ActivityWatch/aw-server-rust#546). Pass
    /// `force = true` (`aw-server --import-legacy`) to run the import
    /// regardless of `first_init`; re-running is idempotent, since matching
    /// events are deduped against what's already in the bucket.
    ///
    /// `legacy_db_path_override` overrides the default
    /// `peewee-sqlite.v2.db` lookup location (`aw-server --legacy-dbpath`).
    #[allow(clippy::result_unit_err)]
    pub fn ensure_legacy_import(
        &mut self,
        conn: &Connection,
        legacy_db_path_override: Option<&str>,
        force: bool,
    ) -> Result<bool, ()> {
        self.ensure_legacy_import_with_progress(conn, legacy_db_path_override, force, None)
    }

    /// Same as [`ensure_legacy_import`], with an optional progress callback.
    ///
    /// Tracks import state in `key_value` under [`LEGACY_IMPORT_STATE_KEY`]:
    /// writes `"in_progress"` before importing and `"done"` once complete. If a
    /// previous import was interrupted (state is still `"in_progress"`), it
    /// resumes automatically on the next startup even when `first_init` is
    /// false. An import that returns an error is retried on the next launch, up
    /// to `LEGACY_IMPORT_MAX_ATTEMPTS` times (`"in_progress:<n>"`), then records
    /// `"failed"`; a panic records `"failed"` at once. The source database of an
    /// unfinished import is recorded under [`LEGACY_IMPORT_SOURCE_KEY`] and a
    /// resume reads from it, whatever `legacy_db_path_override` this launch has.
    /// If the `in_progress` marker cannot be written, nothing is imported and
    /// `Err` is returned; `aw-server --import-legacy` runs it explicitly.
    #[allow(clippy::result_unit_err)]
    pub fn ensure_legacy_import_with_progress(
        &mut self,
        conn: &Connection,
        legacy_db_path_override: Option<&str>,
        force: bool,
        on_progress: Option<&super::legacy_import::LegacyImportProgressCallback>,
    ) -> Result<bool, ()> {
        use super::legacy_import::{
            legacy_import_failures, legacy_import_with_progress, LEGACY_IMPORT_MAX_ATTEMPTS,
            LEGACY_IMPORT_SOURCE_KEY, LEGACY_IMPORT_STATE_DONE, LEGACY_IMPORT_STATE_IN_PROGRESS,
            LEGACY_IMPORT_STATE_KEY,
        };
        let state = self.get_key_value(conn, LEGACY_IMPORT_STATE_KEY);
        let prior_failures = state.as_deref().ok().and_then(legacy_import_failures);
        let interrupted = prior_failures.is_some();
        // Only a durable marker (or `first_init`/`force`) starts an import. Empty
        // buckets are not evidence: a user who deleted their history must not get
        // the Python database back on the next launch.
        if !self.first_init && !force && !interrupted {
            info!(
                "Datastore was already initialized, skipping legacy import \
                 (use `aw-server --import-legacy` to run it explicitly)"
            );
            return Ok(false);
        }
        if interrupted {
            info!("Previous legacy import did not complete, resuming");
        }
        self.first_init = false;
        // The source of the unfinished import. An empty string is the default path.
        // Markers written before the source was recorded have none.
        let recorded_source = if interrupted {
            self.get_key_value(conn, LEGACY_IMPORT_SOURCE_KEY).ok()
        } else {
            None
        };
        // Recorded absolute and normalized: a resume may run from another working
        // directory, where a relative `--legacy-dbpath` would name some other file,
        // and `./x.db` / `x.db` must compare equal to the recorded source.
        let launch_source = legacy_db_path_override
            .map(|path| {
                std::fs::canonicalize(path)
                    .or_else(|_| std::path::absolute(path))
                    .map(|abs| abs.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| path.to_string())
            })
            .unwrap_or_default();
        // A resume reads from the source it started with, so a launch without the
        // `--legacy-dbpath` of the interrupted run still finishes that import.
        // An explicit `--import-legacy` honours the override it was given.
        let import_source = match &recorded_source {
            Some(source) if !force => source.clone(),
            _ => launch_source,
        };
        let import_override = Some(import_source.as_str()).filter(|source| !source.is_empty());
        // Without a durable marker a kill mid-import could never be resumed, so
        // refuse to start rather than commit batches we cannot retry. A resumed
        // import keeps its marker (and failure count) as it is.
        if !interrupted {
            let marked = self
                .insert_key_value(conn, LEGACY_IMPORT_SOURCE_KEY, &import_source)
                .and_then(|()| {
                    self.insert_key_value(
                        conn,
                        LEGACY_IMPORT_STATE_KEY,
                        LEGACY_IMPORT_STATE_IN_PROGRESS,
                    )
                });
            if let Err(err) = marked {
                warn!(
                    "Failed to record legacy import in_progress marker, not importing: {:?}",
                    err
                );
                return Err(());
            }
        }
        // `in_progress` survives a killed process and a bounded number of returned
        // errors (see `LEGACY_IMPORT_MAX_ATTEMPTS`). A panic or the last failed
        // attempt records `failed`, so startup never retries forever;
        // `--import-legacy` still runs it explicitly.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            legacy_import_with_progress(self, conn, import_override, on_progress)
        }));
        match result {
            Ok(Ok(imported)) => {
                if interrupted && !imported {
                    // The source is not where this launch looked (e.g. the earlier run
                    // used `--legacy-dbpath`). Keep `in_progress` so a launch that can
                    // find it still resumes, instead of dropping the unfinished import.
                    warn!(
                        "Interrupted legacy import could not find its source database; \
                         keeping it pending for the next launch"
                    );
                    return Ok(false);
                }
                // Before the `done` marker: a process killed in between resumes the
                // import, and the settings come over then.
                if imported {
                    crate::legacy_settings::import_legacy_settings(self, conn);
                }
                // A forced import of some other file does not finish the unfinished one.
                if recorded_source.is_some_and(|source| source != import_source) {
                    warn!(
                        "Imported a different legacy database than the unfinished import's; \
                         keeping that one pending for the next launch"
                    );
                    return Ok(imported);
                }
                if let Err(err) =
                    self.insert_key_value(conn, LEGACY_IMPORT_STATE_KEY, LEGACY_IMPORT_STATE_DONE)
                {
                    warn!("Failed to record legacy import done marker: {:?}", err);
                    return Err(());
                }
                if imported {
                    info!("Successfully imported legacy database");
                    self.get_stored_buckets(conn).unwrap();
                }
                Ok(imported)
            }
            Ok(Err(err)) => {
                // A forced import of another file must not use up the retries of the
                // unfinished one: that source was not attempted.
                if recorded_source.is_some_and(|source| source != import_source) {
                    warn!("Failed to import a different legacy database: {:?}", err);
                    return Err(());
                }
                let failures = prior_failures.unwrap_or(0) + 1;
                warn!(
                    "Failed to import legacy database (failure {} of {}): {:?}",
                    failures, LEGACY_IMPORT_MAX_ATTEMPTS, err
                );
                if failures >= LEGACY_IMPORT_MAX_ATTEMPTS {
                    self.mark_legacy_import_failed(conn);
                } else if let Err(err) = self.insert_key_value(
                    conn,
                    LEGACY_IMPORT_STATE_KEY,
                    &format!("{LEGACY_IMPORT_STATE_IN_PROGRESS}:{failures}"),
                ) {
                    warn!("Failed to record legacy import failure count: {:?}", err);
                }
                Err(())
            }
            Err(panic) => {
                // As above: another file's panic says nothing about the unfinished one.
                if recorded_source.is_none_or(|source| source == import_source) {
                    self.mark_legacy_import_failed(conn);
                }
                std::panic::resume_unwind(panic)
            }
        }
    }

    fn mark_legacy_import_failed(&self, conn: &Connection) {
        use super::legacy_import::{LEGACY_IMPORT_STATE_FAILED, LEGACY_IMPORT_STATE_KEY};
        if let Err(err) =
            self.insert_key_value(conn, LEGACY_IMPORT_STATE_KEY, LEGACY_IMPORT_STATE_FAILED)
        {
            warn!("Failed to record legacy import failed marker: {:?}", err);
        }
    }

    pub fn bucket_exists(
        &self,
        conn: &Connection,
        bucket_id: &str,
    ) -> Result<bool, DatastoreError> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM buckets WHERE name = ?1)",
            [bucket_id],
            |row| row.get(0),
        )
        .map_err(|err| DatastoreError::InternalError(format!("Failed to look up bucket: {err}")))
    }

    pub fn create_bucket(
        &mut self,
        conn: &Connection,
        mut bucket: Bucket,
    ) -> Result<(), DatastoreError> {
        // Reject unstorable events before the bucket row is written, so an
        // import with a bad event doesn't leave an empty bucket behind.
        // Taking them out also keeps them out of the bucket cache.
        let events = bucket
            .events
            .take()
            .map(|events| events.take_inner())
            .unwrap_or_default();
        self.create_bucket_with_events(conn, bucket, events)
    }

    pub fn create_bucket_with_events(
        &mut self,
        conn: &Connection,
        mut bucket: Bucket,
        events: Vec<Event>,
    ) -> Result<(), DatastoreError> {
        bucket.created = match bucket.created {
            Some(created) => Some(created),
            None => Some(Utc::now()),
        };
        bucket.events = None;
        if !events.is_empty() {
            validate_event_times(&events)?;
            // A retry must report the existing bucket before treating its event IDs
            // as foreign to a new bucket. Read SQLite rather than the bucket cache.
            if self.bucket_exists(conn, &bucket.id)? {
                return Err(DatastoreError::BucketAlreadyExists(bucket.id));
            }
            validate_event_ids(conn, &bucket.id, None, &events)?;
        }
        let mut stmt = match conn.prepare_cached(
            "
                INSERT INTO buckets (name, type, client, hostname, created, data)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        ) {
            Ok(buckets) => buckets,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare create_bucket SQL statement: {err}"
                )))
            }
        };
        let data = serde_json::to_string(&bucket.data).unwrap();
        let res = stmt.execute([
            &bucket.id,
            &bucket._type,
            &bucket.client,
            &bucket.hostname,
            &bucket.created as &dyn ToSql,
            &data,
        ]);

        match res {
            Ok(_) => {
                info!("Created bucket {}", bucket.id);
                // Get and set rowid
                let rowid: i64 = conn.last_insert_rowid();
                bucket.bid = Some(rowid);
                // Cache bucket
                self.buckets_cache.insert(bucket.id.clone(), bucket.clone());
                // Insert events
                if !events.is_empty() {
                    self.insert_events(conn, &bucket.id, events)?;
                }
                Ok(())
            }
            Err(rusqlite::Error::SqliteFailure(sqlerr, _))
                if sqlerr.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(DatastoreError::BucketAlreadyExists(bucket.id.to_string()))
            }
            Err(err) => Err(DatastoreError::InternalError(format!(
                "Failed to execute create_bucket SQL statement: {err}"
            ))),
        }
    }

    pub fn delete_bucket(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
    ) -> Result<(), DatastoreError> {
        let bucket = (self.get_bucket(bucket_id))?;
        // Delete all events in bucket
        let events_deleted =
            match conn.execute("DELETE FROM events WHERE bucketrow = ?1", [&bucket.bid]) {
                Ok(n) => n as i64,
                Err(err) => return Err(DatastoreError::InternalError(err.to_string())),
            };
        // Delete bucket itself
        match conn.execute("DELETE FROM buckets WHERE id = ?1", [&bucket.bid]) {
            Ok(n) => {
                self.buckets_cache.remove(bucket_id);
                self.on_delete_rows(bucket.bid, events_deleted + n as i64);
                Ok(())
            }
            Err(err) => match err {
                rusqlite::Error::SqliteFailure { 0: sqlerr, 1: _ } => match sqlerr.code {
                    rusqlite::ErrorCode::ConstraintViolation => {
                        Err(DatastoreError::BucketAlreadyExists(bucket_id.to_string()))
                    }
                    _ => Err(DatastoreError::InternalError(err.to_string())),
                },
                _ => Err(DatastoreError::InternalError(err.to_string())),
            },
        }
    }

    pub fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        let cached_bucket = self.buckets_cache.get(bucket_id);
        match cached_bucket {
            Some(bucket) => Ok(bucket.clone()),
            None => Err(DatastoreError::NoSuchBucket(bucket_id.to_string())),
        }
    }

    pub fn get_buckets(&self) -> HashMap<String, Bucket> {
        self.buckets_cache.clone()
    }

    /// Serialize an export one event at a time using the caller's connection.
    /// Returns the bucket ID for a single-bucket export (for download naming).
    /// Events are limited to those overlapping `[start, end]`, cut to it.
    pub fn write_export(
        &self,
        conn: &Connection,
        bucket_id: Option<&str>,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        writer: impl std::io::Write,
    ) -> Result<Option<String>, DatastoreError> {
        crate::export::write_export(
            conn,
            self.db_version,
            &self.buckets_cache,
            bucket_id,
            start,
            end,
            writer,
        )?;
        Ok(bucket_id.map(str::to_owned).or_else(|| {
            (self.buckets_cache.len() == 1)
                .then(|| self.buckets_cache.keys().next().unwrap().clone())
        }))
    }

    /// Stream one bucket's events as RFC-4180 CSV, one row at a time.
    ///
    /// Uses the same filters, clipping, and corrupt-row policy as `get_events`.
    pub fn write_events_csv(
        &self,
        conn: &Connection,
        bucket_id: &str,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
        limit: Option<u64>,
        writer: impl std::io::Write,
    ) -> Result<(), DatastoreError> {
        crate::export::write_events_csv(
            conn,
            self.db_version,
            &self.buckets_cache,
            bucket_id,
            start,
            end,
            limit,
            writer,
        )
    }

    pub fn insert_events(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        mut events: Vec<Event>,
    ) -> Result<Vec<Event>, DatastoreError> {
        let mut bucket = self.get_bucket(bucket_id)?;
        // Check every event before writing any: the worker shares one
        // transaction across requests, so a failure halfway through would
        // leave the earlier events of this request stored.
        let nanos = events
            .iter()
            .map(event_nanos)
            .collect::<Result<Vec<_>, _>>()?;

        // `events.id` is global to all buckets, so INSERT OR REPLACE would move (and so
        // delete) another bucket's event when handed its id. Refuse that, up front for the
        // same all-or-nothing reason as above.
        validate_event_ids(conn, bucket_id, bucket.bid, &events)?;

        let bid = bucket.bid.unwrap();
        let mut rows_changed: i64 = 0;
        let mut stmt = match conn.prepare_cached(
            "
                INSERT OR REPLACE INTO events(bucketrow, id, starttime, endtime, data)
                VALUES (?1, ?2, ?3, ?4, ?5)",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare insert_events SQL statement: {err}"
                )))
            }
        };
        for (event, &(starttime_nanos, endtime_nanos)) in events.iter_mut().zip(nanos.iter()) {
            let data = serde_json::to_string(&event.data).unwrap();
            let res = stmt.execute([
                &bid,
                &event.id as &dyn ToSql,
                &starttime_nanos,
                &endtime_nanos,
                &data as &dyn ToSql,
            ]);
            match res {
                Ok(n) => {
                    rows_changed += n as i64;
                    self.update_endtime(&mut bucket, event);
                    let rowid = conn.last_insert_rowid();
                    event.id = Some(rowid);
                }
                Err(err) => {
                    return Err(DatastoreError::InternalError(format!(
                        "Failed to insert event: {event:?}, {err}"
                    )));
                }
            };
        }
        self.on_write_events(
            bid,
            rows_changed,
            nanos.iter().map(|&(s, e)| e.checked_sub(s)),
        );
        Ok(events)
    }

    pub fn delete_events_by_id(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        event_ids: Vec<i64>,
    ) -> Result<(), DatastoreError> {
        let mut bucket = self.get_bucket(bucket_id)?;
        let mut rows_changed: i64 = 0;
        let mut stmt = match conn.prepare_cached(
            "
                DELETE FROM events
                WHERE bucketrow = ?1 AND id = ?2",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare insert_events SQL statement: {err}"
                )))
            }
        };
        for id in event_ids {
            let res = stmt.execute([&bucket.bid.unwrap(), &id as &dyn ToSql]);
            match res {
                Ok(n) => rows_changed += n as i64,
                Err(err) => {
                    return Err(DatastoreError::InternalError(format!(
                        "Failed to delete event with id {id} in bucket {bucket_id}: {err:?}"
                    )));
                }
            };
        }
        // Deleting rows can only shrink max duration, so any cached bound stays valid.
        self.on_delete_rows(None, rows_changed);
        // Deletion can shrink (or empty) the bucket's time span. prefer_endtime_index
        // estimates selectivity from these cached bounds, so refresh them here -
        // otherwise a bucket trimmed down after this call keeps the stale, wider
        // span and can misjudge which index actually wins.
        self.refresh_bucket_bounds(conn, &mut bucket)?;
        Ok(())
    }

    /// Recompute a bucket's cached start/end bounds from the events table and
    /// update the bucket cache. Used after deletions, which unlike inserts can
    /// shrink the bucket's span rather than only extend it.
    fn refresh_bucket_bounds(
        &mut self,
        conn: &Connection,
        bucket: &mut Bucket,
    ) -> Result<(), DatastoreError> {
        let mut stmt = match conn
            .prepare_cached("SELECT min(starttime), max(endtime) FROM events WHERE bucketrow = ?1")
        {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare refresh_bucket_bounds SQL statement: {err}"
                )))
            }
        };
        let (start_ns, end_ns): (Option<i64>, Option<i64>) = match stmt
            .query_row([&bucket.bid.unwrap() as &dyn ToSql], |row| {
                Ok((row.get(0)?, row.get(1)?))
            }) {
            Ok(bounds) => bounds,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to query refresh_bucket_bounds SQL statement: {err:?}"
                )))
            }
        };
        bucket.metadata.start = start_ns.map(_datetime_from_nanos);
        bucket.metadata.end = end_ns.map(_datetime_from_nanos);
        self.buckets_cache.insert(bucket.id.clone(), bucket.clone());
        Ok(())
    }

    // TODO: Function for deleting events by timerange with limit

    fn update_endtime(&mut self, bucket: &mut Bucket, event: &Event) {
        let mut update = false;
        /* Potentially update start */
        match bucket.metadata.start {
            None => {
                bucket.metadata.start = Some(event.timestamp);
                update = true;
            }
            Some(current_start) => {
                if current_start > event.timestamp {
                    bucket.metadata.start = Some(event.timestamp);
                    update = true;
                }
            }
        }
        /* Potentially update end */
        let event_endtime = event.calculate_endtime();
        match bucket.metadata.end {
            None => {
                bucket.metadata.end = Some(event_endtime);
                update = true;
            }
            Some(current_end) => {
                if current_end < event_endtime {
                    bucket.metadata.end = Some(event_endtime);
                    update = true;
                }
            }
        }
        /* Update buchets_cache if start or end has been updated */
        if update {
            self.buckets_cache.insert(bucket.id.clone(), bucket.clone());
        }
    }

    pub fn replace_last_event(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        event_id: i64,
        event: &Event,
    ) -> Result<(), DatastoreError> {
        let mut bucket = self.get_bucket(bucket_id)?;

        // Use event ID directly instead of max(endtime) to avoid mismatch with get_events ordering
        let mut stmt = match conn.prepare_cached(
            "
                UPDATE events
                SET starttime = ?2, endtime = ?3, data = ?4
                WHERE bucketrow = ?1 AND id = ?5
            ",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare replace_last_event SQL statement: {err}"
                )))
            }
        };
        let (starttime_nanos, endtime_nanos) = event_nanos(event)?;
        let bid = bucket.bid.unwrap();
        let data = serde_json::to_string(&event.data).unwrap();
        match stmt.execute([
            &bid,
            &starttime_nanos,
            &endtime_nanos,
            &data as &dyn ToSql,
            &event_id,
        ]) {
            Ok(0) => {
                return Err(DatastoreError::InternalError(format!(
                    "replace_last_event matched 0 rows for event_id {event_id} - cache/DB inconsistency"
                )))
            }
            Ok(n) => {
                self.update_endtime(&mut bucket, event);
                self.on_write_events(bid, n as i64, [endtime_nanos.checked_sub(starttime_nanos)]);
            }
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to execute replace_last_event SQL statement: {err}"
                )))
            }
        };
        Ok(())
    }

    pub fn heartbeat(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        heartbeat: Event,
        pulsetime: f64,
        last_heartbeat: &mut HashMap<String, Option<Event>>,
    ) -> Result<Event, DatastoreError> {
        self.get_bucket(bucket_id)?;
        // Reject an unstorable heartbeat before merging it into the last event.
        event_nanos(&heartbeat)?;
        if !last_heartbeat.contains_key(bucket_id) {
            last_heartbeat.insert(bucket_id.to_string(), None);
        }
        let last_event = match last_heartbeat.remove(bucket_id).unwrap() {
            // last heartbeat is in cache
            Some(last_event) => last_event,
            None => {
                // last heartbeat was not in cache, fetch from DB
                let mut last_event_vec = self.get_events(conn, bucket_id, None, None, Some(1))?;
                match last_event_vec.pop() {
                    Some(last_event) => last_event,
                    None => {
                        // There was no last event, insert and return
                        let mut inserted = self.insert_events(conn, bucket_id, vec![heartbeat])?;
                        return Ok(inserted.pop().unwrap());
                    }
                }
            }
        };
        let inserted_heartbeat = match aw_transform::heartbeat(&last_event, &heartbeat, pulsetime) {
            Some(mut merged_heartbeat) => {
                debug!("Merged heartbeat successfully");
                // Use the event ID from last_event to ensure we update the correct row
                let event_id = last_event.id.ok_or_else(|| {
                    DatastoreError::InternalError("last_event has no ID".to_string())
                })?;
                self.replace_last_event(conn, bucket_id, event_id, &merged_heartbeat)?;
                // Preserve the event ID on the cached heartbeat so subsequent
                // heartbeats can look it up for replace_last_event
                merged_heartbeat.id = Some(event_id);
                merged_heartbeat
            }
            None => {
                debug!("Failed to merge heartbeat");
                // insert_events sets the ID on the events in the vec, so use the
                // returned event (with ID) instead of the original heartbeat
                let mut inserted = self.insert_events(conn, bucket_id, vec![heartbeat])?;
                inserted.pop().unwrap()
            }
        };
        last_heartbeat.insert(bucket_id.to_string(), Some(inserted_heartbeat.clone()));
        Ok(inserted_heartbeat)
    }

    pub fn get_event(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        event_id: i64,
    ) -> Result<Event, DatastoreError> {
        let bucket = self.get_bucket(bucket_id)?;

        let mut stmt = match conn.prepare_cached(
            "
                SELECT id, starttime, endtime, data
                FROM events
                WHERE bucketrow = ?1
                    AND id = ?2
                LIMIT 1
            ;",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare get_event SQL statement: {err}"
                )))
            }
        };

        let row = match stmt.query_row([&bucket.bid.unwrap(), &event_id], |row| {
            parse_event_row(row, None)
        }) {
            Ok(rows) => rows,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(DatastoreError::NoSuchEvent(bucket_id.to_string(), event_id))
            }
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to map get_event SQL statement: {err}"
                )))
            }
        };

        Ok(row)
    }

    fn get_events_inner(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
        limit_opt: Option<u64>,
        mode: EventRead,
    ) -> Result<Vec<Event>, DatastoreError> {
        let clip_to_query_range = matches!(mode, EventRead::Clipped);
        let strict_rows = matches!(mode, EventRead::UnclippedStrict);
        let bucket = self.get_bucket(bucket_id)?;

        let mut list = Vec::new();

        if filter_excludes_everything(starttime_opt, endtime_opt) {
            return Ok(list);
        }
        // i64::MIN so None starttime means "all events including pre-epoch timestamps".
        // Using 0 (Unix epoch) silently drops events with negative nanosecond timestamps.
        let starttime_filter_ns: i64 = starttime_opt.map_or(i64::MIN, filter_nanos);
        let endtime_filter_ns: i64 = endtime_opt.map_or(i64::MAX, filter_nanos);
        if starttime_filter_ns > endtime_filter_ns {
            warn!("Starttime in event query was lower than endtime!");
            return Ok(list);
        }
        let limit = match limit_opt {
            Some(l) => l as i64,
            None => -1,
        };

        let bid = bucket.bid.unwrap();
        // A large page over a short tail (aw-sync's resume) rarely fills, and the
        // ordered starttime scan then walks the whole bucket. Stop it at the
        // oldest start that can still match. Finding that start reads the whole
        // tail, so only do it for the newest page (no `end`), not for every page
        // of a long walk back.
        let tail_page = self.db_version >= 6
            && endtime_opt.is_none()
            && limit_opt.is_some_and(|limit| limit >= 500)
            && prefer_endtime_index(&bucket, starttime_filter_ns, endtime_filter_ns, None);
        let floor = if tail_page {
            "AND starttime >= (
                 SELECT min(starttime)
                 FROM events INDEXED BY events_bucketrow_endtime_starttime_index
                 WHERE bucketrow = ?1 AND endtime >= ?2)"
        } else {
            ""
        };
        // That floor is tighter than one from the bucket's longest event.
        let plan = if tail_page {
            if prefer_endtime_index(&bucket, starttime_filter_ns, endtime_filter_ns, limit_opt) {
                IntervalQueryPlan::EndtimeIndex
            } else {
                IntervalQueryPlan::UnboundedStarttime
            }
        } else {
            self.plan_interval_query(
                conn,
                &bucket,
                starttime_filter_ns,
                endtime_filter_ns,
                limit_opt,
            )
        };
        let mut stmt = match plan {
            IntervalQueryPlan::BoundedStarttime { .. } => conn.prepare_cached(
                "SELECT id, starttime, endtime, data
                 FROM events INDEXED BY events_bucketrow_starttime_endtime_index
                 WHERE bucketrow = ?1 AND starttime >= ?2 AND starttime <= ?3 AND endtime >= ?4
                 ORDER BY starttime DESC, endtime ASC, id ASC LIMIT ?5",
            ),
            IntervalQueryPlan::UnboundedStarttime | IntervalQueryPlan::EndtimeIndex => {
                let source = events_source(
                    self.db_version,
                    matches!(plan, IntervalQueryPlan::EndtimeIndex),
                );
                let sql = format!(
                    "SELECT id, starttime, endtime, data
                     FROM {source}
                     WHERE bucketrow = ?1 AND endtime >= ?2 AND starttime <= ?3 {floor}
                     ORDER BY starttime DESC, endtime ASC, id ASC LIMIT ?4"
                );
                conn.prepare_cached(&sql)
            }
        }
        .map_err(|err| {
            DatastoreError::InternalError(format!(
                "Failed to prepare get_events SQL statement: {err}"
            ))
        })?;

        let mut rows = match plan {
            IntervalQueryPlan::BoundedStarttime { lower_start_ns } => stmt.query([
                &bid,
                &lower_start_ns,
                &endtime_filter_ns,
                &starttime_filter_ns,
                &limit,
            ]),
            IntervalQueryPlan::UnboundedStarttime | IntervalQueryPlan::EndtimeIndex => {
                stmt.query([&bid, &starttime_filter_ns, &endtime_filter_ns, &limit])
            }
        }
        .map_err(|err| {
            DatastoreError::InternalError(format!("Failed to map get_events SQL statement: {err}"))
        })?;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(err) => {
                    if strict_rows {
                        return Err(DatastoreError::InternalError(format!(
                            "Failed to read events in bucket {bucket_id}: {err}"
                        )));
                    }
                    warn!("Failed to read events in bucket {}: {}", bucket_id, err);
                    break;
                }
            };
            match parse_event_row(
                row,
                clip_to_query_range.then_some((starttime_filter_ns, endtime_filter_ns)),
            ) {
                Ok(event) => list.push(event),
                Err(err) => {
                    if strict_rows {
                        // Recovery must never treat a partially read source as
                        // complete: a swallowed row error would let the union
                        // commit `done` on truncated history and skip the
                        // source forever. Parsing failures are content errors;
                        // SQLite stepping failures above remain operational.
                        return Err(DatastoreError::CorruptEvent(format!(
                            "Corrupt event in bucket {bucket_id}: {err}"
                        )));
                    }
                    warn!("Corrupt event in bucket {}: {}", bucket_id, err);
                }
            };
        }

        Ok(list)
    }

    pub fn get_events(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
        limit_opt: Option<u64>,
    ) -> Result<Vec<Event>, DatastoreError> {
        self.get_events_inner(
            conn,
            bucket_id,
            starttime_opt,
            endtime_opt,
            limit_opt,
            EventRead::Clipped,
        )
    }

    pub fn get_events_unclipped(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
        limit_opt: Option<u64>,
    ) -> Result<Vec<Event>, DatastoreError> {
        self.get_events_inner(
            conn,
            bucket_id,
            starttime_opt,
            endtime_opt,
            limit_opt,
            EventRead::Unclipped,
        )
    }

    /// Like [`Self::get_events_unclipped`], but propagates a corrupt event row
    /// instead of logging and skipping it. Recovery unions use this so a source
    /// that reads only partially rolls back rather than committing truncated
    /// history as `done`.
    pub fn get_events_unclipped_strict(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
        limit_opt: Option<u64>,
    ) -> Result<Vec<Event>, DatastoreError> {
        self.get_events_inner(
            conn,
            bucket_id,
            starttime_opt,
            endtime_opt,
            limit_opt,
            EventRead::UnclippedStrict,
        )
    }

    /// Fetch up to `limit` events with `id > since_rowid`, ordered ASC by rowid.
    /// This is the cursor used by aw-sync to detect late-arriving backfill events
    /// that would be invisible to timestamp-based resume logic.
    ///
    /// Returns `(events, max_scanned_rowid)` where `max_scanned_rowid` is the
    /// highest rowid inspected, including rows whose data could not be parsed.
    /// Using `max_scanned_rowid` as the next cursor ensures corrupt rows never
    /// permanently block later valid events.
    pub fn get_events_since_rowid(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
        since_rowid: i64,
        limit_opt: Option<u64>,
    ) -> Result<(Vec<Event>, i64), DatastoreError> {
        let bucket = self.get_bucket(bucket_id)?;
        let bucket_bid = match bucket.bid {
            Some(bid) => bid,
            None => {
                return Err(DatastoreError::InternalError(format!(
                    "Bucket '{bucket_id}' has no internal rowid"
                )))
            }
        };
        let limit: i64 = limit_opt.map(|l| l as i64).unwrap_or(-1);
        let mut stmt = conn.prepare_cached(ROWID_PAGE_SQL).map_err(|e| {
            DatastoreError::InternalError(format!("Failed to prepare get_events_since_rowid: {e}"))
        })?;
        // Extract the id from every row before attempting full parse so that
        // corrupt rows still advance the cursor (preventing a permanent stall).
        let rows = stmt
            .query_map([&bucket_bid, &since_rowid, &limit], |row| {
                let id: i64 = row.get(0)?;
                Ok((id, parse_event_row(row, None)))
            })
            .map_err(|e| {
                DatastoreError::InternalError(format!(
                    "Failed to query get_events_since_rowid: {e}"
                ))
            })?;
        let mut list = Vec::new();
        let mut max_scanned_rowid = since_rowid;
        for row in rows {
            // A failed SQLite step is not a malformed event. Returning a
            // partial page here could be mistaken for a successful end of data.
            let (id, event_result) = row.map_err(|err| {
                DatastoreError::InternalError(format!(
                    "Failed to read rowid page in bucket {bucket_id}: {err}"
                ))
            })?;
            max_scanned_rowid = max_scanned_rowid.max(id);
            match event_result {
                Ok(event) => list.push(event),
                Err(err) => {
                    warn!("Corrupt event id={id} in bucket {bucket_id} (rowid scan): {err}")
                }
            }
        }
        Ok((list, max_scanned_rowid))
    }

    /// Return the highest rowid currently stored for `bucket_id`, or 0 if the
    /// bucket is empty. Used to detect rollbacks and avoid a trailing page read.
    pub fn get_max_event_rowid(
        &mut self,
        conn: &Connection,
        bucket_id: &str,
    ) -> Result<i64, DatastoreError> {
        let bucket = self.get_bucket(bucket_id)?;
        let bucket_bid = match bucket.bid {
            Some(bid) => bid,
            None => return Ok(0),
        };
        let source = events_source(self.db_version, false);
        let sql = format!("SELECT COALESCE(MAX(id), 0) FROM {source} WHERE bucketrow = ?1");
        let mut stmt = conn.prepare_cached(&sql).map_err(|e| {
            DatastoreError::InternalError(format!("Failed to prepare get_max_event_rowid: {e}"))
        })?;
        let max_rowid: i64 = stmt
            .query_row([&bucket_bid], |row| row.get(0))
            .map_err(|e| {
                DatastoreError::InternalError(format!("Failed to query max event rowid: {e}"))
            })?;
        Ok(max_rowid)
    }

    pub fn get_event_count(
        &self,
        conn: &Connection,
        bucket_id: &str,
        starttime_opt: Option<DateTime<Utc>>,
        endtime_opt: Option<DateTime<Utc>>,
    ) -> Result<i64, DatastoreError> {
        let bucket = self.get_bucket(bucket_id)?;

        if filter_excludes_everything(starttime_opt, endtime_opt) {
            return Ok(0);
        }
        // Same default range as get_events_inner: None includes pre-epoch events.
        let starttime_filter_ns: i64 = starttime_opt.map_or(i64::MIN, filter_nanos);
        let endtime_filter_ns: i64 = endtime_opt.map_or(i64::MAX, filter_nanos);
        // Same bound check as get_events_inner, so a zero-length range counts the
        // events that get_events returns for it.
        if starttime_filter_ns > endtime_filter_ns {
            warn!("Endtime in event count query was lower than starttime!");
            return Ok(0);
        }

        let bid = bucket.bid.unwrap();
        let plan =
            self.plan_interval_query(conn, &bucket, starttime_filter_ns, endtime_filter_ns, None);
        let mut stmt = match plan {
            IntervalQueryPlan::BoundedStarttime { .. } => conn.prepare_cached(
                "SELECT count(*)
                 FROM events INDEXED BY events_bucketrow_starttime_endtime_index
                 WHERE bucketrow = ?1 AND starttime >= ?2 AND starttime <= ?3 AND endtime >= ?4",
            ),
            IntervalQueryPlan::UnboundedStarttime | IntervalQueryPlan::EndtimeIndex => {
                let source = events_source(
                    self.db_version,
                    matches!(plan, IntervalQueryPlan::EndtimeIndex),
                );
                let sql = format!(
                    "SELECT count(*) FROM {source}
                     WHERE bucketrow = ?1 AND endtime >= ?2 AND starttime <= ?3"
                );
                conn.prepare_cached(&sql)
            }
        }
        .map_err(|err| {
            DatastoreError::InternalError(format!(
                "Failed to prepare get_event_count SQL statement: {err}",
            ))
        })?;

        let count = match plan {
            IntervalQueryPlan::BoundedStarttime { lower_start_ns } => stmt.query_row(
                [
                    &bid,
                    &lower_start_ns,
                    &endtime_filter_ns,
                    &starttime_filter_ns,
                ],
                |row| row.get(0),
            ),
            IntervalQueryPlan::UnboundedStarttime | IntervalQueryPlan::EndtimeIndex => stmt
                .query_row([&bid, &starttime_filter_ns, &endtime_filter_ns], |row| {
                    row.get(0)
                }),
        }
        .map_err(|err| {
            DatastoreError::InternalError(format!(
                "Failed to query get_event_count SQL statement: {err}"
            ))
        })?;

        Ok(count)
    }

    pub fn insert_key_value(
        &self,
        conn: &Connection,
        key: &str,
        data: &str,
    ) -> Result<(), DatastoreError> {
        let mut stmt = match conn.prepare_cached(
            "
                INSERT OR REPLACE INTO key_value(key, value, last_modified)
                VALUES (?1, ?2, ?3)",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare insert_value SQL statement: {err}"
                )))
            }
        };
        let timestamp = Utc::now().timestamp();
        if let Err(err) = stmt.execute(params![key, data, &timestamp]) {
            return Err(DatastoreError::InternalError(format!(
                "Failed to insert key-value pair: {key}: {err}"
            )));
        }
        Ok(())
    }

    pub fn delete_key_value(&self, conn: &Connection, key: &str) -> Result<(), DatastoreError> {
        conn.execute("DELETE FROM key_value WHERE key = ?1", [key])
            .map_err(|err| {
                DatastoreError::InternalError(format!("Failed to delete key-value pair: {err}"))
            })?;
        Ok(())
    }

    pub fn get_key_value(&self, conn: &Connection, key: &str) -> Result<String, DatastoreError> {
        let mut stmt = match conn.prepare_cached(
            "
                SELECT * FROM key_value WHERE KEY = ?1",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to prepare get_value SQL statement: {err}"
                )))
            }
        };

        match stmt.query_row([key], |row| row.get(1)) {
            Ok(result) => Ok(result),
            Err(err) => match err {
                rusqlite::Error::QueryReturnedNoRows => {
                    Err(DatastoreError::NoSuchKey(key.to_string()))
                }
                _ => Err(DatastoreError::InternalError(format!(
                    "Get value query failed for key {key}"
                ))),
            },
        }
    }

    pub fn get_key_values(
        &self,
        conn: &Connection,
        pattern: &str,
    ) -> Result<HashMap<String, String>, DatastoreError> {
        let mut stmt =
            match conn.prepare_cached("SELECT key, value FROM key_value WHERE key LIKE ?") {
                Ok(stmt) => stmt,
                Err(err) => {
                    return Err(DatastoreError::InternalError(format!(
                        "Failed to prepare get_value SQL statement: {err}"
                    )))
                }
            };

        let mut output = HashMap::<String, String>::new();
        // Rusqlite's get wants index and item type as parameters.
        let result = stmt.query_map([pattern], |row| {
            Ok((row.get::<usize, String>(0)?, row.get::<usize, String>(1)))
        });
        match result {
            Ok(settings) => {
                for row in settings {
                    let (key, value) = row.map_err(|err| {
                        DatastoreError::InternalError(format!("Failed to read settings row: {err}"))
                    })?;
                    // Only return keys starting with "settings.".
                    if !key.starts_with("settings.") {
                        continue;
                    }
                    let value = value.map_err(|err| {
                        DatastoreError::InternalError(format!(
                            "Failed to read settings value for key {key:?}: {err}"
                        ))
                    })?;
                    output.insert(key, value);
                }
                Ok(output)
            }
            Err(err) => match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(output),
                _ => Err(DatastoreError::InternalError(
                    "Failed to get settings".to_string(),
                )),
            },
        }
    }

    /// Renames a bucket from `old_id` to `new_id`.
    /// Events are left untouched because they reference the integer row ID, not the name.
    /// Returns `NoSuchBucket` if `old_id` does not exist, or `BucketAlreadyExists` if
    /// `new_id` is already taken.
    pub fn rename_bucket(
        &mut self,
        conn: &Connection,
        old_id: &str,
        new_id: &str,
    ) -> Result<(), DatastoreError> {
        if !self.buckets_cache.contains_key(old_id) {
            return Err(DatastoreError::NoSuchBucket(old_id.to_string()));
        }
        if self.buckets_cache.contains_key(new_id) {
            return Err(DatastoreError::BucketAlreadyExists(new_id.to_string()));
        }

        match conn.execute(
            "UPDATE buckets SET name = ?1 WHERE name = ?2",
            [new_id, old_id],
        ) {
            Ok(0) => Err(DatastoreError::NoSuchBucket(old_id.to_string())),
            Ok(_) => {
                info!("Renamed bucket '{}' to '{}'", old_id, new_id);
                // Update the in-memory cache: remove the old entry and re-insert under the new id.
                if let Some(mut bucket) = self.buckets_cache.remove(old_id) {
                    bucket.id = new_id.to_string();
                    self.buckets_cache.insert(new_id.to_string(), bucket);
                }
                Ok(())
            }
            Err(err) => Err(DatastoreError::InternalError(format!(
                "Failed to rename bucket '{}' to '{}': {err}",
                old_id, new_id
            ))),
        }
    }

    /// Migrates all buckets whose hostname is "unknown" or "Unknown" to `new_hostname`.
    /// Events are left untouched; only the bucket metadata is updated.
    /// Returns the number of buckets that were updated.
    pub fn migrate_hostname(
        &mut self,
        conn: &Connection,
        new_hostname: &str,
    ) -> Result<usize, DatastoreError> {
        info!(
            "Migrating hostname from 'unknown'/'Unknown' to '{}'",
            new_hostname
        );

        let updated = match conn.execute(
            "UPDATE buckets SET hostname = ?1 WHERE hostname = 'unknown' OR hostname = 'Unknown'",
            [new_hostname],
        ) {
            Ok(n) => n,
            Err(err) => {
                return Err(DatastoreError::InternalError(format!(
                    "Failed to migrate hostname: {err}"
                )))
            }
        };

        if updated > 0 {
            info!("Migrated hostname for {} bucket(s)", updated);
            // Refresh the in-memory cache so callers see the new hostnames immediately.
            self.get_stored_buckets(conn)?;
        } else {
            info!("No buckets with hostname 'unknown'/'Unknown' found; nothing to migrate");
        }

        Ok(updated)
    }

    /// Migrates all buckets whose name starts with `aw-watcher-android-test` to use
    /// `aw-watcher-android` instead. This covers the old production bucket naming
    /// convention (e.g. `aw-watcher-android-test_phone` → `aw-watcher-android_phone`).
    ///
    /// If the destination already exists, disjoint legacy events are moved into it.
    /// Events that overlap a destination or another legacy event stay in the legacy
    /// bucket so the migration cannot create overlapping activity records. The legacy
    /// bucket is deleted only after it is empty.
    /// Returns the number of legacy buckets that were fully renamed or merged.
    pub fn migrate_test_bucket_names(
        &mut self,
        conn: &Connection,
    ) -> Result<usize, DatastoreError> {
        info!("Migrating '{OLD_ANDROID_PREFIX}' bucket names to '{NEW_ANDROID_PREFIX}'");
        let legacy_ids: Vec<String> = self
            .buckets_cache
            .keys()
            .filter(|id| id.starts_with(OLD_ANDROID_PREFIX))
            .cloned()
            .collect();
        let mut migrated = 0;
        let mut cache_dirty = false;

        for old_id in legacy_ids {
            let new_id = old_id.replacen(OLD_ANDROID_PREFIX, NEW_ANDROID_PREFIX, 1);
            if let Some(new_bucket) = self.buckets_cache.get(&new_id).cloned() {
                let old_bucket = self
                    .buckets_cache
                    .get(&old_id)
                    .cloned()
                    .ok_or_else(|| DatastoreError::NoSuchBucket(old_id.clone()))?;

                // Move only events that do not overlap the destination or another
                // legacy event. A single overlapping cutover heartbeat must not strand
                // years of disjoint history in the legacy bucket (ActivityWatch/aw-android#243).
                //
                // Overlaps are found with one sorted scan over both buckets instead of a
                // correlated `NOT EXISTS` subquery per legacy event: that subquery had no
                // lower bound on `starttime`, so it scanned every earlier event again for
                // each row (O(n^2)). With a couple of years of Android history it kept the
                // single datastore worker busy for hours, which blanked the web UI and
                // produced ANRs in every main-thread datastore call (aw-android#261).
                let movable = movable_legacy_event_ids(conn, old_bucket.bid, new_bucket.bid)
                    .map_err(|err| {
                        DatastoreError::InternalError(format!(
                            "Failed to find mergeable events in '{}': {err}",
                            old_id
                        ))
                    })?;
                move_events_to_bucket(conn, new_bucket.bid, &movable).map_err(|err| {
                    DatastoreError::InternalError(format!(
                        "Failed to merge bucket '{}' into '{}': {err}",
                        old_id, new_id
                    ))
                })?;
                cache_dirty = true;

                let remaining: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM events WHERE bucketrow = ?1",
                        [old_bucket.bid],
                        |row| row.get(0),
                    )
                    .map_err(|err| {
                        DatastoreError::InternalError(format!(
                            "Failed to count leftover events in '{}': {err}",
                            old_id
                        ))
                    })?;
                if remaining == 0 {
                    conn.execute("DELETE FROM buckets WHERE id = ?1", [old_bucket.bid])
                        .map_err(|err| {
                            DatastoreError::InternalError(format!(
                                "Failed to remove merged bucket '{}': {err}",
                                old_id
                            ))
                        })?;
                    info!("Merged legacy bucket '{}' into '{}'", old_id, new_id);
                    migrated += 1;
                } else {
                    warn!(
                        "Partially merged '{}' into '{}'; {} overlapping event(s) remain in the legacy bucket",
                        old_id, new_id, remaining
                    );
                }
            } else {
                conn.execute(
                    "UPDATE buckets SET name = ?1 WHERE name = ?2",
                    [&new_id, &old_id],
                )
                .map_err(|err| {
                    DatastoreError::InternalError(format!(
                        "Failed to rename bucket '{}' to '{}': {err}",
                        old_id, new_id
                    ))
                })?;
                info!("Renamed legacy bucket '{}' to '{}'", old_id, new_id);
                migrated += 1;
                cache_dirty = true;
            }
        }

        if cache_dirty {
            self.get_stored_buckets(conn)?;
        }
        Ok(migrated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rowid_page_seeks_after_cursor_without_sorting() {
        let conn = Connection::open_in_memory().unwrap();
        let _ds = DatastoreInstance::new(&conn, true).unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {ROWID_PAGE_SQL}");
        let plan = conn
            .prepare(&sql)
            .unwrap()
            .query_map([1, 100, 5], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(
            plan.contains("rowid>?") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }

    #[test]
    fn strict_event_read_propagates_sqlite_step_errors() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        let bucket = Bucket {
            id: "test".to_owned(),
            _type: "test".to_owned(),
            client: "test".to_owned(),
            hostname: "test".to_owned(),
            bid: None,
            created: None,
            data: Default::default(),
            metadata: Default::default(),
            events: None,
            last_updated: None,
        };
        ds.create_bucket(&conn, bucket).unwrap();
        // A view deterministically raises an SQLite execution error while
        // stepping the query, rather than an event-content conversion error.
        // Use the v4 read path, which does not require named table indexes.
        ds.db_version = 4;
        conn.execute_batch(
            "ALTER TABLE events RENAME TO saved_events;
             CREATE VIEW events AS SELECT abs(-9223372036854775808) AS id,
                 1 AS bucketrow, 0 AS starttime, 1 AS endtime, '{}' AS data;",
        )
        .unwrap();
        let err = ds
            .get_events_unclipped_strict(&conn, "test", None, None, None)
            .unwrap_err();
        assert!(
            matches!(&err, DatastoreError::InternalError(message) if message.contains("integer overflow")),
            "SQLite execution errors must not be deferred as corrupt content: {err:?}"
        );
        let err = ds
            .get_events_since_rowid(&conn, "test", 0, Some(5))
            .unwrap_err();
        assert!(
            matches!(&err, DatastoreError::InternalError(message) if message.contains("integer overflow")),
            "a failed rowid page must not be reported as a successful partial pull: {err:?}"
        );
    }

    /// Minimal legacy (Python aw-server/peewee) sqlite db fixture: one
    /// bucket, one event. Schema mirrors what `legacy_import` expects.
    fn write_fixture_legacy_db(path: &std::path::Path) {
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
        conn.execute(
            "INSERT INTO eventmodel (bucket_id, timestamp, duration, datastr) VALUES (?1, ?2, ?3, ?4)",
            params![bucket_key, "2026-01-01 10:00:00+00:00", 5.0, "{}"],
        )
        .unwrap();
    }

    #[test]
    fn ensure_legacy_import_skips_after_first_init_unless_forced() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy_path = tmp.path().join("legacy.db");
        write_fixture_legacy_db(&legacy_path);

        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();

        // First call: first_init is true (freshly created datastore), so the
        // import runs automatically.
        assert!(ds
            .ensure_legacy_import(&conn, Some(legacy_path.to_str().unwrap()), false)
            .unwrap());
        assert_eq!(ds.get_buckets().len(), 1);

        // Second call without force: first_init is now false (this is
        // exactly ActivityWatch/aw-server-rust#546 — a restart of an
        // already-initialized datastore). Must skip, not re-run or panic.
        assert!(!ds
            .ensure_legacy_import(&conn, Some(legacy_path.to_str().unwrap()), false)
            .unwrap());

        // With force=true (`aw-server --import-legacy`): runs again. The
        // fixture is unchanged, so this also proves the merge path is
        // idempotent instead of panicking on BucketAlreadyExists.
        assert!(ds
            .ensure_legacy_import(&conn, Some(legacy_path.to_str().unwrap()), true)
            .unwrap());
        let bucket_id = ds.get_buckets().keys().next().unwrap().clone();
        let events = ds.get_events(&conn, &bucket_id, None, None, None).unwrap();
        assert_eq!(
            events.len(),
            1,
            "forced re-import must not duplicate events"
        );
    }
}

#[cfg(test)]
mod inference_tests {
    use super::*;

    /// `_infer_db_version` must name the exact version, not just a version the
    /// migrations would happen to repair: a v4 schema inferred as v5 would skip
    /// the v4->v5 migration. `_create_tables(conn, 0)` builds the newest schema.
    #[test]
    fn infer_db_version_identifies_current_schema() {
        let conn = Connection::open_in_memory().unwrap();
        _create_tables(&conn, 0);
        assert_eq!(_infer_db_version(&conn), NEWEST_DB_VERSION);
    }

    #[test]
    fn infer_db_version_zero_for_empty_db() {
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(_infer_db_version(&conn), 0);
    }

    /// The v6 per-bucket seeks must report the same bounds as the join that older
    /// dbs still use, including for an event that starts earlier but ends last.
    #[test]
    fn get_stored_buckets_indexed_matches_group_by() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        assert_eq!(ds.db_version, NEWEST_DB_VERSION);

        let make_bucket = |id: &str| Bucket {
            bid: None,
            id: id.to_string(),
            _type: "test".to_string(),
            client: "test".to_string(),
            hostname: "host".to_string(),
            created: Some(DateTime::from_timestamp(1_700_000_000, 0).unwrap()),
            data: serde_json::Map::new(),
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        for id in ["empty", "pre_epoch", "overlapping_long", "single_zero_dur"] {
            ds.create_bucket(&conn, make_bucket(id)).unwrap();
        }

        let mk_event = |secs: i64, nanos: u32, dur_ms: i64| Event {
            id: None,
            timestamp: DateTime::from_timestamp(secs, nanos).unwrap(),
            duration: Duration::milliseconds(dur_ms),
            data: serde_json::Map::new(),
        };

        ds.insert_events(
            &conn,
            "pre_epoch",
            vec![mk_event(-100, 500_000_000, 2_000), mk_event(10, 0, 5_000)],
        )
        .unwrap();
        // Earlier event spans past the later-starting event's endtime.
        ds.insert_events(
            &conn,
            "overlapping_long",
            vec![
                mk_event(1_000, 0, 600_000), // ends at 1600
                mk_event(1_200, 0, 10_000),  // starts later, ends at 1210
            ],
        )
        .unwrap();
        ds.insert_events(&conn, "single_zero_dur", vec![mk_event(500, 123, 0)])
            .unwrap();

        // Reload with v6 indexed subqueries.
        let ds_v6 = DatastoreInstance::new(&conn, false).unwrap();
        let v6_buckets = ds_v6.get_buckets();

        // Force the legacy GROUP BY path on the same connection by setting db_version = 5.
        let mut ds_legacy = DatastoreInstance::new(&conn, false).unwrap();
        ds_legacy.db_version = 5;
        ds_legacy.reload_buckets(&conn).unwrap();
        let legacy_buckets = ds_legacy.get_buckets();

        assert_eq!(v6_buckets.len(), legacy_buckets.len());
        for (id, legacy_b) in &legacy_buckets {
            let v6_b = v6_buckets.get(id).expect("bucket present in v6 result");
            assert_eq!(
                (v6_b.metadata.start, v6_b.metadata.end),
                (legacy_b.metadata.start, legacy_b.metadata.end),
                "metadata mismatch for bucket '{id}'"
            );
            assert_eq!(v6_b.bid, legacy_b.bid);
            assert_eq!(v6_b.hostname, legacy_b.hostname);
        }

        // Spot-check the tricky cases directly.
        assert_eq!(v6_buckets["empty"].metadata.start, None);
        assert_eq!(v6_buckets["empty"].metadata.end, None);
        assert_eq!(
            v6_buckets["overlapping_long"].metadata.start,
            Some(DateTime::from_timestamp(1_000, 0).unwrap())
        );
        assert_eq!(
            v6_buckets["overlapping_long"].metadata.end,
            Some(DateTime::from_timestamp(1_600, 0).unwrap())
        );
        assert_eq!(
            v6_buckets["pre_epoch"].metadata.start,
            Some(DateTime::from_timestamp(-100, 500_000_000).unwrap())
        );
        assert_eq!(
            v6_buckets["single_zero_dur"].metadata.start,
            Some(DateTime::from_timestamp(500, 123).unwrap())
        );
        assert_eq!(
            v6_buckets["single_zero_dur"].metadata.end,
            Some(DateTime::from_timestamp(500, 123).unwrap())
        );
    }

    /// The floor on large limited reads must not drop a row: an event that
    /// started long before the queried tail still overlaps it.
    #[test]
    fn limited_tail_read_keeps_events_that_started_earlier() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let at = |secs: i64| base + Duration::seconds(secs);
        ds.create_bucket(
            &conn,
            Bucket {
                bid: None,
                id: "tail".to_string(),
                _type: "test".to_string(),
                client: "test".to_string(),
                hostname: "host".to_string(),
                created: Some(base),
                data: serde_json::Map::new(),
                metadata: BucketMetadata::default(),
                events: None,
                last_updated: None,
            },
        )
        .unwrap();
        let mk = |start: i64, duration: i64| Event {
            id: None,
            timestamp: at(start),
            duration: Duration::seconds(duration),
            data: serde_json::Map::new(),
        };
        // The second event starts far before the tail and ends inside it.
        ds.insert_events(
            &conn,
            "tail",
            vec![
                mk(0, 60),
                mk(100, 1_000_000),
                mk(999_900, 60),
                mk(1_000_000, 10),
            ],
        )
        .unwrap();

        let tail = ds
            .get_events(&conn, "tail", Some(at(999_900)), None, Some(5000))
            .unwrap();
        assert_eq!(
            tail.iter().map(|e| e.timestamp).collect::<Vec<_>>(),
            vec![at(1_000_000), at(999_900), at(999_900)],
            "the long event is returned, clipped to the query start"
        );
        let nothing = ds
            .get_events(&conn, "tail", Some(at(2_000_000)), None, Some(5000))
            .unwrap();
        assert!(nothing.is_empty());
    }
}

#[cfg(test)]
mod interval_bound_tests {
    use super::*;
    use crate::Datastore;

    fn make_bucket(id: &str) -> Bucket {
        Bucket {
            id: id.to_owned(),
            _type: "test".to_owned(),
            client: "test".to_owned(),
            hostname: "test".to_owned(),
            bid: None,
            created: None,
            data: Default::default(),
            metadata: Default::default(),
            events: None,
            last_updated: None,
        }
    }

    fn ev(start_s: i64, dur_s: i64, label: &str) -> Event {
        let mut data = serde_json::Map::new();
        data.insert("label".into(), Value::String(label.into()));
        Event {
            id: None,
            timestamp: DateTime::from_timestamp(start_s, 0).unwrap(),
            duration: Duration::seconds(dur_s),
            data,
        }
    }

    /// Compare `get_events`, `get_events_unclipped`, and `get_event_count` with
    /// duration-bounded planning against a v4-style unbounded reference query
    /// over overlapping, zero-duration, negative-duration, tied, and pre-epoch events.
    #[test]
    fn bounded_interval_queries_match_unbounded_reference() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        // Bounds are only used inside a transaction, as in the worker.
        conn.execute_batch("BEGIN").unwrap();
        ds.create_bucket(&conn, make_bucket("b")).unwrap();

        let base = 1_700_000_000i64;
        let span = 200 * 86_400i64;
        let events = vec![
            ev(-500, 100, "pre-epoch"),
            ev(base, 60, "start"),
            ev(base + 10_000, 3600, "hour-long"),
            ev(base + span / 2 - 7200, 10_000, "spans-mid"),
            ev(base + span / 2, 0, "zero-dur"),
            ev(base + span / 2, 120, "tie-1"),
            ev(base + span / 2, 120, "tie-2"),
            ev(base + span / 2 + 50, -30, "neg-dur"),
            ev(base + span - 60, 10, "recent"),
            ev(base + span, 5, "end"),
        ];
        ds.insert_events(&conn, "b", events).unwrap();

        // Separate reference instance forced to db_version = 4 (unbounded scan).
        let mut ref_ds = DatastoreInstance::new(&conn, false).unwrap();
        ref_ds.db_version = 4;
        // It took over the connection's rollback hook, and `ds` stops using
        // bounds without one, so test an instance that holds the hook.
        let shadowed_ds = ds;
        let mut ds = DatastoreInstance::new(&conn, false).unwrap();

        let mid = base + span / 2;
        let windows = [
            (None, None),
            (Some(-600), Some(-300)),
            (Some(base), Some(base + 500)),
            (Some(mid - 100), Some(mid + 100)),
            (Some(mid), Some(mid)),
            (Some(mid + 1000), Some(mid + 2000)),
            (Some(base + span - 100), Some(base + span + 100)),
            (Some(base + span + 1000), Some(base + span + 2000)),
        ];
        let limits = [None, Some(0), Some(1), Some(2), Some(50)];

        for (s_opt, e_opt) in windows {
            let s = s_opt.map(|t| DateTime::from_timestamp(t, 0).unwrap());
            let e = e_opt.map(|t| DateTime::from_timestamp(t, 0).unwrap());

            assert_eq!(
                ds.get_event_count(&conn, "b", s, e).unwrap(),
                ref_ds.get_event_count(&conn, "b", s, e).unwrap(),
                "count mismatch for ({s_opt:?}, {e_opt:?})"
            );

            for lim in limits {
                let got_clipped = ds.get_events(&conn, "b", s, e, lim).unwrap();
                let exp_clipped = ref_ds.get_events(&conn, "b", s, e, lim).unwrap();
                assert_eq!(
                    serde_json::to_value(&got_clipped).unwrap(),
                    serde_json::to_value(&exp_clipped).unwrap(),
                    "clipped mismatch for ({s_opt:?}, {e_opt:?}, {lim:?})"
                );

                let got_unclipped = ds.get_events_unclipped(&conn, "b", s, e, lim).unwrap();
                let exp_unclipped = ref_ds.get_events_unclipped(&conn, "b", s, e, lim).unwrap();
                assert_eq!(
                    serde_json::to_value(&got_unclipped).unwrap(),
                    serde_json::to_value(&exp_unclipped).unwrap(),
                    "unclipped mismatch for ({s_opt:?}, {e_opt:?}, {lim:?})"
                );
            }
        }

        // Verify the bounded plan was actually selected for a middle window.
        let bucket = ds.get_bucket("b").unwrap();
        let plan = ds.plan_interval_query(
            &conn,
            &bucket,
            (mid - 100) * 1_000_000_000,
            (mid + 100) * 1_000_000_000,
            None,
        );
        assert!(
            matches!(plan, IntervalQueryPlan::BoundedStarttime { .. }),
            "expected BoundedStarttime for middle window, got {plan:?}"
        );
        let plan = shadowed_ds.plan_interval_query(
            &conn,
            &bucket,
            (mid - 100) * 1_000_000_000,
            (mid + 100) * 1_000_000_000,
            None,
        );
        assert!(
            !matches!(plan, IntervalQueryPlan::BoundedStarttime { .. }),
            "used a bound without seeing rollbacks: {plan:?}"
        );
    }

    /// Inserting a longer event, merging a longer heartbeat, or mutating SQLite
    /// directly on the same connection must never let a stale duration bound
    /// hide an overlapping event.
    #[test]
    fn duration_bound_updates_on_writes_and_invalidates_on_raw_sql() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        // Bounds are only used inside a transaction, as in the worker.
        conn.execute_batch("BEGIN").unwrap();
        ds.create_bucket(&conn, make_bucket("b")).unwrap();

        let base = 1_700_000_000i64;
        let span = 100 * 86_400i64;
        ds.insert_events(
            &conn,
            "b",
            vec![ev(base, 10, "a"), ev(base + span, 10, "z")],
        )
        .unwrap();

        // Trigger duration cache population (middle query -> max_duration = 10s).
        let mid = base + span / 2;
        let mid_dt = DateTime::from_timestamp(mid, 0).unwrap();
        let mid_end_dt = DateTime::from_timestamp(mid + 60, 0).unwrap();
        assert_eq!(
            ds.get_events(&conn, "b", Some(mid_dt), Some(mid_end_dt), None)
                .unwrap()
                .len(),
            0
        );

        // 1. insert_events with a much longer duration (5000s) overlapping mid.
        ds.insert_events(&conn, "b", vec![ev(mid - 4000, 5000, "long-insert")])
            .unwrap();
        let found = ds
            .get_events(&conn, "b", Some(mid_dt), Some(mid_end_dt), None)
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].data["label"], "long-insert");

        // 2. heartbeat extending the latest event's duration beyond 5000s.
        let mut last_hb = HashMap::new();
        let hb_start = base + span + 100;
        ds.heartbeat(&conn, "b", ev(hb_start, 10, "hb"), 10_000.0, &mut last_hb)
            .unwrap();
        ds.heartbeat(
            &conn,
            "b",
            ev(hb_start + 8000, 10, "hb"),
            10_000.0,
            &mut last_hb,
        )
        .unwrap();
        // A later event puts the window mid-history, so the read takes the
        // bounded plan and a stale 5000 s bound would miss the 8010 s heartbeat.
        ds.insert_events(&conn, "b", vec![ev(hb_start + 100 * 86_400, 10, "far")])
            .unwrap();
        let bucket = ds.get_bucket("b").unwrap();
        assert_eq!(
            ds.plan_interval_query(
                &conn,
                &bucket,
                (hb_start + 7500) * 1_000_000_000,
                (hb_start + 7600) * 1_000_000_000,
                None,
            ),
            IntervalQueryPlan::BoundedStarttime {
                lower_start_ns: (hb_start + 7500 - 8010) * 1_000_000_000
            }
        );
        let found_hb = ds
            .get_events(
                &conn,
                "b",
                Some(DateTime::from_timestamp(hb_start + 7500, 0).unwrap()),
                Some(DateTime::from_timestamp(hb_start + 7600, 0).unwrap()),
                None,
            )
            .unwrap();
        assert_eq!(found_hb.len(), 1);
        assert_eq!(found_hb[0].data["label"], "hb");

        // 3. Direct raw SQL insert bypassing DatastoreInstance, even followed by a
        // normal DatastoreInstance write: total_changes mismatch still invalidates.
        let raw_start = (mid - 50_000) * 1_000_000_000;
        let raw_end = (mid + 50) * 1_000_000_000;
        conn.execute(
            "INSERT INTO events(bucketrow, starttime, endtime, data) VALUES (1, ?1, ?2, '{\"label\":\"raw\"}')",
            params![raw_start, raw_end],
        )
        .unwrap();
        ds.insert_events(&conn, "b", vec![ev(base + span + 20_000, 5, "after-raw")])
            .unwrap();
        let found_after_raw = ds
            .get_events(&conn, "b", Some(mid_dt), Some(mid_end_dt), None)
            .unwrap();
        assert_eq!(found_after_raw.len(), 2);
        assert!(found_after_raw.iter().any(|e| e.data["label"] == "raw"));
    }

    /// A `FileReader` that cached a short `max_duration` must invalidate its
    /// cache via `PRAGMA data_version` when the writer commits a longer event.
    #[test]
    fn file_reader_invalidates_duration_bound_after_writer_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("reader_dur.sqlite")
            .to_str()
            .unwrap()
            .to_string();
        let writer = Datastore::new(path.clone(), false);
        writer.create_bucket(&make_bucket("b")).unwrap();

        let base = 1_700_000_000i64;
        let span = 100 * 86_400i64;
        writer
            .insert_events("b", &[ev(base, 10, "a"), ev(base + span, 10, "z")])
            .unwrap();
        writer.force_commit().unwrap();

        let reader = Datastore::open_reader(path).unwrap();
        let mid = base + span / 2;
        let mid_dt = DateTime::from_timestamp(mid, 0).unwrap();
        let mid_end_dt = DateTime::from_timestamp(mid + 60, 0).unwrap();

        // Populate reader's duration cache (max_duration = 10s).
        assert_eq!(
            reader
                .get_events("b", Some(mid_dt), Some(mid_end_dt), None)
                .unwrap()
                .len(),
            0
        );

        // Writer inserts a 20,000s event that starts well before `mid - 10s`
        // and overlaps `mid`, then commits.
        writer
            .insert_events("b", &[ev(mid - 15_000, 20_000, "writer-long")])
            .unwrap();
        writer.force_commit().unwrap();

        let found = reader
            .get_events("b", Some(mid_dt), Some(mid_end_dt), None)
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].data["label"], "writer-long");
        assert_eq!(
            reader
                .get_event_count("b", Some(mid_dt), Some(mid_end_dt))
                .unwrap(),
            1
        );

        reader.close();
        writer.close();
    }

    /// Extreme pre-epoch to far-future events whose `endtime - starttime`
    /// overflows signed 64-bit nanoseconds must fall back cleanly to unbounded
    /// queries instead of panicking or dropping rows.
    #[test]
    fn duration_overflow_falls_back_to_unbounded_without_missing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        // Bounds are only used inside a transaction, as in the worker.
        conn.execute_batch("BEGIN").unwrap();
        ds.create_bucket(&conn, make_bucket("b")).unwrap();

        // Insert directly so endtime - starttime overflows i64 (SQLite promotes to REAL).
        let very_early = i64::MIN / 2 - 1_000_000_000;
        let very_late = i64::MAX / 2 + 1_000_000_000;
        conn.execute(
            "INSERT INTO events(bucketrow, starttime, endtime, data) VALUES (1, ?1, ?2, '{\"label\":\"huge\"}')",
            params![very_early, very_late],
        )
        .unwrap();
        let mut ds = DatastoreInstance::new(&conn, false).unwrap();

        let mid = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mid_end = DateTime::from_timestamp(1_700_000_060, 0).unwrap();
        let events = ds
            .get_events(&conn, "b", Some(mid), Some(mid_end), None)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data["label"], "huge");
        assert_eq!(
            ds.get_event_count(&conn, "b", Some(mid), Some(mid_end))
                .unwrap(),
            1
        );
    }

    fn ev0(start_s: i64, dur_s: i64) -> Event {
        ev(start_s, dur_s, "")
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn range(&mut self, lo: i64, hi: i64) -> i64 {
            lo + (self.next() % ((hi - lo) as u64 + 1)) as i64
        }
    }

    fn reference_ids(conn: &Connection, bid: i64, s: i64, e: i64, limit: i64) -> Vec<i64> {
        let mut stmt = conn
            .prepare(
                "SELECT id FROM events NOT INDEXED
                 WHERE bucketrow = ?1 AND endtime >= ?2 AND starttime <= ?3
                 ORDER BY starttime DESC, endtime ASC, id ASC LIMIT ?4",
            )
            .unwrap();
        stmt.query_map([bid, s, e, limit], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn check(ds: &mut DatastoreInstance, conn: &Connection, rng: &mut Rng, t0: i64, t1: i64) {
        let bid = ds.get_bucket("b").unwrap().bid.unwrap();
        for _ in 0..6 {
            let a = rng.range(t0 - 86_400, t1 + 86_400);
            let w = match rng.next() % 4 {
                0 => rng.range(0, 3600),
                1 => rng.range(0, 86_400),
                2 => rng.range(0, 30 * 86_400),
                _ => rng.range(0, t1 - t0),
            };
            let limit = match rng.next() % 3 {
                0 => None,
                1 => Some(rng.range(0, 5) as u64),
                _ => Some(100),
            };
            let s = DateTime::from_timestamp(a, 0).unwrap();
            let e = DateTime::from_timestamp(a + w, 0).unwrap();
            let s_ns = a * 1_000_000_000;
            let e_ns = (a + w) * 1_000_000_000;
            let exp = reference_ids(conn, bid, s_ns, e_ns, limit.map_or(-1, |l| l as i64));
            let got: Vec<i64> = ds
                .get_events_unclipped(conn, "b", Some(s), Some(e), limit)
                .unwrap()
                .iter()
                .map(|e| e.id.unwrap())
                .collect();
            assert_eq!(got, exp, "ids differ for [{a}, {}] limit {limit:?}", a + w);
            let count = ds.get_event_count(conn, "b", Some(s), Some(e)).unwrap();
            let exp_all = reference_ids(conn, bid, s_ns, e_ns, -1);
            assert_eq!(
                count as usize,
                exp_all.len(),
                "count differs for [{a}, {}]",
                a + w
            );
        }
    }

    /// Random writes through the datastore, raw SQL on the same connection and
    /// a second connection, each followed by random reads compared row-for-row
    /// with an unindexed reference query.
    #[test]
    fn randomized_writes_and_reads_match_unindexed_reference() {
        for seed in 1..=12u64 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.db");
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            let mut ds = DatastoreInstance::new(&conn, true).unwrap();
            ds.create_bucket(&conn, make_bucket("b")).unwrap();
            let conn2 = Connection::open(&path).unwrap();
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
            let t0 = 1_600_000_000i64;
            let t1 = t0 + 400 * 86_400;

            let mut batch = Vec::new();
            for _ in 0..300 {
                batch.push(ev0(rng.range(t0, t1), rng.range(1, 120)));
            }
            ds.insert_events(&conn, "b", batch).unwrap();
            let mut hb = HashMap::new();

            for step in 0..150 {
                let bid = ds.get_bucket("b").unwrap().bid.unwrap();
                match rng.next() % 8 {
                    0 => {
                        let d = if rng.next().is_multiple_of(4) {
                            rng.range(86_400, 200 * 86_400)
                        } else {
                            rng.range(-60, 600)
                        };
                        ds.insert_events(&conn, "b", vec![ev0(rng.range(t0, t1), d)])
                            .unwrap();
                    }
                    1 => {
                        // Heartbeats extending the newest event.
                        let start = t1 + step * 10;
                        ds.heartbeat(&conn, "b", ev0(start, 0), 1e9, &mut hb)
                            .unwrap();
                        ds.heartbeat(
                            &conn,
                            "b",
                            ev0(start + rng.range(0, 90 * 86_400), 0),
                            1e9,
                            &mut hb,
                        )
                        .unwrap();
                    }
                    2 => {
                        let id: Option<i64> = conn
                            .query_row(
                                "SELECT id FROM events WHERE bucketrow = ?1 ORDER BY (endtime - starttime) DESC LIMIT 1",
                                [bid],
                                |r| r.get(0),
                            )
                            .ok();
                        if let Some(id) = id {
                            ds.delete_events_by_id(&conn, "b", vec![id]).unwrap();
                            hb.clear();
                        }
                    }
                    3 => {
                        // Raw SQL on the same connection stretches one event.
                        conn.execute(
                            "UPDATE events SET endtime = endtime + ?2 WHERE id = (SELECT id FROM events WHERE bucketrow = ?1 ORDER BY random() LIMIT 1)",
                            [bid, rng.range(1, 100 * 86_400) * 1_000_000_000],
                        )
                        .unwrap();
                    }
                    4 => {
                        // Another connection commits a long event.
                        let s = rng.range(t0, t1) * 1_000_000_000;
                        let d = rng.range(1, 150 * 86_400) * 1_000_000_000;
                        conn2
                            .execute(
                                "INSERT INTO events(bucketrow, starttime, endtime, data) VALUES (?1, ?2, ?3, '{}')",
                                [bid, s, s + d],
                            )
                            .unwrap();
                    }
                    5 if rng.next().is_multiple_of(6) => {
                        ds.delete_bucket(&conn, "b").unwrap();
                        ds.create_bucket(&conn, make_bucket("b")).unwrap();
                        hb.clear();
                        let mut batch = Vec::new();
                        for _ in 0..100 {
                            batch.push(ev0(rng.range(t0, t1), rng.range(1, 120)));
                        }
                        ds.insert_events(&conn, "b", batch).unwrap();
                    }
                    _ => {}
                }
                conn.execute_batch("BEGIN").unwrap();
                check(&mut ds, &conn, &mut rng, t0, t1);
                conn.execute_batch("COMMIT").unwrap();
            }
        }
    }

    /// Watchers write between reads, which must not restart the count of
    /// medium-range reads that leads to computing a bound.
    #[test]
    fn heartbeat_between_medium_range_reads_keeps_the_hit_count() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        ds.create_bucket(&conn, make_bucket("b")).unwrap();
        let t0 = 1_600_000_000i64;
        let events = (0..200).map(|i| ev0(t0 + i * 86_400, 60)).collect();
        let inserted = ds.insert_events(&conn, "b", events).unwrap();
        let last_id = inserted.last().unwrap().id.unwrap();

        let ns = |day: i64| (t0 + day * 86_400) * 1_000_000_000;
        let read = |ds: &DatastoreInstance| {
            let bucket = ds.get_bucket("b").unwrap();
            conn.execute_batch("BEGIN").unwrap();
            let plan = ds.plan_interval_query(&conn, &bucket, ns(189), ns(190), None);
            conn.execute_batch("COMMIT").unwrap();
            matches!(plan, IntervalQueryPlan::BoundedStarttime { .. })
        };
        assert!(
            !read(&ds),
            "one medium-range read must not scan for a bound"
        );
        ds.replace_last_event(&conn, "b", last_id, &ev0(t0 + 199 * 86_400, 65))
            .unwrap();
        assert!(read(&ds), "the write reset the hit count");
    }

    /// A delete that rolls back restores the longest event; a bound computed
    /// inside that transaction must not survive the rollback.
    #[test]
    fn rolled_back_delete_does_not_leave_a_too_small_bound() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ds = DatastoreInstance::new(&conn, true).unwrap();
        ds.create_bucket(&conn, make_bucket("b")).unwrap();
        let t0 = 1_600_000_000i64;
        let mut events: Vec<Event> = (0..200).map(|i| ev0(t0 + i * 86_400, 60)).collect();
        events.push(ev0(t0 + 50 * 86_400, 100 * 86_400)); // the long one
        let inserted = ds.insert_events(&conn, "b", events).unwrap();
        let long_id = inserted.last().unwrap().id.unwrap();

        let s = Some(DateTime::from_timestamp(t0 + 120 * 86_400 + 7200, 0).unwrap());
        let e = Some(DateTime::from_timestamp(t0 + 120 * 86_400 + 10_800, 0).unwrap());
        conn.execute_batch("BEGIN").unwrap();
        assert_eq!(ds.get_events(&conn, "b", s, e, None).unwrap().len(), 1);
        conn.execute_batch("COMMIT").unwrap();

        conn.execute_batch("BEGIN").unwrap();
        ds.delete_events_by_id(&conn, "b", vec![long_id]).unwrap();
        // Any other write in the batch (here a setting) invalidates the cache,
        // so the next read computes a bound without the deleted long event.
        ds.insert_key_value(&conn, "x", "y").unwrap();
        assert_eq!(ds.get_events(&conn, "b", s, e, None).unwrap().len(), 0);
        conn.execute_batch("ROLLBACK").unwrap();

        conn.execute_batch("BEGIN").unwrap();
        let found = ds.get_events(&conn, "b", s, e, None).unwrap();
        conn.execute_batch("COMMIT").unwrap();
        assert_eq!(found.len(), 1, "long event restored by rollback was hidden");
    }
}
