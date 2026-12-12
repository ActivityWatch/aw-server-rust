/// A destination that keeps only microseconds, like the Python aw-server.
///
/// Rust datastores keep nanoseconds. Reconciliation must not mistake the
/// rounded copy of an unchanged source row for a missing or deleted one.
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};
use aw_sync::{AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

#[derive(Debug)]
struct MicrosDestination {
    datastore: Datastore,
    writes: AtomicUsize,
}

fn micros(ts: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(ts.timestamp_micros()).unwrap()
}

fn round(mut event: Event) -> Event {
    event.timestamp = micros(event.timestamp);
    event.duration = Duration::microseconds(event.duration.num_microseconds().unwrap());
    event
}

impl AccessMethod for MicrosDestination {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AccessMethod::get_buckets(&self.datastore)
    }
    fn get_bucket(&self, id: &str) -> Result<Bucket, DatastoreError> {
        self.datastore.get_bucket(id)
    }
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        let mut bucket = bucket.clone();
        bucket.created = bucket.created.map(micros);
        AccessMethod::create_bucket(&self.datastore, &bucket)
    }
    fn get_events(
        &self,
        id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        AccessMethod::get_events(&self.datastore, id, start, end, limit)
    }
    fn get_event(&self, id: &str, event_id: i64) -> Result<Event, String> {
        AccessMethod::get_event(&self.datastore, id, event_id)
    }
    fn insert_events(&self, id: &str, events: Vec<Event>) -> Result<(), String> {
        self.writes.fetch_add(events.len(), Ordering::Relaxed);
        AccessMethod::insert_events(&self.datastore, id, events.into_iter().map(round).collect())
    }
    fn get_event_count(&self, id: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.datastore, id)
    }
    fn heartbeat(&self, id: &str, event: Event, duration: f64) -> Result<(), String> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        AccessMethod::heartbeat(&self.datastore, id, round(event), duration)
    }
    fn delete_events_by_id(&self, id: &str, ids: Vec<i64>) -> Result<(), String> {
        self.writes.fetch_add(ids.len(), Ordering::Relaxed);
        AccessMethod::delete_events_by_id(&self.datastore, id, ids)
    }
}

#[test]
fn unchanged_history_does_not_churn_on_a_microsecond_destination() {
    let source = Datastore::new_in_memory(false);
    let destination = MicrosDestination {
        datastore: Datastore::new_in_memory(false),
        writes: AtomicUsize::new(0),
    };
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "window", "hostname": "phone", "client": "test", "type": "currentwindow",
        "created": "2026-01-01T00:00:00.123456789Z"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let t0 = Utc::now() - Duration::hours(2);
    let t0 = t0 - Duration::nanoseconds(t0.timestamp_subsec_nanos() as i64)
        + Duration::nanoseconds(123_456_789);
    let event = |offset: Duration, title: &str| Event {
        id: None,
        timestamp: t0 + offset,
        duration: Duration::seconds(60),
        data: serde_json::from_value(json!({"title": title})).unwrap(),
    };
    // A historical row, a gap, then the cursor row.
    source
        .insert_events(
            "window",
            &[
                event(Duration::zero(), "historical"),
                event(Duration::minutes(10), "cursor"),
            ],
        )
        .unwrap();
    source.force_commit().unwrap();
    let sync = || {
        aw_sync::sync_datastores(
            &source,
            &destination,
            true,
            Some("phone"),
            &SyncSpec::default(),
        )
    };
    sync().unwrap();
    assert_eq!(destination.get_event_count("window").unwrap(), 2);
    for pass in 0..3 {
        destination.writes.store(0, Ordering::Relaxed);
        sync().unwrap();
        assert_eq!(
            destination.writes.load(Ordering::Relaxed),
            0,
            "pass {pass}: unchanged rows were rewritten"
        );
        assert_eq!(destination.get_event_count("window").unwrap(), 2);
    }
}

#[test]
fn shortened_straddler_survives_microsecond_destination_rounding() {
    let source = Datastore::new_in_memory(false);
    let destination = MicrosDestination {
        datastore: Datastore::new_in_memory(false),
        writes: AtomicUsize::new(0),
    };
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "window", "hostname": "phone", "client": "test", "type": "currentwindow"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let t0 = Utc::now() - Duration::days(12);
    let t0 = t0 - Duration::nanoseconds(t0.timestamp_subsec_nanos() as i64)
        + Duration::nanoseconds(123_456_789);
    let event = |timestamp, duration, title: &str| Event {
        id: None,
        timestamp,
        duration,
        data: serde_json::from_value(json!({"title": title})).unwrap(),
    };
    source
        .insert_events(
            "window",
            &[
                event(t0, Duration::days(8), "long"),
                event(t0 + Duration::days(10), Duration::minutes(1), "cursor"),
            ],
        )
        .unwrap();
    source.force_commit().unwrap();
    let sync = || {
        aw_sync::sync_datastores(
            &source,
            &destination,
            true,
            Some("phone"),
            &SyncSpec {
                prune_deletions: true,
                ..SyncSpec::default()
            },
        )
    };
    sync().unwrap();
    let id = source
        .get_events("window", None, None, None)
        .unwrap()
        .into_iter()
        .find(|row| row.timestamp == t0)
        .unwrap()
        .id
        .unwrap();
    source.delete_events_by_id("window", vec![id]).unwrap();
    source
        .insert_events("window", &[event(t0, Duration::days(2), "long")])
        .unwrap();
    source.force_commit().unwrap();
    for _ in 0..3 {
        sync().unwrap();
        let rows = destination.get_events("window", None, None, None).unwrap();
        let row = rows
            .iter()
            .find(|row| row.data["title"] == "long")
            .expect("live prefix missing");
        assert_eq!(row.timestamp, micros(t0));
        assert_eq!(row.duration, Duration::days(2));
        assert_eq!(rows.len(), 2);
    }
}
