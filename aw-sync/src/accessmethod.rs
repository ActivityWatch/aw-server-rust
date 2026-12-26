use std::collections::HashMap;

use aw_client_rust::blocking::AwClient;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;

use aw_datastore::{Datastore, DatastoreError, PrivacyFilterEngine};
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

    /// Fetch a stored event by id to verify that a range-query result was not
    /// clipped. Unknown backends fail closed before destructive reconciliation.
    fn get_stored_event(&self, _bucket_id: &str, _event_id: i64) -> Result<Option<Event>, String> {
        Ok(None)
    }

    /// Like `get_events` but returns events with their original stored timestamps, without
    /// clipping them to the query window. Backends that cannot avoid clipping should
    /// override this with an explicit unclipped query path (see the AwClient impl);
    /// delegating to `get_events` is only correct for backends that never clip.
    fn get_events_unclipped(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        self.get_events(bucket_id, start, end, limit)
    }

    /// Fetch up to `limit` events with source rowid > `since_rowid`, ordered ASC by rowid.
    /// Returns `None` when the backend does not support rowid queries (e.g. AwClient over HTTP).
    /// On success returns `(events, max_scanned_rowid)` — the max rowid includes rows whose
    /// data was corrupt, so callers should use it as the next cursor even when `events` is short.
    fn get_events_since_rowid(
        &self,
        _bucket_id: &str,
        _since_rowid: i64,
        _limit: Option<u64>,
    ) -> Option<Result<(Vec<Event>, i64), String>> {
        None
    }

    /// Return the highest rowid currently stored for `bucket_id`, or 0 for an empty bucket.
    /// Returns `None` when the backend does not support rowid queries.
    fn get_max_event_rowid(&self, _bucket_id: &str) -> Option<Result<i64, String>> {
        None
    }

    /// Rules applied on insert, for comparing source rows with stored copies.
    /// A failed lookup must abort the pull, not assume unfiltered storage.
    fn pull_privacy_filter(&self) -> Result<Option<PrivacyFilterEngine>, String> {
        Ok(None)
    }

    /// Whether this destination can durably acknowledge cursor progress.
    /// HTTP implementations probe the flush endpoint before any pull writes.
    fn supports_durable_cursors(&self) -> Result<bool, String> {
        Ok(true)
    }

    /// Finish the current batch before recording progress. This alone
    /// cannot detect a previous automatic commit that failed. Backends
    /// supporting durable cursors must also acknowledge each sync write
    /// only after its own transaction commits.
    fn flush(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Every method here returns a `Result`, so a datastore failure must be reported
/// through it rather than unwrapped.
///
/// These used to `unwrap()`, which on Android turns any datastore error (a
/// dead worker thread, a locked or corrupt database, a disappearing sync file)
/// into a panic that unwinds out of the JNI `extern "C"` frame and aborts the
/// whole app — see ActivityWatch/aw-android#220.
impl AccessMethod for Datastore {
    fn pull_privacy_filter(&self) -> Result<Option<PrivacyFilterEngine>, String> {
        match self.get_key_value("settings.privacy_filters") {
            Ok(raw) => PrivacyFilterEngine::from_json(&raw).map(Some),
            Err(DatastoreError::NoSuchKey(_)) => Ok(None),
            Err(e) => Err(format!("Cannot read destination privacy filters: {e:?}")),
        }
    }

    fn get_stored_event(&self, bucket_id: &str, event_id: i64) -> Result<Option<Event>, String> {
        match Datastore::get_event(self, bucket_id, event_id) {
            Ok(event) => Ok(Some(event)),
            // A missing event is `None` per the trait contract, not an error:
            // callers reconcile against possibly-deleted rows and must skip
            // instead of aborting the whole bucket pull.
            Err(DatastoreError::NoSuchEvent(..)) => Ok(None),
            Err(e) => Err(format!("{e:?}")),
        }
    }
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

    fn get_events_since_rowid(
        &self,
        bucket_id: &str,
        since_rowid: i64,
        limit: Option<u64>,
    ) -> Option<Result<(Vec<Event>, i64), String>> {
        Some(
            Datastore::get_events_since_rowid(self, bucket_id, since_rowid, limit)
                .map_err(|e| format!("{e:?}")),
        )
    }

    fn get_max_event_rowid(&self, bucket_id: &str) -> Option<Result<i64, String>> {
        Some(Datastore::get_max_event_rowid(self, bucket_id).map_err(|e| format!("{e:?}")))
    }

    fn flush(&self) -> Result<(), String> {
        self.force_commit().map_err(|e| format!("{e:?}"))
    }
}

impl AccessMethod for AwClient {
    fn pull_privacy_filter(&self) -> Result<Option<PrivacyFilterEngine>, String> {
        // aw-server-rust returns JSON null for an unset setting.
        let rules = self
            .get_setting("privacy_filters")
            .map_err(|e| e.to_string())?;
        if rules.is_null() {
            Ok(None)
        } else {
            PrivacyFilterEngine::from_json(&rules.to_string()).map(Some)
        }
    }

    fn get_stored_event(&self, bucket_id: &str, event_id: i64) -> Result<Option<Event>, String> {
        AwClient::get_event(self, bucket_id, event_id).map_err(|e| e.to_string())
    }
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
    /// The HTTP endpoint clips server-side via the datastore's get_events, so
    /// the trait default (delegate to get_events) is NOT unclipped. Pass the
    /// explicit `unclipped=true` parameter; servers older than it return
    /// clipped events, degrading dedup fidelity but never crashing.
    fn get_events_unclipped(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        AwClient::get_events_unclipped(self, bucket_id, start, end, limit)
            .map_err(|e| e.to_string())
    }
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        AwClient::insert_events_with_commit(self, bucket_id, events, true)
            .map_err(|e| e.to_string())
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
        AwClient::heartbeat_with_commit(self, bucket_id, &event, duration, true)
            .map_err(|e| format!("{e:?}"))
    }
    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String> {
        for event_id in event_ids {
            AwClient::delete_event_with_commit(self, bucket_id, event_id, true)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn supports_durable_cursors(&self) -> Result<bool, String> {
        match AwClient::flush(self) {
            Ok(()) => Ok(true),
            // Older Rust servers and aw-server-python have no flush route.
            // Keep their timestamp path; do not assume an HTTP ack is durable.
            Err(e)
                if matches!(
                    e.status(),
                    Some(StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED)
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    fn flush(&self) -> Result<(), String> {
        AwClient::flush(self).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    #[cfg(feature = "cli")]
    #[test]
    fn sync_write_reports_its_own_failed_commit_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db").to_string_lossy().into_owned();
        let ds = Datastore::new(path.clone(), false);
        ds.create_bucket(
            &serde_json::from_value(serde_json::json!({
                "id": "test", "client": "test", "type": "test", "hostname": "test"
            }))
            .unwrap(),
        )
        .unwrap();
        ds.close();
        // The bundled SQLite enforces foreign keys. A deferred constraint
        // makes INSERT/DELETE succeed and only COMMIT fail, without I/O races.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE commit_fault (
                 id INTEGER REFERENCES buckets(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_insert AFTER INSERT ON events
             WHEN EXISTS(SELECT 1 FROM key_value WHERE key='fail')
             BEGIN INSERT INTO commit_fault VALUES(-1); END;
             CREATE TRIGGER fail_delete AFTER DELETE ON events
             WHEN EXISTS(SELECT 1 FROM key_value WHERE key='fail')
             BEGIN INSERT INTO commit_fault VALUES(-1); END;",
            )
            .unwrap();
        let ds = Datastore::new(path, false);
        // Exceed the auto-commit threshold. A separate ForceCommit would
        // succeed in the *next* transaction after these rows were lost.
        let insert = || AccessMethod::insert_events(&ds, "test", vec![Event::default(); 101]);
        ds.set_key_value_and_commit("fail", "1").unwrap();
        let error = insert().unwrap_err();
        assert!(error.contains("Failed to commit"), "{error}");
        ds.force_commit().unwrap();
        assert_eq!(ds.get_event_count("test", None, None).unwrap(), 0);
        ds.delete_key_value("fail").unwrap();
        insert().unwrap();
        assert_eq!(ds.get_event_count("test", None, None).unwrap(), 101);

        let id = ds.get_events("test", None, None, Some(1)).unwrap()[0]
            .id
            .unwrap();
        let delete = || AccessMethod::delete_events_by_id(&ds, "test", vec![id]);
        ds.set_key_value_and_commit("fail", "1").unwrap();
        let error = delete().unwrap_err();
        assert!(error.contains("Failed to commit"), "{error}");
        ds.force_commit().unwrap();
        assert!(ds.get_event("test", id).is_ok());
        ds.delete_key_value("fail").unwrap();
        delete().unwrap();
        assert_eq!(ds.get_event_count("test", None, None).unwrap(), 100);
        ds.close();
    }

    #[test]
    fn http_durable_cursor_support_requires_a_successful_flush() {
        for (status, expected) in [
            (204, Some(true)),
            (404, Some(false)),
            (405, Some(false)),
            (500, None),
            (401, None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut buf = [0; 1024];
                    let n = stream.read(&mut buf).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                assert!(request.starts_with(b"POST /api/0/flush "));
                write!(
                    stream,
                    "HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            });
            let client = AwClient::new("127.0.0.1", port, "cursor-support-test").unwrap();
            let result = AccessMethod::supports_durable_cursors(&client);
            assert_eq!(result.ok(), expected, "HTTP status {status}");
            server.join().unwrap();
        }
    }
}

#[cfg(all(test, feature = "cli"))]
mod master_tests {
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
