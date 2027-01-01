//! Python aw-server transport regressions (ActivityWatch/aw-server-rust#935).
//!
//! aw-core's Bucket.get floors start bounds and ceils end bounds to milliseconds;
//! PeeweeStorage then clips events to those bounds. Event input timestamps are
//! floored to milliseconds, while durations retain microsecond precision. A
//! bounded read can return 190.200 seconds for a row clipped by a 190.199255-second
//! cursor even though an unbounded read preserves the original duration.
use std::cell::Cell;
use std::collections::HashMap;

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};
use aw_sync::{sync_datastores, AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

#[derive(Debug)]
struct PythonDestination(Datastore, Cell<Option<usize>>);

fn floor_ms(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(timestamp.timestamp_millis()).unwrap()
}

fn input_event(mut event: Event) -> Event {
    event.timestamp = floor_ms(event.timestamp);
    // Python datetime.timedelta stores whole microseconds (nearest, ties-even).
    let nanos = event.duration.num_nanoseconds().unwrap();
    let micros = nanos.div_euclid(1_000);
    let remainder = nanos.rem_euclid(1_000);
    let round_up = remainder > 500 || (remainder == 500 && micros % 2 != 0);
    event.duration = Duration::microseconds(micros + i64::from(round_up));
    event
}

impl AccessMethod for PythonDestination {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AccessMethod::get_buckets(&self.0)
    }

    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        self.0.get_bucket(bucket_id)
    }

    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        AccessMethod::create_bucket(&self.0, bucket)
    }

    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        if let Some(remaining) = self.1.get() {
            if remaining == 0 {
                return Err(
                    "Python source query budget exhausted (paging made no progress)".into(),
                );
            }
            if remaining != usize::MAX {
                self.1.set(Some(remaining - 1));
            }
        }
        let start = start.map(floor_ms);
        let end = end.map(|end| {
            let floor = floor_ms(end);
            if floor == end {
                end
            } else {
                floor + Duration::milliseconds(1)
            }
        });
        AccessMethod::get_events(&self.0, bucket_id, start, end, limit)
    }

    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        AccessMethod::get_event(&self.0, bucket_id, event_id)
    }

    fn get_sync_state(&self, key: &str) -> Result<serde_json::Value, String> {
        AccessMethod::get_sync_state(&self.0, key)
    }
    fn set_sync_state(&self, key: &str, value: &serde_json::Value) -> Result<(), String> {
        AccessMethod::set_sync_state(&self.0, key, value)
    }

    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        if events.iter().any(|event| event.id.is_some()) && self.1.get() == Some(usize::MAX) {
            self.1.set(None);
            return Err("injected tail write failure".into());
        }
        AccessMethod::insert_events(
            &self.0,
            bucket_id,
            events.into_iter().map(input_event).collect(),
        )
    }

    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.0, bucket_id)
    }

    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        AccessMethod::heartbeat(&self.0, bucket_id, input_event(event), duration)
    }

    fn delete_events_by_id(&self, bucket_id: &str, ids: Vec<i64>) -> Result<(), String> {
        AccessMethod::delete_events_by_id(&self.0, bucket_id, ids)
    }
}

const SOURCE: &str = "window-peer";
const DEST: &str = "window-peer-synced-from-peer";

