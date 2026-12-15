//! Python aw-server transport regressions (ActivityWatch/aw-server-rust#935).
//!
//! aw-core's Bucket.get floors start bounds and ceils end bounds to milliseconds;
//! PeeweeStorage then clips events to those bounds. Event input timestamps are
//! floored to milliseconds, while durations retain microsecond precision. A
//! bounded read can return 190.200 seconds for a row clipped by a 190.199255-second
//! cursor even though an unbounded read preserves the original duration.
use std::collections::HashMap;

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};
use aw_sync::{sync_datastores, AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

#[derive(Debug)]
struct PythonDestination(Datastore);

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

    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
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
    let dest = PythonDestination(Datastore::new_in_memory(false));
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
