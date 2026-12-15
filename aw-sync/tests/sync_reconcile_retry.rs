//! A failed incremental read must not leave the resume cursor past unread rows.
use std::cell::Cell;
use std::collections::HashMap;

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};
use aw_sync::{sync_datastores, AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

#[derive(Debug)]
struct FailNextIncrementalRead {
    datastore: Datastore,
    fail_next: Cell<bool>,
    fail_tail_write: Cell<bool>,
}

impl AccessMethod for FailNextIncrementalRead {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AccessMethod::get_buckets(&self.datastore)
    }

    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        self.datastore.get_bucket(bucket_id)
    }

    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        AccessMethod::create_bucket(&self.datastore, bucket)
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
        AccessMethod::get_events(&self.datastore, bucket_id, start, end, limit)
    }

    fn get_events_unclipped(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        AccessMethod::get_events_unclipped(&self.datastore, bucket_id, start, end, limit)
    }

    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        AccessMethod::get_event(&self.datastore, bucket_id, event_id)
    }

    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        if events
            .iter()
            .any(|event| event.id.is_some() && event.duration == Duration::seconds(20))
            && self.fail_tail_write.replace(false)
        {
            return Err("injected deferred tail write failure".to_string());
        }
        AccessMethod::insert_events(&self.datastore, bucket_id, events)
    }

    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.datastore, bucket_id)
    }

    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        AccessMethod::heartbeat(&self.datastore, bucket_id, event, duration)
    }

    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String> {
        AccessMethod::delete_events_by_id(&self.datastore, bucket_id, event_ids)
    }
}

#[test]
fn retry_after_incremental_failure_keeps_rows_inside_latest_extension() {
    let source = FailNextIncrementalRead {
        datastore: Datastore::new_in_memory(false),
        fail_next: Cell::new(false),
        fail_tail_write: Cell::new(false),
    };
    let dest = Datastore::new_in_memory(false);
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "retry", "type": "test", "hostname": "peer", "client": "test"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let timestamp: DateTime<Utc> = "2026-11-29T14:20:05.102Z".parse().unwrap();
    let event = Event::new(
        timestamp,
        Duration::seconds(10),
        json!({"value": "growing"}).as_object().unwrap().clone(),
    );
    source.insert_events("retry", vec![event]).unwrap();
    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();

    let mut growing = source
        .datastore
        .get_events("retry", None, None, None)
        .unwrap()[0]
        .clone();
    growing.duration = Duration::seconds(20);
    let arrival = Event::new(
        timestamp + Duration::seconds(12),
        Duration::seconds(1),
        json!({"value": "arrived during extension"})
            .as_object()
            .unwrap()
            .clone(),
    );
    source
        .insert_events("retry", vec![growing, arrival.clone()])
        .unwrap();
    source.fail_next.set(true);
    let error = sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap_err();
    assert!(error.contains("injected incremental read failure"));
    assert!(
        !source.fail_next.get(),
        "fault must fire in the incremental read"
    );

    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();
    let got = dest
        .get_events("retry-synced-from-peer", None, None, None)
        .unwrap();
    assert!(
        got.contains(&arrival),
        "retry skipped unread arrival: {got:?}"
    );
    assert_eq!(got.len(), 2);
    assert!(got
        .iter()
        .any(|e| e.timestamp == timestamp && e.duration == Duration::seconds(20)));
}

#[test]
fn retry_after_tail_write_failure_keeps_edit_before_eight_day_jump() {
    let source = Datastore::new_in_memory(false);
    let dest = FailNextIncrementalRead {
        datastore: Datastore::new_in_memory(false),
        fail_next: Cell::new(false),
        fail_tail_write: Cell::new(false),
    };
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "retry", "type": "test", "hostname": "peer", "client": "test"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let timestamp: DateTime<Utc> = "2026-11-29T14:20:05.102Z".parse().unwrap();
    let first = Event::new(
        timestamp,
        Duration::seconds(10),
        json!({"value":"growing"}).as_object().unwrap().clone(),
    );
    source.insert_events("retry", &[first]).unwrap();
    source.force_commit().unwrap();
    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();
    let mut growing = source.get_events("retry", None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(20);
    let later = Event::new(
        timestamp + Duration::days(8),
        Duration::seconds(1),
        json!({"value":"later"}).as_object().unwrap().clone(),
    );
    source
        .insert_events("retry", &[growing.clone(), later.clone()])
        .unwrap();
    source.force_commit().unwrap();
    dest.fail_tail_write.set(true);
    assert!(
        sync_datastores(&source, &dest, false, None, &SyncSpec::default())
            .unwrap_err()
            .contains("injected deferred tail write failure")
    );
    for _ in 0..2 {
        sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();
        let got = dest
            .get_events("retry-synced-from-peer", None, None, None)
            .unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.contains(&growing), "retry lost pending growth: {got:?}");
        assert!(got.contains(&later));
    }
}