fn setup() -> (Datastore, PythonDestination, DateTime<Utc>) {
    let source = Datastore::new_in_memory(false);
    let dest = PythonDestination(Datastore::new_in_memory(false), Cell::new(None));
    let bucket: Bucket = serde_json::from_value(json!({
        "id": SOURCE, "type": "currentwindow", "hostname": "peer", "client": "test"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    source.force_commit().unwrap();
    let timestamp = "2026-11-29T14:20:05.102Z".parse().unwrap();
    (source, dest, timestamp)
}

fn event(timestamp: DateTime<Utc>, duration: Duration, title: &str) -> Event {
    Event::new(
        timestamp,
        duration,
        json!({"app": "test", "title": title})
            .as_object()
            .unwrap()
            .clone(),
    )
}

fn write(source: &Datastore, events: &[Event]) {
    source.insert_events(SOURCE, events).unwrap();
    source.force_commit().unwrap();
}

fn pull(source: &Datastore, dest: &PythonDestination) {
    sync_datastores(source, dest, false, None, &SyncSpec::default()).unwrap();
}

fn rows(dest: &PythonDestination) -> Vec<Event> {
    dest.get_events(DEST, None, None, None).unwrap()
}

fn assert_rows(dest: &PythonDestination, expected: &[Event]) {
    let mut actual = rows(dest);
    assert_eq!(actual.len(), expected.len(), "destination rows: {actual:?}");
    for event in expected {
        let position = actual
            .iter()
            .position(|actual| actual == event)
            .unwrap_or_else(|| panic!("missing {event:?}; remaining rows: {actual:?}"));
        actual.remove(position);
    }
}

#[test]
fn adapter_rounds_query_bounds_without_rounding_stored_durations() {
    let (source, dest, timestamp) = setup();
    let short = Duration::microseconds(190_199_255);
    write(&source, &[event(timestamp, short, "short")]);
    pull(&source, &dest);
    assert_eq!(rows(&dest)[0].duration, short);
    dest.insert_events(DEST, vec![event(timestamp, Duration::seconds(500), "long")])
        .unwrap();
    let bounded = dest
        .get_events(DEST, None, Some(timestamp + short), None)
        .unwrap();
    let long = bounded
        .iter()
        .find(|row| row.data["title"] == "long")
        .unwrap();
    assert_eq!(long.duration, Duration::milliseconds(190_200));
}

#[test]
fn repeated_python_pulls_preserve_growing_same_start_multiplicity() {
    let (source, dest, timestamp) = setup();
    let short = Duration::microseconds(190_199_255);
    write(&source, &[event(timestamp, short, "afk")]);
    pull(&source, &dest);
    let mut growing = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(500);
    write(&source, &[growing.clone(), event(timestamp, short, "afk")]);

    for duration in [500, 500, 700, 700, 900] {
        growing.duration = Duration::seconds(duration);
        write(&source, &[growing.clone()]);
        pull(&source, &dest);
        assert_eq!(
            rows(&dest).len(),
            2,
            "pull at duration {duration}: {:?}",
            rows(&dest)
        );
    }
    assert_rows(&dest, &[event(timestamp, short, "afk"), growing]);
}

#[test]
fn python_pull_preserves_distinct_payload_timestamp_ties() {
    let (source, dest, timestamp) = setup();
    let duration = Duration::microseconds(190_199_255);
    let expected = [
        event(timestamp, duration, "alpha"),
        event(timestamp, duration, "beta"),
    ];
    write(&source, &expected);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &expected);
    }
}

#[test]
fn python_pull_applies_latest_title_edit_without_clipped_duplicate() {
    let (source, dest, timestamp) = setup();
    let duration = Duration::microseconds(190_199_255);
    write(&source, &[event(timestamp, duration, "old")]);
    pull(&source, &dest);
    let id = source.get_events(SOURCE, None, None, None).unwrap()[0]
        .id
        .unwrap();
    source.delete_events_by_id(SOURCE, vec![id]).unwrap();
    let edited = event(timestamp, duration, "new");
    write(&source, std::slice::from_ref(&edited));
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, std::slice::from_ref(&edited));
    }
}

#[test]
fn python_pull_does_not_truncate_edit_straddling_lookback() {
    let (source, dest, timestamp) = setup();
    let long = event(timestamp, Duration::days(2), "old");
    let latest = event(
        timestamp + Duration::days(8),
        Duration::microseconds(190_199_255),
        "latest",
    );
    write(&source, &[long.clone(), latest.clone()]);
    pull(&source, &dest);
    let original = source
        .get_events(SOURCE, None, None, None)
        .unwrap()
        .into_iter()
        .find(|row| row.timestamp == timestamp)
        .unwrap();
    source
        .delete_events_by_id(SOURCE, vec![original.id.unwrap()])
        .unwrap();
    let edited = event(timestamp, long.duration, "new");
    write(&source, std::slice::from_ref(&edited));
    pull(&source, &dest);
    assert_rows(&dest, &[edited, latest]);
}

#[test]
fn python_pull_preserves_submillisecond_and_identical_row_multiplicity() {
    let (source, dest, timestamp) = setup();
    let duration = Duration::microseconds(190_199_255);
    let expected = [
        event(timestamp, duration, "same"),
        event(timestamp, duration, "same"),
        event(timestamp, duration + Duration::microseconds(100), "same"),
    ];
    write(&source, &expected);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &expected);
    }
}

#[test]
fn python_pull_preserves_distinct_payloads_when_durations_grow_across_each_other() {
    let (source, dest, timestamp) = setup();
    write(
        &source,
        &[
            event(timestamp, Duration::seconds(10), "alpha"),
            event(timestamp, Duration::seconds(20), "beta"),
        ],
    );
    pull(&source, &dest);
    let mut growing = source.get_events(SOURCE, None, None, None).unwrap();
    for row in &mut growing {
        row.duration += Duration::seconds(10);
    }
    write(&source, &growing);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &growing);
    }
}

#[test]
fn python_pull_leaves_out_of_window_short_sibling_while_editing_straddler() {
    let (source, dest, timestamp) = setup();
    let short = event(timestamp, Duration::hours(1), "short");
    let long = event(timestamp, Duration::days(2), "old");
    let latest = event(
        timestamp + Duration::days(8),
        Duration::microseconds(190_199_255),
        "latest",
    );
    write(&source, &[short.clone(), long.clone(), latest.clone()]);
    pull(&source, &dest);
    let original = source
        .get_events(SOURCE, None, None, None)
        .unwrap()
        .into_iter()
        .find(|row| row.data["title"] == "old")
        .unwrap();
    source
        .delete_events_by_id(SOURCE, vec![original.id.unwrap()])
        .unwrap();
    let edited = event(timestamp, long.duration, "new");
    write(&source, std::slice::from_ref(&edited));
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &[short.clone(), edited.clone(), latest.clone()]);
    }
}

