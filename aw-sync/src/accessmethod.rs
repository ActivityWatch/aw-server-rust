use std::collections::HashMap;

use aw_client_rust::blocking::AwClient;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};

// This trait should be implemented by both AwClient and Datastore, unifying them under a single API
pub trait AccessMethod: std::fmt::Debug {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String>;
    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError>;
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError>;
    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String>;
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String>;
    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String>;
    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String>;
    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String>;
}

/// Every method here returns a `Result`, so a datastore failure must be reported
/// through it rather than unwrapped.
///
/// These used to `unwrap()`, which on Android turns any datastore error (a
/// dead worker thread, a locked or corrupt database, a disappearing sync file)
/// into a panic that unwinds out of the JNI `extern "C"` frame and aborts the
/// whole app — see ActivityWatch/aw-android#220.
impl AccessMethod for Datastore {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        Datastore::get_buckets(self).map_err(|e| format!("{e:?}"))
    }
    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        Datastore::get_bucket(self, bucket_id)
    }
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        Datastore::create_bucket(self, bucket)?;
        self.force_commit()?;
        Ok(())
    }
    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        Datastore::get_events(self, bucket_id, start, end, limit).map_err(|e| format!("{e:?}"))
    }
    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        Datastore::heartbeat_with_commit(self, bucket_id, event, duration, true)
            .map_err(|e| format!("{e:?}"))?;
        Ok(())
    }
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        // Not insert_events + force_commit: a large insert commits in its own
        // batch, and a failed commit there (disk full) would only be logged.
        // The same holds for heartbeat and delete when the batch's commit
        // interval runs out right after them.
        Datastore::insert_events_with_commit(self, bucket_id, &events[..], true)
            .map_err(|e| format!("{e:?}"))?;
        Ok(())
    }
    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        Datastore::get_event_count(self, bucket_id, None, None).map_err(|e| format!("{e:?}"))
    }
    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String> {
        Datastore::delete_events_by_id_with_commit(self, bucket_id, event_ids, true)
            .map_err(|e| format!("{e:?}"))?;
        Ok(())
    }
}

impl AccessMethod for AwClient {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AwClient::get_buckets(self).map_err(|e| e.to_string())
    }
    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        let bucket = AwClient::get_bucket(self, bucket_id);
        match bucket {
            Ok(bucket) => Ok(bucket),
            Err(e) => {
                warn!("{:?}", e);
                let code = e.status().unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                if code == StatusCode::NOT_FOUND {
                    Err(DatastoreError::NoSuchBucket(bucket_id.into()))
                } else {
                    Err(DatastoreError::InternalError(format!(
                        "Unexpected error fetching bucket {bucket_id}: {e}"
                    )))
                }
            }
        }
    }
    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        AwClient::get_events(self, bucket_id, start, end, limit).map_err(|e| e.to_string())
    }
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        AwClient::insert_events(self, bucket_id, events).map_err(|e| e.to_string())
    }
    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        AwClient::get_event_count(self, bucket_id, None, None).map_err(|e| e.to_string())
    }
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        AwClient::create_bucket(self, bucket)
            .map_err(|e| DatastoreError::InternalError(e.to_string()))?;
        Ok(())
    }
    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        AwClient::heartbeat(self, bucket_id, &event, duration).map_err(|e| format!("{e:?}"))
    }
    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String> {
        for event_id in event_ids {
            AwClient::delete_event(self, bucket_id, event_id).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "cli"))]
mod tests {
    use super::AccessMethod;
    use aw_datastore::Datastore;
    use aw_models::{Bucket, Event};
    use chrono::{Duration, Utc};

    /// A full sync folder: the staging database cannot commit. The push must
    /// fail instead of reporting the events as sent.
    #[test]
    fn insert_events_returns_a_failed_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        let path = path.to_str().unwrap().to_owned();
        let ds = Datastore::new(path.clone(), false);
        let bucket: Bucket = serde_json::from_value(serde_json::json!({
            "id": "bucket-0", "type": "test", "hostname": "device-0", "client": "test"
        }))
        .unwrap();
        AccessMethod::create_bucket(&ds, &bucket).unwrap();
        ds.close();

        // Every insert succeeds, but its deferred foreign key fails at COMMIT.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER reject_commit AFTER INSERT ON events
             BEGIN INSERT INTO child VALUES (1); END;",
        )
        .unwrap();
        drop(conn);

        let ds = Datastore::new(path, false);
        let start = Utc::now() - Duration::days(1);
        // More than one batch (100 events): the batch commits on its own.
        let events: Vec<Event> = (0..150)
            .map(|i| {
                Event::new(
                    start + Duration::seconds(i),
                    Duration::seconds(1),
                    Default::default(),
                )
            })
            .collect();
        let result = AccessMethod::insert_events(&ds, "bucket-0", events);
        assert!(result.is_err(), "a failed commit was reported as success");
        assert_eq!(AccessMethod::get_event_count(&ds, "bucket-0").unwrap(), 0);
        ds.close();
    }
}
