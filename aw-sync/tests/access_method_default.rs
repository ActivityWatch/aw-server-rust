use std::collections::HashMap;

use aw_datastore::DatastoreError;
use aw_models::{Bucket, Event};
use aw_sync::AccessMethod;
use chrono::{DateTime, Utc};

/// An implementor written against the trait before `get_event` existed.
/// It must keep compiling, and the missing capability must surface as an error.
#[derive(Debug)]
struct LegacyAccessMethod;

impl AccessMethod for LegacyAccessMethod {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        Ok(HashMap::new())
    }
    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        Err(DatastoreError::NoSuchBucket(bucket_id.to_string()))
    }
    fn create_bucket(&self, _bucket: &Bucket) -> Result<(), DatastoreError> {
        Ok(())
    }
    fn get_events(
        &self,
        _bucket_id: &str,
        _start: Option<DateTime<Utc>>,
        _end: Option<DateTime<Utc>>,
        _limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        Ok(vec![])
    }
    fn insert_events(&self, _bucket_id: &str, _events: Vec<Event>) -> Result<(), String> {
        Ok(())
    }
    fn get_event_count(&self, _bucket_id: &str) -> Result<i64, String> {
        Ok(0)
    }
    fn heartbeat(&self, _bucket_id: &str, _event: Event, _duration: f64) -> Result<(), String> {
        Ok(())
    }
    fn delete_events_by_id(&self, _bucket_id: &str, _event_ids: Vec<i64>) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn implementor_without_get_event_compiles_and_reports_missing_capability() {
    let err = LegacyAccessMethod
        .get_event("bucket", 7)
        .expect_err("default get_event must not fabricate an event");
    assert!(
        err.contains("get_event"),
        "error should name the capability: {err}"
    );
    assert!(
        err.contains("bucket"),
        "error should name the bucket: {err}"
    );
}