#[test]
fn python_duration_round_up_does_not_duplicate() {
    let (source, dest, timestamp) = setup();
    write(
        &source,
        &[event(
            timestamp,
            Duration::nanoseconds(190_199_255_600),
            "same",
        )],
    );
    pull(&source, &dest);
    assert_eq!(rows(&dest)[0].duration, Duration::microseconds(190_199_256));
    pull(&source, &dest);
    assert_eq!(rows(&dest).len(), 1, "{:?}", rows(&dest));
}

#[test]
fn python_pull_applies_latest_title_edit_while_duration_grows() {
    let (source, dest, timestamp) = setup();
    write(&source, &[event(timestamp, Duration::seconds(10), "old")]);
    pull(&source, &dest);
    let id = source.get_events(SOURCE, None, None, None).unwrap()[0]
        .id
        .unwrap();
    source.delete_events_by_id(SOURCE, vec![id]).unwrap();
    let edited = event(timestamp, Duration::seconds(20), "new");
    write(&source, std::slice::from_ref(&edited));
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, std::slice::from_ref(&edited));
    }
}

#[test]
fn python_pull_applies_simultaneous_title_and_duration_edits_to_timestamp_ties() {
    let (source, dest, timestamp) = setup();
    write(
        &source,
        &[
            event(timestamp, Duration::seconds(10), "old-alpha"),
            event(timestamp, Duration::seconds(20), "old-beta"),
        ],
    );
    pull(&source, &dest);
    let ids = source
        .get_events(SOURCE, None, None, None)
        .unwrap()
        .into_iter()
        .map(|row| row.id.unwrap())
        .collect();
    source.delete_events_by_id(SOURCE, ids).unwrap();
    let edited = [
        event(timestamp, Duration::seconds(15), "new-alpha"),
        event(timestamp, Duration::seconds(30), "new-beta"),
    ];
    write(&source, &edited);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &edited);
    }
}

#[test]
fn python_pull_keeps_genuine_point_at_old_cursor_while_tail_grows() {
    let (source, dest, timestamp) = setup();
    write(&source, &[event(timestamp, Duration::seconds(10), "same")]);
    pull(&source, &dest);
    let mut growing = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(20);
    let point = event(timestamp + Duration::seconds(10), Duration::zero(), "same");
    write(&source, &[growing.clone(), point.clone()]);
    for _ in 0..2 {
        pull(&source, &dest);
        assert_rows(&dest, &[growing.clone(), point.clone()]);
    }
}

#[test]
fn python_growing_old_short_sibling_reuses_id_when_it_enters_lookback() {
    let (source, dest, timestamp) = setup();
    let short = event(timestamp, Duration::hours(1), "alpha");
    let long = event(timestamp, Duration::days(2), "beta");
    let latest = event(
        timestamp + Duration::days(8),
        Duration::seconds(1),
        "latest",
    );
    write(&source, &[short, long.clone(), latest.clone()]);
    pull(&source, &dest);
    let original_dest_id = rows(&dest)
        .into_iter()
        .find(|row| row.data["title"] == "alpha")
        .unwrap()
        .id;
    let mut growing = source
        .get_events(SOURCE, None, None, None)
        .unwrap()
        .into_iter()
        .find(|row| row.data["title"] == "alpha")
        .unwrap();
    growing.duration = Duration::days(3);
    write(&source, std::slice::from_ref(&growing));
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &[growing.clone(), long.clone(), latest.clone()]);
        let updated_id = rows(&dest)
            .into_iter()
            .find(|row| row.data["title"] == "alpha")
            .unwrap()
            .id;
        assert_eq!(
            updated_id, original_dest_id,
            "update the original short row by ID"
        );
    }
}

#[test]
fn python_submillisecond_start_title_and_growth_edits_preserve_one_row() {
    let (source, dest, timestamp) = setup();
    let timestamp = timestamp + Duration::microseconds(345);
    write(&source, &[event(timestamp, Duration::seconds(10), "old")]);
    pull(&source, &dest);
    let original_dest_id = rows(&dest)[0].id;
    let mut edited = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    for (duration, title) in [(20, "new"), (30, "newer"), (30, "newer")] {
        edited.duration = Duration::seconds(duration);
        edited.data.insert("title".into(), json!(title));
        write(&source, std::slice::from_ref(&edited));
        pull(&source, &dest);
        assert_rows(&dest, &[input_event(edited.clone())]);
        assert_eq!(rows(&dest)[0].id, original_dest_id);
    }
}

#[test]
fn python_same_millisecond_distinct_starts_preserve_identical_row_multiplicity() {
    let (source, dest, timestamp) = setup();
    let expected = [
        event(
            timestamp + Duration::microseconds(345),
            Duration::seconds(10),
            "same",
        ),
        event(
            timestamp + Duration::microseconds(678),
            Duration::seconds(10),
            "same",
        ),
    ];
    write(&source, &expected);
    let rounded = expected.map(input_event);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &rounded);
    }
}

#[test]
fn python_same_millisecond_distinct_starts_preserve_both_payload_edits() {
    let (source, dest, timestamp) = setup();
    write(
        &source,
        &[
            event(
                timestamp + Duration::microseconds(345),
                Duration::seconds(10),
                "alpha",
            ),
            event(
                timestamp + Duration::microseconds(678),
                Duration::seconds(20),
                "beta",
            ),
        ],
    );
    pull(&source, &dest);
    let mut edited = source.get_events(SOURCE, None, None, None).unwrap();
    for row in &mut edited {
        row.duration += Duration::seconds(10);
        row.data.insert(
            "title".into(),
            json!(format!("{}-edited", row.data["title"].as_str().unwrap())),
        );
    }
    write(&source, &edited);
    let rounded: Vec<_> = edited.into_iter().map(input_event).collect();
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &rounded);
    }
}

