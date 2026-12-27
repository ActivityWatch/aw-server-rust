//! Retry state survives ambiguous transport failures and process restarts.
use std::cell::Cell;
use std::collections::HashMap;

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};
use aw_sync::{sync_datastores, AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

const SOURCE: &str = "checkpoint";
const DEST: &str = "checkpoint-synced-from-peer";

#[derive(Debug)]
struct FaultDestination {
    store: Datastore,
    // Commit at most this many rows, then lose the response. Zero also tests
    // failure after an earlier heartbeat has already committed the first row.
    fail_insert: Cell<Option<usize>>,
    // Let this many inserts through before `fail_insert` applies.
    inserts_before_failure: Cell<usize>,
    fail_clear: Cell<bool>,
    fail_save: Cell<bool>,
    event_write_calls: Cell<usize>,
    state_write_calls: Cell<usize>,
    inexact_point_bound: Cell<bool>,
}

impl FaultDestination {
    fn new(store: Datastore) -> Self {
        Self {
            store,
            fail_insert: Cell::new(None),
            inserts_before_failure: Cell::new(0),
            fail_clear: Cell::new(false),
            fail_save: Cell::new(false),
            event_write_calls: Cell::new(0),
            state_write_calls: Cell::new(0),
            inexact_point_bound: Cell::new(false),
        }
    }
}

impl AccessMethod for FaultDestination {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AccessMethod::get_buckets(&self.store)
    }
    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        self.store.get_bucket(bucket_id)
    }
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        AccessMethod::create_bucket(&self.store, bucket)
    }
    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        let mut rows = AccessMethod::get_events(&self.store, bucket_id, start, end, limit)?;
        if self.inexact_point_bound.get() {
            // Python/Peewee compares an SQL floating-point event end with the
            // start bound. A zero-duration row exactly on it can round below it.
            rows.retain(|row| !(Some(row.timestamp) == start && row.duration.is_zero()));
        }
        Ok(rows)
    }
    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        AccessMethod::get_event(&self.store, bucket_id, event_id)
    }
    fn get_sync_state(&self, key: &str) -> Result<Value, String> {
        AccessMethod::get_sync_state(&self.store, key)
    }
    fn set_sync_state(&self, key: &str, value: &Value) -> Result<(), String> {
        self.state_write_calls.set(self.state_write_calls.get() + 1);
        if value.is_null() && self.fail_clear.replace(false) {
            return Err("injected checkpoint clear failure".into());
        }
        if !value.is_null() && self.fail_save.replace(false) {
            return Err("injected checkpoint save failure".into());
        }
        AccessMethod::set_sync_state(&self.store, key, value)
    }
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        self.event_write_calls.set(self.event_write_calls.get() + 1);
        let before = self.inserts_before_failure.get();
        if before > 0 {
            self.inserts_before_failure.set(before - 1);
        } else if let Some(count) = self.fail_insert.take() {
            let committed: Vec<_> = events.into_iter().take(count).collect();
            if !committed.is_empty() {
                AccessMethod::insert_events(&self.store, bucket_id, committed)?;
            }
            return Err("injected insert response failure".into());
        }
        AccessMethod::insert_events(&self.store, bucket_id, events)
    }
    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.store, bucket_id)
    }
    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        self.event_write_calls.set(self.event_write_calls.get() + 1);
        AccessMethod::heartbeat(&self.store, bucket_id, event, duration)
    }
    fn delete_events_by_id(&self, bucket_id: &str, ids: Vec<i64>) -> Result<(), String> {
        self.event_write_calls.set(self.event_write_calls.get() + 1);
        AccessMethod::delete_events_by_id(&self.store, bucket_id, ids)
    }
}

/// First-import recovery must not load the complete history to recognize a
/// page already committed before its response was lost.
#[derive(Debug)]
struct BoundedSource {
    store: Datastore,
    recovering: Cell<bool>,
    largest_recovery_read: Cell<usize>,
}

