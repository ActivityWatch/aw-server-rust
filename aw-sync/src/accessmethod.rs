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
    /// Compatibility fallback for existing wrappers without an ID endpoint.
    /// Unbounded reads are not clipped; built-in transports override this to
    /// fetch one row without loading the bucket.
    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        self.get_events(bucket_id, None, None, None)?
            .into_iter()
            .find(|event| event.id == Some(event_id))
            .ok_or_else(|| format!("Event {event_id} disappeared from bucket '{bucket_id}'"))
    }

    /// Select overlapping events without using query-clipped rows as identities.
    /// HTTP has no bulk unclipped endpoint: recover only rows touching a bound.
    /// Python floors start bounds and ceils end bounds to milliseconds, so use
    /// inequalities rather than equality with the requested boundary.
    fn get_events_unclipped(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        self.get_events(bucket_id, start, end, limit)?
            .into_iter()
            .map(|event| {
                if start.is_some_and(|start| event.timestamp <= start)
                    || end.is_some_and(|end| event.timestamp + event.duration >= end)
                {
                    let id = event
                        .id
                        .ok_or("Cannot recover a clipped event without an ID")?;
                    self.get_event(bucket_id, id)
                } else {
                    Ok(event)
                }
            })
            .collect()
    }

    /// Destination-owned retry state. Success must mean the value is durable
    /// before subsequent event writes. Wrappers used as destinations must forward
    /// both methods; unsupported storage must fail before advancing the cursor.
    fn get_sync_state(&self, _key: &str) -> Result<serde_json::Value, String> {
        Err("Destination does not support durable sync checkpoints".into())
    }
    fn set_sync_state(&self, _key: &str, _value: &serde_json::Value) -> Result<(), String> {
        Err("Destination does not support durable sync checkpoints".into())
    }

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
    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        Datastore::get_event(self, bucket_id, event_id).map_err(|e| format!("{e:?}"))
    }
    fn get_events_unclipped(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        Datastore::get_events_unclipped(self, bucket_id, start, end, limit)
            .map_err(|e| format!("{e:?}"))
    }
    fn get_sync_state(&self, key: &str) -> Result<serde_json::Value, String> {
        match self.get_key_value(&format!("settings.{key}")) {
            Ok(value) => serde_json::from_str(&value).map_err(|e| e.to_string()),
            Err(DatastoreError::NoSuchKey(_)) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("{e:?}")),
        }
    }
    fn set_sync_state(&self, key: &str, value: &serde_json::Value) -> Result<(), String> {
        self.set_key_value_and_commit(&format!("settings.{key}"), &value.to_string())
            .map_err(|e| format!("{e:?}"))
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
    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        AwClient::get_event(self, bucket_id, event_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Event {event_id} disappeared from bucket '{bucket_id}'"))
    }
    fn get_sync_state(&self, key: &str) -> Result<serde_json::Value, String> {
        self.get_setting(key).map_err(|e| e.to_string())
    }
    fn set_sync_state(&self, key: &str, value: &serde_json::Value) -> Result<(), String> {
        self.set_setting(key, value).map_err(|e| e.to_string())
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