#[test]
fn retry_after_tail_write_failure_keeps_arrival_inside_extension_and_edit() {
    let source = Datastore::new_in_memory(false);
    let dest = FailNextIncrementalRead {
        datastore: Datastore::new_in_memory(false),
        fail_next: Cell::new(false),
        fail_tail_write: Cell::new(false),
    };
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "retry", "type": "test", "hostname": "peer", "client": "test"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let timestamp: DateTime<Utc> = "2026-11-29T14:20:05.102Z".parse().unwrap();
    let first = Event::new(
        timestamp,
        Duration::seconds(10),
        json!({"value":"growing"}).as_object().unwrap().clone(),
    );
    source.insert_events("retry", &[first]).unwrap();
    source.force_commit().unwrap();
    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();
    let mut growing = source.get_events("retry", None, None, None).unwrap()[0].clone();
    growing.duration = Duration::seconds(20);
    // Starts inside the extension and ends beyond it.
    let inside = Event::new(
        timestamp + Duration::seconds(15),
        Duration::seconds(30),
        json!({"value":"inside"}).as_object().unwrap().clone(),
    );
    let later = Event::new(
        timestamp + Duration::days(8),
        Duration::seconds(1),
        json!({"value":"later"}).as_object().unwrap().clone(),
    );
    source
        .insert_events("retry", &[growing.clone(), inside.clone(), later.clone()])
        .unwrap();
    source.force_commit().unwrap();
    dest.fail_tail_write.set(true);
    assert!(
        sync_datastores(&source, &dest, false, None, &SyncSpec::default())
            .unwrap_err()
            .contains("injected deferred tail write failure")
    );
    for _ in 0..2 {
        sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();
        let got = dest
            .get_events("retry-synced-from-peer", None, None, None)
            .unwrap();
        assert_eq!(got.len(), 3, "multiplicity drifted: {got:?}");
        assert!(got.contains(&growing), "lost pending growth: {got:?}");
        assert!(got.contains(&inside), "lost or clipped inside row: {got:?}");
        assert!(got.contains(&later));
    }
}

#[test]
fn retry_after_incremental_failure_keeps_point_starting_at_the_old_cursor() {
    let source = FailNextIncrementalRead {
        datastore: Datastore::new_in_memory(false),
        fail_next: Cell::new(false),
        fail_tail_write: Cell::new(false),
    };
    let dest = Datastore::new_in_memory(false);
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "retry", "type": "test", "hostname": "peer", "client": "test"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let timestamp: DateTime<Utc> = "2026-11-29T14:20:05.102Z".parse().unwrap();
    let event = Event::new(
        timestamp,
        Duration::seconds(10),
        json!({"value": "growing"}).as_object().unwrap().clone(),
    );
    source.insert_events("retry", vec![event]).unwrap();
    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();

    let mut growing = source
        .datastore
        .get_events("retry", None, None, None)
        .unwrap()[0]
        .clone();
    growing.duration = Duration::seconds(20);
    // Starts exactly at the old resume cursor, inside the extension.
    let at_cursor = Event::new(
        timestamp + Duration::seconds(10),
        Duration::seconds(5),
        json!({"value": "at cursor"}).as_object().unwrap().clone(),
    );
    source
        .insert_events("retry", vec![growing, at_cursor.clone()])
        .unwrap();
    source.fail_next.set(true);
    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap_err();
    assert!(
        !source.fail_next.get(),
        "fault must fire in the incremental read"
    );

    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();
    let got = dest
        .get_events("retry-synced-from-peer", None, None, None)
        .unwrap();
    assert!(
        got.contains(&at_cursor),
        "retry skipped point at cursor: {got:?}"
    );
    assert_eq!(got.len(), 2);
}