impl AccessMethod for BoundedSource {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AccessMethod::get_buckets(&self.store)
    }
    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        self.store.get_bucket(bucket_id)
    }
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        AccessMethod::create_bucket(&self.store, bucket)
    }
    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        AccessMethod::get_events(&self.store, bucket_id, start, end, limit)
    }
    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        AccessMethod::get_event(&self.store, bucket_id, event_id)
    }
    fn get_events_unclipped(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        if self.recovering.get() && (start.is_none() || end.is_none()) {
            return Err("recovery attempted an unbounded history read".into());
        }
        let rows = AccessMethod::get_events_unclipped(&self.store, bucket_id, start, end, limit)?;
        if self.recovering.get() {
            self.largest_recovery_read
                .set(self.largest_recovery_read.get().max(rows.len()));
            if rows.len() > 5_000 {
                return Err(format!("recovery read {} distinct-start rows", rows.len()));
            }
        }
        Ok(rows)
    }
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        AccessMethod::insert_events(&self.store, bucket_id, events)
    }
    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.store, bucket_id)
    }
    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        AccessMethod::heartbeat(&self.store, bucket_id, event, duration)
    }
    fn delete_events_by_id(&self, bucket_id: &str, ids: Vec<i64>) -> Result<(), String> {
        AccessMethod::delete_events_by_id(&self.store, bucket_id, ids)
    }
}

fn source() -> Datastore {
    let source = Datastore::new_in_memory(false);
    let bucket = serde_json::from_value(json!({
        "id": SOURCE, "type": "test", "hostname": "peer", "client": "test"
    }))
    .unwrap();
    AccessMethod::create_bucket(&source, &bucket).unwrap();
    source
}

fn timestamp() -> DateTime<Utc> {
    "2026-11-29T14:20:05.102Z".parse().unwrap()
}

fn event(timestamp: DateTime<Utc>, duration: Duration, value: &str) -> Event {
    Event::new(
        timestamp,
        duration,
        json!({"value": value}).as_object().unwrap().clone(),
    )
}

fn write(source: &Datastore, events: Vec<Event>) {
    AccessMethod::insert_events(source, SOURCE, events).unwrap();
}

fn sync(source: &dyn AccessMethod, dest: &dyn AccessMethod, spec: &SyncSpec) -> Result<(), String> {
    sync_datastores(source, dest, false, None, spec).map(|_| ())
}

fn rows(dest: &FaultDestination) -> Vec<Event> {
    dest.get_events(DEST, None, None, None).unwrap()
}

fn assert_multiset(actual: &[Event], expected: &[Event]) {
    assert_eq!(actual.len(), expected.len());
    let mut remaining = actual.to_vec();
    for event in expected {
        let index = remaining
            .iter()
            .position(|row| row == event)
            .unwrap_or_else(|| panic!("missing {event:?}; remaining: {remaining:?}"));
        remaining.swap_remove(index);
    }
}