// ActivityWatch/aw-server-rust#937: millisecond cohort matching for
// submillisecond starts, lookback straddling, native precision, partial imports,
// and interrupted fetches.

/// Expected rows as the Python destination stores them (start floored to ms).
fn rounded(events: &[Event]) -> Vec<Event> {
    events.iter().cloned().map(input_event).collect()
}

/// Order-independent multiset comparison for a destination without the adapter.
fn assert_multiset(mut actual: Vec<Event>, expected: &[Event]) {
    assert_eq!(actual.len(), expected.len(), "destination rows: {actual:?}");
    for event in expected {
        let position = actual
            .iter()
            .position(|row| row == event)
            .unwrap_or_else(|| panic!("missing {event:?}; remaining rows: {actual:?}"));
        actual.remove(position);
    }
}

fn sync_with(
    source: &dyn AccessMethod,
    dest: &dyn AccessMethod,
    spec: &SyncSpec,
) -> Result<(), String> {
    sync_datastores(source, dest, false, None, spec).map(|_| ())
}

/// Point events whose precise starts lie beyond the rounded resume cursor.
/// Re-pulls must match them to the destination rows already written, not
/// re-insert them as new rows.
#[test]
fn python_zero_duration_cohort_beyond_rounded_resume_is_not_duplicated() {
    let (source, dest, timestamp) = setup();
    let a = event(
        timestamp + Duration::microseconds(345),
        Duration::zero(),
        "a",
    );
    let b = event(
        timestamp + Duration::microseconds(678),
        Duration::zero(),
        "b",
    );
    write(&source, &[a.clone(), b.clone()]);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &rounded(&[a.clone(), b.clone()]));
    }
    let c = event(
        timestamp + Duration::microseconds(900),
        Duration::zero(),
        "c",
    );
    write(&source, std::slice::from_ref(&c));
    for _ in 0..2 {
        pull(&source, &dest);
        assert_rows(&dest, &rounded(&[a.clone(), b.clone(), c.clone()]));
    }
}

/// Resume is T0+7d+500us, so the lookback starts at T0+500us. The ms cohort at
/// T0 straddles it: `short` (ends T0+300us) is wholly outside the window and
/// `long` (starts T0+900us) is inside. Editing `long` must leave `short` intact
/// and duplicate neither row.
#[test]
fn python_submillisecond_straddle_of_seven_day_lookback_keeps_outside_sibling() {
    let (source, dest, timestamp) = setup();
    let short = event(
        timestamp + Duration::microseconds(100),
        Duration::microseconds(200),
        "short",
    );
    let long = event(
        timestamp + Duration::microseconds(900),
        Duration::seconds(10),
        "long",
    );
    let latest = event(
        timestamp + Duration::days(7),
        Duration::microseconds(500),
        "latest",
    );
    write(&source, &[short.clone(), long.clone(), latest.clone()]);
    pull(&source, &dest);
    assert_rows(&dest, &rounded(&[short.clone(), long, latest.clone()]));

    let original = source
        .get_events(SOURCE, None, None, None)
        .unwrap()
        .into_iter()
        .find(|row| row.data["title"] == "long")
        .unwrap();
    source
        .delete_events_by_id(SOURCE, vec![original.id.unwrap()])
        .unwrap();
    let edited = event(
        timestamp + Duration::microseconds(900),
        Duration::seconds(20),
        "long",
    );
    write(&source, std::slice::from_ref(&edited));
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(
            &dest,
            &rounded(&[short.clone(), edited.clone(), latest.clone()]),
        );
    }
}

/// The native Datastore destination stores starts and durations at full
/// precision, so no rounding applies on write.
#[test]
fn native_datastore_destination_keeps_precise_submillisecond_starts() {
    let (source, _, timestamp) = setup();
    let dest = Datastore::new_in_memory(false);
    let expected = [
        event(
            timestamp + Duration::microseconds(345),
            Duration::seconds(10),
            "same",
        ),
        event(
            timestamp + Duration::microseconds(345),
            Duration::seconds(10),
            "same",
        ),
        event(
            timestamp + Duration::microseconds(678),
            Duration::seconds(10),
            "same",
        ),
        event(
            timestamp + Duration::microseconds(678),
            Duration::zero(),
            "point",
        ),
    ];
    write(&source, &expected);
    for _ in 0..3 {
        sync_with(&source, &dest, &SyncSpec::default()).unwrap();
        assert_multiset(dest.get_events(DEST, None, None, None).unwrap(), &expected);
    }
}

