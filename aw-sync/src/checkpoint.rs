//! A failed pass must resume from its original cursor, even when some newer
//! pages have committed. Keep state on the destination, never in a peer folder.
use std::cell::Cell;
use std::collections::HashMap;

use aw_datastore::DatastoreError;
use aw_models::{Bucket, Event};
use chrono::{DateTime, Utc};
use log::warn;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::accessmethod::AccessMethod;

pub(crate) const INSTANCE_KEY: &str = "$aw.sync.instance";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Checkpoint {
    version: u8,
    source_id: String,
    source_created: Option<DateTime<Utc>>,
    destination_created: Option<DateTime<Utc>>,
    destination_instance: Option<String>,
    pub resume: Option<DateTime<Utc>>,
    pub initial_import: bool,
}

pub(crate) fn key(destination: &Bucket) -> String {
    // Fixed-size API key, independent of bucket ID length or path characters.
    let digest: String = Sha256::digest(destination.id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("aw-sync.resume.{digest}")
}

impl Checkpoint {
    pub fn new(
        source: &Bucket,
        destination: &Bucket,
        resume: Option<DateTime<Utc>>,
        initial_import: bool,
    ) -> Self {
        Self {
            version: 1,
            source_id: source.id.clone(),
            source_created: source.created,
            destination_created: destination.created,
            destination_instance: destination
                .data
                .get(INSTANCE_KEY)
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            resume,
            initial_import,
        }
    }

    pub fn load(
        destination: &dyn AccessMethod,
        key: &str,
        source: &Bucket,
        bucket: &Bucket,
    ) -> Result<Option<Self>, String> {
        let value = destination.get_sync_state(key)?;
        if value.is_null() {
            return Ok(None);
        }
        // A value this build cannot read (written by a newer aw-sync, edited by hand or
        // damaged) must not stop the bucket for good: the pass starts from the destination's
        // newest event instead, and overwrites it on its first write.
        let state: Self = match serde_json::from_value(value) {
            Ok(state) => state,
            Err(e) => {
                warn!("Ignoring unreadable sync checkpoint {key}: {e}");
                return Ok(None);
            }
        };
        if state.version != 1 {
            warn!(
                "Ignoring sync checkpoint {key} of unsupported version {}",
                state.version
            );
            return Ok(None);
        }
        // A re-created source or destination bucket starts a new import.
        if state.source_id != source.id
            || state.source_created != source.created
            || state.destination_created != bucket.created
            || state.destination_instance.as_deref()
                != bucket.data.get(INSTANCE_KEY).and_then(|v| v.as_str())
        {
            return Ok(None);
        }
        Ok(Some(state))
    }
}

/// The destination of one pass. Saves the checkpoint right before the first event write, so that a
/// pass that finds nothing to do leaves the destination untouched. The destination can be a file in
/// a shared folder, which would be transferred again after every pass otherwise.
#[derive(Debug)]
pub(crate) struct CheckpointedDestination<'a> {
    inner: &'a dyn AccessMethod,
    key: String,
    state: serde_json::Value,
    saved: Cell<bool>,
}

impl<'a> CheckpointedDestination<'a> {
    /// `saved`: `state` was loaded from the destination, where a failed pass left it.
    pub fn new(
        inner: &'a dyn AccessMethod,
        key: String,
        state: &Checkpoint,
        saved: bool,
    ) -> Result<Self, String> {
        Ok(Self {
            inner,
            key,
            state: serde_json::to_value(state).map_err(|e| e.to_string())?,
            saved: Cell::new(saved),
        })
    }

    fn save(&self) -> Result<(), String> {
        if !self.saved.get() {
            self.inner.set_sync_state(&self.key, &self.state)?;
            self.saved.set(true);
        }
        Ok(())
    }

    /// The pass is complete, the next one can start from the destination's newest event.
    pub fn clear(&self) -> Result<(), String> {
        if self.saved.get() {
            self.inner
                .set_sync_state(&self.key, &serde_json::Value::Null)?;
            self.saved.set(false);
        }
        Ok(())
    }
}

impl AccessMethod for CheckpointedDestination<'_> {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        self.inner.get_buckets()
    }
    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        self.inner.get_bucket(bucket_id)
    }
    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        self.inner.create_bucket(bucket)
    }
    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        self.inner.get_events(bucket_id, start, end, limit)
    }
    fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
        self.inner.get_event(bucket_id, event_id)
    }
    fn get_events_unclipped(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        self.inner
            .get_events_unclipped(bucket_id, start, end, limit)
    }
    fn get_sync_state(&self, key: &str) -> Result<serde_json::Value, String> {
        self.inner.get_sync_state(key)
    }
    fn set_sync_state(&self, key: &str, value: &serde_json::Value) -> Result<(), String> {
        self.inner.set_sync_state(key, value)
    }
    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
        self.save()?;
        self.inner.insert_events(bucket_id, events)
    }
    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        self.inner.get_event_count(bucket_id)
    }
    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        self.save()?;
        self.inner.heartbeat(bucket_id, event, duration)
    }
    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String> {
        self.save()?;
        self.inner.delete_events_by_id(bucket_id, event_ids)
    }
}
