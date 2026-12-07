//! A failed pass must resume from its original cursor, even when some newer
//! pages have committed. Keep state on the destination, never in a peer folder.
use aw_models::Bucket;
use chrono::{DateTime, Utc};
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
    format!(
        "aw-sync.resume.{:x}",
        Sha256::digest(destination.id.as_bytes())
    )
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
        let state: Self =
            serde_json::from_value(value).map_err(|e| format!("Invalid sync checkpoint: {e}"))?;
        if state.version != 1 {
            return Err(format!(
                "Unsupported sync checkpoint version {}",
                state.version
            ));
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

    pub fn save(&self, destination: &dyn AccessMethod, key: &str) -> Result<(), String> {
        destination.set_sync_state(key, &serde_json::to_value(self).map_err(|e| e.to_string())?)
    }
}