/// An intentional first import clipped to S = T0+50.000700s. The source row
/// starts at T0+0.000345s and ends T0+100.000345s. The Python destination floors
/// the stored start to T0+50s, so the stored end is 700us short of the source
/// end. The clipped head is intentional, so later pulls keep that one row and
/// do not re-insert the source tail as a boundary fragment.
#[test]
fn python_partial_first_import_with_submillisecond_start_gains_no_fragment() {
    let (source, dest, timestamp) = setup();
    let original = event(
        timestamp + Duration::microseconds(345),
        Duration::seconds(100),
        "partial",
    );
    write(&source, std::slice::from_ref(&original));
    let start = timestamp + Duration::seconds(50) + Duration::microseconds(700);
    let spec = SyncSpec {
        start: Some(start),
        ..SyncSpec::default()
    };
    sync_with(&source, &dest, &spec).unwrap();
    let clipped = event(start, Duration::microseconds(49_999_645), "partial");

    assert_rows(&dest, &rounded(std::slice::from_ref(&clipped)));
    for _ in 0..2 {
        pull(&source, &dest);
        assert_rows(&dest, &rounded(std::slice::from_ref(&clipped)));
    }

    let newer = event(
        timestamp + Duration::seconds(120),
        Duration::zero(),
        "newer",
    );
    write(&source, std::slice::from_ref(&newer));
    pull(&source, &dest);
    assert_rows(&dest, &rounded(&[clipped.clone(), newer]));
}

/// Source wrapper whose next incremental read (start set, end unset) fails once.
/// Copied from `sync_reconcile_retry.rs`, since integration-test crates cannot
/// share helpers.
#[derive(Debug)]
struct FlakySource {
    store: Datastore,
    fail_next: Cell<bool>,
}

impl AccessMethod for FlakySource {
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
        if start.is_some() && end.is_none() && self.fail_next.replace(false) {
            return Err("injected incremental read failure".to_string());
        }
        AccessMethod::get_events(&self.store, bucket_id, start, end, limit)
    }

    // Deliberately omit both new methods: an existing wrapper must retain
    // incremental behavior through the compatibility defaults.
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        AccessMethod::insert_events(&self.store, bucket_id, events)
    }

    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.store, bucket_id)
    }

    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        AccessMethod::heartbeat(&self.store, bucket_id, event, duration)
    }

    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String> {
        AccessMethod::delete_events_by_id(&self.store, bucket_id, event_ids)
    }
}

