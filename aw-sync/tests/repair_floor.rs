use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};
use aw_sync::{AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

#[derive(Debug)]
struct CountingSource {
    datastore: Datastore,
    individual_reads: AtomicUsize,
}

impl AccessMethod for CountingSource {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AccessMethod::get_buckets(&self.datastore)
    }
    fn get_bucket(&self, id: &str) -> Result<Bucket, DatastoreError> {
        self.datastore.get_bucket(id)
    }
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        AccessMethod::create_bucket(&self.datastore, bucket)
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
        self.individual_reads.fetch_add(1, Ordering::Relaxed);
        AccessMethod::get_event(&self.datastore, id, event_id)
    }
    fn insert_events(&self, id: &str, events: Vec<Event>) -> Result<(), String> {
        AccessMethod::insert_events(&self.datastore, id, events)
    }
    fn get_event_count(&self, id: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.datastore, id)
    }
    fn heartbeat(&self, id: &str, event: Event, duration: f64) -> Result<(), String> {
        AccessMethod::heartbeat(&self.datastore, id, event, duration)
    }
    fn delete_events_by_id(&self, id: &str, ids: Vec<i64>) -> Result<(), String> {
        AccessMethod::delete_events_by_id(&self.datastore, id, ids)
    }
}

#[test]
fn historical_repair_does_not_fetch_rows_before_import_floor() {
    let source = CountingSource {
        datastore: Datastore::new_in_memory(false),
        individual_reads: AtomicUsize::new(0),
    };
    let destination = Datastore::new_in_memory(false);
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "window", "hostname": "phone", "client": "test", "type": "currentwindow"
    }))
    .unwrap();
    source.datastore.create_bucket(&bucket).unwrap();
    let t0 = Utc::now() - Duration::hours(2);
    let events: Vec<Event> = [0, 10, 40]
        .into_iter()
        .map(|minutes| {
            serde_json::from_value(json!({
                "timestamp": t0 + Duration::minutes(minutes),
                "duration": 60,
                "data": {"title": format!("event-{minutes}")}
            }))
            .unwrap()
        })
        .collect();
    source.datastore.insert_events("window", &events).unwrap();
    source.datastore.force_commit().unwrap();
    let spec = SyncSpec {
        start: Some(t0 + Duration::minutes(20)),
        ..SyncSpec::default()
    };
    aw_sync::sync_datastores(&source, &destination, true, Some("phone"), &spec).unwrap();
    for _ in 0..2 {
        source.individual_reads.store(0, Ordering::Relaxed);
        aw_sync::sync_datastores(&source, &destination, true, Some("phone"), &spec).unwrap();
        // One end-boundary hydration is required to disambiguate clipping;
        // neither unmatched row before the import floor should be fetched.
        assert_eq!(source.individual_reads.load(Ordering::Relaxed), 1);
        assert_eq!(
            destination.get_event_count("window", None, None).unwrap(),
            1
        );
    }
}

#[test]
fn microsecond_creation_roundtrip_can_resume_sync() {
    let source = Datastore::new_in_memory(false);
    let destination = Datastore::new_in_memory(false);
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "window", "hostname": "phone", "client": "test", "type": "currentwindow",
        "created": "2026-01-01T00:00:00.123456789Z"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let mut rounded = bucket.clone();
    // Python datetime / the Python server preserve microseconds, not nanoseconds.
    rounded.created =
        Some(DateTime::from_timestamp_micros(bucket.created.unwrap().timestamp_micros()).unwrap());
    destination.create_bucket(&rounded).unwrap();
    let event: Event = serde_json::from_value(json!({
        "timestamp": Utc::now() - Duration::minutes(10),
        "duration": 60, "data": {"title": "existing"}
    }))
    .unwrap();
    source
        .insert_events("window", std::slice::from_ref(&event))
        .unwrap();
    destination.insert_events("window", &[event]).unwrap();
    source.force_commit().unwrap();
    destination.force_commit().unwrap();
    for _ in 0..2 {
        aw_sync::sync_datastores(
            &source,
            &destination,
            true,
            Some("phone"),
            &SyncSpec::default(),
        )
        .unwrap();
        assert_eq!(
            destination.get_event_count("window", None, None).unwrap(),
            1
        );
    }
    let different_source = Datastore::new_in_memory(false);
    let mut different_bucket = bucket;
    different_bucket.created = rounded
        .created
        .map(|created| created + Duration::microseconds(1));
    different_source.create_bucket(&different_bucket).unwrap();
    different_source.force_commit().unwrap();
    let before = destination.get_events("window", None, None, None).unwrap();
    // Opted-in pruning refuses before any write: a colliding source could
    // otherwise have its additions pruned by the original owner.
    let error = aw_sync::sync_datastores(
        &different_source,
        &destination,
        true,
        Some("phone"),
        &SyncSpec {
            prune_deletions: true,
            ..SyncSpec::default()
        },
    )
    .unwrap_err();
    assert!(error.contains("creation provenance"));
    assert_eq!(
        destination.get_events("window", None, None, None).unwrap(),
        before
    );
    // By default a provenance mismatch degrades to append-only: a recreated
    // source bucket must keep syncing, never fail permanently.
    aw_sync::sync_datastores(
        &different_source,
        &destination,
        true,
        Some("phone"),
        &SyncSpec::default(),
    )
    .unwrap();
}