fn assert_same_rows_and_ids(actual: &[Event], expected: &[Event]) {
    assert_multiset(actual, expected);
    let mut actual = actual.to_vec();
    let mut expected = expected.to_vec();
    actual.sort_by_key(|row| row.id);
    expected.sort_by_key(|row| row.id);
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn partial_first_import_retry_preserves_each_same_millisecond_cut() {
    let source = source();
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    let original = event(
        timestamp() + Duration::microseconds(100),
        Duration::seconds(10),
        "same",
    );
    write(&source, vec![original.clone(), original.clone()]);
    let cut = timestamp() + Duration::microseconds(700);
    let spec = SyncSpec {
        start: Some(cut),
        ..SyncSpec::default()
    };
    // The single-page heartbeat commits occurrence one. The following insert
    // fails before occurrence two is written, leaving a genuinely partial cohort.
    dest.fail_insert.set(Some(0));
    let error = sync(&source, &dest, &spec).unwrap_err();
    assert!(
        error.contains("injected insert response failure"),
        "{error}"
    );
    assert_eq!(rows(&dest).len(), 1);
    assert_eq!(rows(&dest)[0].timestamp, cut);
    sync(&source, &dest, &spec).unwrap();
    let expected = event(cut, original.duration - (cut - original.timestamp), "same");
    assert_multiset(&rows(&dest), &[expected.clone(), expected]);
}

#[test]
fn first_import_retry_after_committed_page_response_failure_stays_bounded() {
    let store = source();
    let expected: Vec<_> = (0..10_002)
        .map(|i| {
            event(
                timestamp() + Duration::seconds(i),
                Duration::zero(),
                &i.to_string(),
            )
        })
        .collect();
    write(&store, expected.clone());
    let source = BoundedSource {
        store,
        recovering: Cell::new(false),
        largest_recovery_read: Cell::new(0),
    };
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    dest.fail_insert.set(Some(usize::MAX));
    dest.inserts_before_failure.set(1);
    let error = sync(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(
        error.contains("injected insert response failure"),
        "{error}"
    );
    // Pages are written oldest first, and the oldest one has the remainder.
    assert_eq!(
        rows(&dest).len(),
        4 + 4_999,
        "fault must follow the first full page"
    );
    source.recovering.set(true);
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    assert_multiset(&rows(&dest), &expected);
    assert!(source.largest_recovery_read.get() > 0);
    assert!(source.largest_recovery_read.get() <= 5_000);
}

#[test]
fn checkpoint_clear_failure_replays_updates_without_changing_ids() {
    let source = source();
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    write(
        &source,
        vec![event(timestamp(), Duration::seconds(10), "growing")],
    );
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    let first_id = rows(&dest)[0].id;
    let mut growing = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(20);
    let arrival = event(timestamp() + Duration::days(8), Duration::zero(), "arrival");
    write(&source, vec![growing.clone(), arrival.clone()]);
    dest.fail_clear.set(true);
    let error = sync(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(
        error.contains("injected checkpoint clear failure"),
        "{error}"
    );
    let committed = rows(&dest);
    assert_multiset(&committed, &[growing.clone(), arrival]);
    assert_eq!(
        committed.iter().find(|row| row == &&growing).unwrap().id,
        first_id
    );
    for _ in 0..3 {
        sync(&source, &dest, &SyncSpec::default()).unwrap();
        assert_same_rows_and_ids(&rows(&dest), &committed);
    }
}

#[test]
fn a_pass_with_nothing_to_do_does_not_write_to_the_destination() {
    // The destination can be a file in a shared folder, transferred again after every change.
    let source = source();
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    let first = event(timestamp(), Duration::seconds(10), "first");
    let last = event(
        timestamp() + Duration::seconds(20),
        Duration::seconds(5),
        "last",
    );
    write(&source, vec![first, last]);
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    assert_eq!(dest.state_write_calls.get(), 2, "one save and one clear");
    let writes = dest.event_write_calls.get();
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    assert_eq!(dest.event_write_calls.get(), writes);
    assert_eq!(dest.state_write_calls.get(), 2);
}

#[test]
fn checkpoint_save_failure_precedes_all_event_writes() {
    let source = source();
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    write(
        &source,
        vec![event(timestamp(), Duration::seconds(10), "first")],
    );
    dest.fail_save.set(true);
    let error = sync(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(
        error.contains("injected checkpoint save failure"),
        "{error}"
    );
    assert_eq!(dest.event_write_calls.get(), 0);
    assert!(rows(&dest).is_empty());
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    assert_eq!(rows(&dest).len(), 1);
}

#[test]
fn checkpoint_survives_destination_close_and_reopen_after_committed_write() {
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory
        .path()
        .join("destination.db")
        .to_str()
        .unwrap()
        .to_owned();
    let source = source();
    let dest = FaultDestination::new(Datastore::new(db_path.clone(), false));
    write(
        &source,
        vec![event(timestamp(), Duration::seconds(10), "growing")],
    );
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    let first_id = rows(&dest)[0].id;
    let mut growing = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(20);
    let arrival = event(timestamp() + Duration::days(8), Duration::zero(), "arrival");
    write(&source, vec![growing.clone(), arrival.clone()]);
    // The arrival durably advances the implicit cursor by eight days before
    // the transport reports failure. The old tail has not been replaced yet.
    dest.fail_insert.set(Some(usize::MAX));
    let error = sync(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(
        error.contains("injected insert response failure"),
        "{error}"
    );
    assert_eq!(rows(&dest).len(), 2);
    assert!(rows(&dest)
        .iter()
        .any(|row| row.duration == Duration::seconds(10)));
    dest.store.close();
    drop(dest);

    let reopened = FaultDestination::new(Datastore::new(db_path, false));
    let states = reopened
        .store
        .get_key_values("settings.aw-sync.resume.%")
        .unwrap();
    assert!(states
        .values()
        .any(|state| !serde_json::from_str::<Value>(state).unwrap().is_null()));
    sync(&source, &reopened, &SyncSpec::default()).unwrap();
    let actual = rows(&reopened);
    assert_multiset(&actual, &[growing.clone(), arrival]);
    assert_eq!(
        actual.iter().find(|row| row == &&growing).unwrap().id,
        first_id
    );
    sync(&source, &reopened, &SyncSpec::default()).unwrap();
    assert_same_rows_and_ids(&rows(&reopened), &actual);
    reopened.store.close();
}

#[test]
fn retry_counts_identical_occurrences_after_only_part_of_a_batch_commits() {
    let source = source();
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    let occurrence = event(timestamp(), Duration::zero(), "same");
    write(&source, vec![occurrence.clone(); 5_001]);
    dest.fail_insert.set(Some(2));
    let error = sync(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(
        error.contains("injected insert response failure"),
        "{error}"
    );
    let committed = rows(&dest);
    assert_eq!(committed.len(), 2);
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    let actual = rows(&dest);
    assert_multiset(&actual, &vec![occurrence; 5_001]);
    for previous in committed {
        assert!(actual
            .iter()
            .any(|row| row.id == previous.id && row == &previous));
    }
}

#[test]
fn retry_includes_point_on_an_inexact_http_query_lower_bound() {
    let source = source();
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    write(
        &source,
        vec![event(timestamp(), Duration::seconds(10), "growing")],
    );
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    let mut growing = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(20);
    let arrival = event(timestamp() + Duration::days(8), Duration::zero(), "arrival");
    write(&source, vec![growing.clone(), arrival.clone()]);
    dest.fail_insert.set(Some(usize::MAX));
    assert!(sync(&source, &dest, &SyncSpec::default()).is_err());
    dest.inexact_point_bound.set(true);
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    assert_multiset(&rows(&dest), &[growing, arrival]);
}

#[test]
fn recreated_destination_does_not_reuse_an_old_pending_resume_cursor() {
    let source = source();
    let dest = FaultDestination::new(Datastore::new_in_memory(false));
    let historical = vec![
        event(timestamp(), Duration::seconds(10), "oldest"),
        event(
            timestamp() + Duration::days(1),
            Duration::seconds(10),
            "later",
        ),
    ];
    write(&source, historical.clone());
    sync(&source, &dest, &SyncSpec::default()).unwrap();
    assert_multiset(&rows(&dest), &historical);
    let source_created = source.get_bucket(SOURCE).unwrap().created;
    assert_eq!(dest.get_bucket(DEST).unwrap().created, source_created);

    let arrival = event(timestamp() + Duration::days(8), Duration::zero(), "arrival");
    write(&source, vec![arrival.clone()]);
    dest.fail_insert.set(Some(0));
    let error = sync(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(
        error.contains("injected insert response failure"),
        "{error}"
    );
    dest.store.delete_bucket(DEST).unwrap();
    dest.store.force_commit().unwrap();
    assert!(dest.get_bucket(DEST).is_err());

    sync(&source, &dest, &SyncSpec::default()).unwrap();
    let mut expected = historical;
    expected.push(arrival);
    assert_multiset(&rows(&dest), &expected);
    assert_eq!(
        dest.get_bucket(DEST).unwrap().created,
        source_created,
        "creation metadata must remain the source creation time, not an instance token"
    );
}