/// A growing submillisecond-start row plus a submillisecond arrival. The first
/// pass fails at the incremental read, so the tail write is deferred and the
/// arrival is not copied. The retry then applies both.
#[test]
fn python_retry_after_interrupted_fetch_applies_tail_and_submillisecond_arrival() {
    let (store, dest, timestamp) = setup();
    let source = FlakySource {
        store,
        fail_next: Cell::new(false),
    };
    let growing = event(
        timestamp + Duration::microseconds(345),
        Duration::seconds(10),
        "growing",
    );
    write(&source.store, std::slice::from_ref(&growing));
    sync_with(&source, &dest, &SyncSpec::default()).unwrap();
    assert_rows(&dest, &rounded(std::slice::from_ref(&growing)));

    let grown = event(
        timestamp + Duration::microseconds(345),
        Duration::seconds(20),
        "growing",
    );
    let arrival = event(
        timestamp + Duration::seconds(12) + Duration::microseconds(678),
        Duration::seconds(1),
        "arrival",
    );
    let id = source.store.get_events(SOURCE, None, None, None).unwrap()[0]
        .id
        .unwrap();
    source.store.delete_events_by_id(SOURCE, vec![id]).unwrap();
    write(&source.store, &[grown.clone(), arrival.clone()]);

    source.fail_next.set(true);
    let error = sync_with(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(
        error.contains("injected incremental read failure"),
        "{error}"
    );
    assert!(
        !source.fail_next.get(),
        "fault must fire in the incremental read"
    );
    assert_rows(&dest, &rounded(std::slice::from_ref(&growing)));

    sync_with(&source, &dest, &SyncSpec::default()).unwrap();
    assert_rows(&dest, &rounded(&[grown, arrival]));
}

/// A full page can end inside a genuine same-start run. Distinct source
/// occurrences must survive even when that run exceeds the production page size.
#[test]
fn python_submillisecond_cohort_larger_than_page_keeps_every_occurrence() {
    let (source, dest, timestamp) = setup();
    let mut expected = vec![
        event(
            timestamp + Duration::microseconds(345),
            Duration::zero(),
            "same"
        );
        5001
    ];
    expected.push(event(
        timestamp + Duration::microseconds(678),
        Duration::zero(),
        "other",
    ));
    write(&source, &expected);
    for _ in 0..2 {
        pull(&source, &dest);
        assert_rows(&dest, &rounded(&expected));
    }
}

/// A destination row at the millisecond below the source start is the source row: Python
/// stores every such row that way, and rewriting it would write the whole window again on every
/// pass. The cost is that a native source start moved by less than a millisecond, with nothing
/// else changed, is not copied. Every other edit (payload, duration, start by a millisecond or
/// more) still is.
#[test]
fn native_start_edit_within_millisecond_is_not_copied_but_other_edits_are() {
    let (source, _, timestamp) = setup();
    let dest = Datastore::new_in_memory(false);
    write(&source, &[event(timestamp, Duration::seconds(10), "same")]);
    sync_with(&source, &dest, &SyncSpec::default()).unwrap();
    let original = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    let mut moved = original.clone();
    moved.timestamp += Duration::microseconds(345);
    write(&source, std::slice::from_ref(&moved));
    for _ in 0..3 {
        sync_with(&source, &dest, &SyncSpec::default()).unwrap();
        assert_multiset(
            dest.get_events(DEST, None, None, None).unwrap(),
            std::slice::from_ref(&original),
        );
    }
    let mut edited = moved.clone();
    edited.data = serde_json::from_value(serde_json::json!({"label": "edited"})).unwrap();
    write(&source, std::slice::from_ref(&edited));
    for _ in 0..3 {
        sync_with(&source, &dest, &SyncSpec::default()).unwrap();
        assert_multiset(
            dest.get_events(DEST, None, None, None).unwrap(),
            std::slice::from_ref(&edited),
        );
    }
}

#[test]
fn python_rounded_partial_cut_near_millisecond_edge_survives_paginated_resume() {
    let (source, dest, timestamp) = setup();
    let original = event(
        timestamp + Duration::microseconds(345),
        Duration::nanoseconds(100_001_000_100),
        "partial",
    );
    write(&source, &[original]);
    let spec = SyncSpec {
        start: Some(timestamp + Duration::seconds(50) + Duration::nanoseconds(999_700)),
        ..SyncSpec::default()
    };
    sync_with(&source, &dest, &spec).unwrap();
    let initial = rows(&dest);
    assert_eq!(initial.len(), 1);
    let later: Vec<_> = (0..5001)
        .map(|i| {
            event(
                timestamp + Duration::seconds(200 + i),
                Duration::zero(),
                "later",
            )
        })
        .collect();
    write(&source, &later);
    pull(&source, &dest);
    let actual = rows(&dest);
    assert_eq!(
        actual.len(),
        5002,
        "partial import must not gain a fragment"
    );
    assert!(
        actual.contains(&initial[0]),
        "partial row must be unchanged"
    );
}

#[test]
fn python_source_full_page_tie_does_not_create_negative_duration_at_precise_cut() {
    let (store, _, timestamp) = setup();
    let mut events = vec![event(timestamp, Duration::zero(), "before-cut"); 5001];
    events.push(event(timestamp, Duration::seconds(10), "overlaps-cut"));
    write(&store, &events);
    let source = PythonDestination(store, Cell::new(Some(20)));
    let dest = Datastore::new_in_memory(false);
    let spec = SyncSpec {
        start: Some(timestamp + Duration::microseconds(300)),
        ..SyncSpec::default()
    };
    sync_with(&source, &dest, &spec).unwrap();
    let actual = dest.get_events(DEST, None, None, None).unwrap();
    assert!(
        actual.iter().all(|row| row.duration >= Duration::zero()),
        "negative duration at cut"
    );
    assert_eq!(actual.len(), 1, "rows ending before cut are not imported");
}

#[test]
fn native_partial_import_cut_within_source_millisecond_is_not_expanded() {
    let (source, _, timestamp) = setup();
    let dest = Datastore::new_in_memory(false);
    let original = event(
        timestamp + Duration::microseconds(100),
        Duration::seconds(10),
        "partial",
    );
    write(&source, &[original]);
    let cut = timestamp + Duration::microseconds(700);
    let spec = SyncSpec {
        start: Some(cut),
        ..SyncSpec::default()
    };
    sync_with(&source, &dest, &spec).unwrap();
    let initial = dest.get_events(DEST, None, None, None).unwrap();
    assert_eq!(initial[0].timestamp, cut);
    for _ in 0..3 {
        sync_with(&source, &dest, &SyncSpec::default()).unwrap();
        assert_multiset(dest.get_events(DEST, None, None, None).unwrap(), &initial);
    }
}

#[test]
fn python_source_oversized_group_advances_without_repeating_or_losing_older_rows() {
    let (store, _, timestamp) = setup();
    let mut expected = vec![event(timestamp, Duration::zero(), "same"); 5001];
    // Native source precision must not be skipped by a millisecond-sized step,
    // and the exactly aligned next bound must be consumed just once.
    expected.push(event(
        timestamp - Duration::microseconds(100),
        Duration::zero(),
        "older",
    ));
    expected.push(event(
        timestamp - Duration::milliseconds(1),
        Duration::zero(),
        "next-bound",
    ));
    expected.push(event(
        timestamp - Duration::seconds(1),
        Duration::zero(),
        "oldest",
    ));
    write(&store, &expected);
    let source = PythonDestination(store, Cell::new(Some(20)));
    let dest = Datastore::new_in_memory(false);
    sync_with(&source, &dest, &SyncSpec::default()).unwrap();
    assert_multiset(dest.get_events(DEST, None, None, None).unwrap(), &expected);
}

#[test]
fn python_source_page_of_distinct_starts_within_a_rounded_end_makes_progress() {
    // The first page ends between these starts. Rounded up, that end selects a full page that
    // begins no earlier, although its events have different timestamps.
    let (store, _, timestamp) = setup();
    let mut expected: Vec<_> = (0..6000)
        .map(|i| {
            event(
                floor_ms(timestamp) + Duration::nanoseconds(150 * i),
                Duration::seconds(2),
                &i.to_string(),
            )
        })
        .collect();
    expected.push(event(
        timestamp - Duration::seconds(1),
        Duration::seconds(3),
        "overlapping",
    ));
    write(&store, &expected);
    let source = PythonDestination(store, Cell::new(Some(20)));
    let dest = Datastore::new_in_memory(false);
    sync_with(&source, &dest, &SyncSpec::default()).unwrap();
    assert_multiset(dest.get_events(DEST, None, None, None).unwrap(), &expected);
}

#[test]
fn python_source_mixed_page_at_precise_resume_keeps_overlapping_arrival() {
    let (store, _, timestamp) = setup();
    let old = event(timestamp, Duration::microseconds(500), "old");
    write(&store, std::slice::from_ref(&old));
    let source = PythonDestination(store, Cell::new(Some(30)));
    let dest = Datastore::new_in_memory(false);
    sync_with(&source, &dest, &SyncSpec::default()).unwrap();
    let arrival = event(
        timestamp - Duration::days(8),
        Duration::days(8) + Duration::seconds(10),
        "arrival",
    );
    let mut later: Vec<_> = (1..5000)
        .map(|i| event(timestamp + Duration::seconds(i), Duration::zero(), "later"))
        .collect();
    later.push(arrival.clone());
    write(&source.0, &later);
    sync_with(&source, &dest, &SyncSpec::default()).unwrap();
    let actual = dest.get_events(DEST, None, None, None).unwrap();
    assert_eq!(actual.len(), 5001);
    assert!(
        actual.iter().any(|row| row.data == arrival.data),
        "overlapping arrival was dropped"
    );
}

#[test]
fn partial_import_is_reserved_before_new_event_at_its_cut_is_matched() {
    let (source, _, timestamp) = setup();
    let dest = Datastore::new_in_memory(false);
    write(
        &source,
        &[event(timestamp, Duration::seconds(100), "partial")],
    );
    let cut = timestamp + Duration::seconds(50);
    sync_with(
        &source,
        &dest,
        &SyncSpec {
            start: Some(cut),
            ..SyncSpec::default()
        },
    )
    .unwrap();
    let mut expected = dest.get_events(DEST, None, None, None).unwrap();
    let arrival = event(cut, Duration::seconds(10), "arrival");
    write(&source, std::slice::from_ref(&arrival));
    expected.push(arrival);
    for _ in 0..3 {
        sync_with(&source, &dest, &SyncSpec::default()).unwrap();
        assert_multiset(dest.get_events(DEST, None, None, None).unwrap(), &expected);
    }
}

// Incremental writes can advance the implicit cursor beyond a failed final
// replacement. Retry must use the persisted cursor, not the newest inserted row.
#[test]
fn failed_tail_write_does_not_leave_cursor_beyond_its_edit_window() {
    let (source, dest, timestamp) = setup();
    write(
        &source,
        &[event(timestamp, Duration::seconds(10), "growing")],
    );
    pull(&source, &dest);
    let mut growing = source.get_events(SOURCE, None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(20);
    let arrival = event(timestamp + Duration::days(8), Duration::zero(), "arrival");
    write(&source, &[growing.clone(), arrival.clone()]);
    dest.1.set(Some(usize::MAX));
    let error = sync_with(&source, &dest, &SyncSpec::default()).unwrap_err();
    assert!(error.contains("injected tail write failure"), "{error}");
    pull(&source, &dest);
    assert_rows(&dest, &[growing, arrival]);
}

#[test]
fn python_complete_same_payload_sibling_is_not_reserved_as_an_import_cut() {
    let (source, dest, timestamp) = setup();
    let expected = [
        event(
            timestamp + Duration::microseconds(345),
            Duration::seconds(100),
            "same",
        ),
        event(
            timestamp + Duration::seconds(50) + Duration::microseconds(678),
            Duration::seconds(50),
            "same",
        ),
    ];
    write(&source, &expected);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &rounded(&expected));
    }
}

#[test]
fn python_unchanged_distinct_start_rows_preserve_ids_at_scale() {
    for count in [1_000, 4_000] {
        let (source, dest, timestamp) = setup();
        let expected: Vec<_> = (0..count)
            .map(|index| {
                event(
                    timestamp + Duration::seconds(index) + Duration::microseconds(345),
                    Duration::seconds(1),
                    &format!("row-{index}"),
                )
            })
            .collect();
        write(&source, &expected);
        pull(&source, &dest);
        let initial: HashMap<_, _> = rows(&dest)
            .into_iter()
            .map(|row| (row.data["title"].as_str().unwrap().to_owned(), row))
            .collect();
        assert_eq!(initial.len(), count as usize);
        let expected: HashMap<_, _> = rounded(&expected)
            .into_iter()
            .map(|row| (row.data["title"].as_str().unwrap().to_owned(), row))
            .collect();

        let started = std::time::Instant::now();
        pull(&source, &dest);
        let elapsed = started.elapsed();
        eprintln!("unchanged Python pull: {count} distinct-start rows in {elapsed:?}");

        let actual = rows(&dest);
        assert_eq!(actual.len(), count as usize);
        let mut initial = initial;
        for row in actual {
            let title = row.data["title"].as_str().unwrap();
            let before = initial.remove(title).expect("unexpected or repeated title");
            assert_eq!(row.id, before.id, "destination ID changed for {title}");
            assert_eq!(row, expected[title], "row contents changed for {title}");
        }
        assert!(initial.is_empty());
    }
}

#[test]
fn python_pull_preserves_coverage_of_distinct_overlapping_same_payload_rows() {
    let (source, dest, timestamp) = setup();
    let first = event(timestamp, Duration::seconds(10), "same");
    write(&source, std::slice::from_ref(&first));
    pull(&source, &dest);
    let second = event(
        timestamp + Duration::seconds(9),
        Duration::seconds(6),
        "same",
    );
    write(&source, std::slice::from_ref(&second));
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &[first.clone(), second.clone()]);
    }
}

#[test]
fn python_pull_restores_rows_previously_coalesced_by_heartbeat() {
    let (source, dest, timestamp) = setup();
    let first = event(timestamp, Duration::seconds(10), "same");
    write(&source, std::slice::from_ref(&first));
    pull(&source, &dest);
    let second = event(
        timestamp + Duration::seconds(9),
        Duration::seconds(6),
        "same",
    );
    write(&source, std::slice::from_ref(&second));
    // Model an older sync's heartbeat merge: A[0,10] + clipped B[10,15].
    dest.heartbeat(
        DEST,
        event(
            timestamp + Duration::seconds(10),
            Duration::seconds(5),
            "same",
        ),
        0.0,
    )
    .unwrap();
    assert_rows(&dest, &[event(timestamp, Duration::seconds(15), "same")]);
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &[first.clone(), second.clone()]);
    }
}

#[test]
fn python_coalesced_recovery_preserves_mixed_payload_timestamp_ties() {
    let (source, dest, timestamp) = setup();
    let first = event(timestamp, Duration::seconds(10), "same");
    write(&source, std::slice::from_ref(&first));
    pull(&source, &dest);
    let second = event(
        timestamp + Duration::seconds(9),
        Duration::seconds(6),
        "same",
    );
    let sibling = event(second.timestamp, Duration::seconds(7), "different");
    write(&source, &[second.clone(), sibling]);
    dest.heartbeat(
        DEST,
        event(
            timestamp + Duration::seconds(10),
            Duration::seconds(5),
            "same",
        ),
        0.0,
    )
    .unwrap();
    pull(&source, &dest);
    assert!(
        rows(&dest).iter().any(|row| row == &second),
        "coalesced source row must be restored in full: {:?}",
        rows(&dest)
    );
}

#[test]
fn python_coalesced_recovery_survives_anchor_title_edit() {
    let (source, dest, timestamp) = setup();
    write(&source, &[event(timestamp, Duration::seconds(10), "old")]);
    pull(&source, &dest);
    let second = event(
        timestamp + Duration::seconds(9),
        Duration::seconds(6),
        "old",
    );
    write(&source, std::slice::from_ref(&second));
    dest.heartbeat(
        DEST,
        event(
            timestamp + Duration::seconds(10),
            Duration::seconds(5),
            "old",
        ),
        0.0,
    )
    .unwrap();
    let mut first = source
        .get_events(SOURCE, None, None, None)
        .unwrap()
        .into_iter()
        .find(|row| row.timestamp == timestamp)
        .unwrap();
    first.data.insert("title".into(), json!("new"));
    write(&source, std::slice::from_ref(&first));
    for _ in 0..3 {
        pull(&source, &dest);
        assert_rows(&dest, &[first.clone(), second.clone()]);
    }
}

#[test]
fn python_pull_keeps_late_overlapping_row_that_ends_at_the_cursor() {
    let (source, dest, timestamp) = setup();
    let first = event(timestamp, Duration::seconds(10), "first");
    write(&source, std::slice::from_ref(&first));
    pull(&source, &dest);
    // Arrives late, starts before the cursor and ends exactly on it.
    let late = event(
        timestamp + Duration::seconds(5),
        Duration::seconds(5),
        "late",
    );
    write(&source, std::slice::from_ref(&late));
    for _ in 0..2 {
        pull(&source, &dest);
        assert_rows(&dest, &[first.clone(), late.clone()]);
    }
}

/// A late event is added once, although Python stores its start floored
/// (ActivityWatch/aw-server-rust#696).
#[test]
fn python_pull_adds_late_events_once() {
    let (source, dest, t0) = setup();
    let hour = Duration::hours(1);
    write(
        &source,
        &[event(t0, hour, "a"), event(t0 + hour * 5, hour, "b")],
    );
    pull(&source, &dest);

    let late = t0 + hour * 2 + Duration::nanoseconds(456_789);
    let sibling = late + Duration::microseconds(200);
    let point = event(t0 + hour * 3, Duration::zero(), "point");
    write(
        &source,
        &[
            event(late, Duration::nanoseconds(1_234_567), "late"),
            event(sibling, Duration::minutes(1), "sibling"),
            point.clone(),
            point,
        ],
    );
    for _ in 0..4 {
        pull(&source, &dest);
        assert_eq!(rows(&dest).len(), 6);
    }
}
