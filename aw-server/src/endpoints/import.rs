use rocket::form::error::ErrorKind;
use rocket::form::{Errors, Form};
use rocket::http::Status;
use rocket::serde::json::Json;
use rocket::State;

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::Duration;

use aw_models::{BucketsExport, Event};

use aw_datastore::{validate_event_times, Datastore, DatastoreError};

use crate::endpoints::util::ApiJson;
use crate::endpoints::{HttpErrorJson, ServerState};

/// An unstorable event in the export is the client's fault (400); anything
/// else is a datastore failure (500).
fn error_status(e: &DatastoreError) -> Status {
    match e {
        DatastoreError::InvalidEvent(_) => Status::BadRequest,
        _ => Status::InternalServerError,
    }
}

/// Computes a dedup identity tuple for an event.
///
/// Uses canonical JSON serialization (sorted keys via `BTreeMap`) so that
/// events with identical key-value pairs but different insertion order
/// (e.g., from different clients) are correctly identified as duplicates.
fn event_identity(
    event: &Event,
) -> Result<(chrono::DateTime<chrono::Utc>, i64, String), HttpErrorJson> {
    let duration_ns = event.duration.num_nanoseconds().ok_or_else(|| {
        HttpErrorJson::new(
            Status::InternalServerError,
            "Failed to encode event duration for dedup".to_string(),
        )
    })?;
    // Sort keys before serializing for canonical, order-independent dedup.
    // This prevents missed duplicates when events from different clients
    // serialize the same data with different key orderings.
    let sorted: BTreeMap<_, _> = event.data.iter().collect();
    let data_json = serde_json::to_string(&sorted).map_err(|e| {
        HttpErrorJson::new(
            Status::InternalServerError,
            format!("Failed to encode event data for dedup: {e}"),
        )
    })?;
    Ok((event.timestamp, duration_ns, data_json))
}

fn import(datastore: &Datastore, import: BucketsExport) -> Result<(), HttpErrorJson> {
    for (_bucketname, mut bucket) in import.buckets {
        // Event ids are unique across all buckets in the datastore, and events are inserted
        // with INSERT OR REPLACE. An exported id (e.g. from another server) could therefore
        // overwrite an unrelated event, so imported events get new ids, except when merging into
        // an existing bucket, where an id may match that bucket's own event (see below).
        //
        // Save only the original ids (16 bytes/event) and strip them in place, then move
        // `bucket` and `events` into the datastore worker without cloning. If the bucket
        // already exists, the worker returns the untouched inputs and we restore the ids
        // for the merge path.
        let mut events = bucket
            .events
            .take()
            .map(|e| e.take_inner())
            .unwrap_or_default();
        // An event with a negative duration is not a valid time span and corrupts
        // totals (#602, #239). POST /events refuses it, but refusing a whole backup
        // over one such event would leave the user with nothing, so leave it out.
        // This has to happen before the ids are saved, which are matched by position.
        let before = events.len();
        events.retain(|event| event.duration >= Duration::zero());
        let skipped = before - events.len();
        if skipped > 0 {
            // Debug-format the client-supplied ID so it cannot inject newlines.
            warn!(
                "Import left out {skipped} event(s) with a negative duration in bucket {:?}",
                bucket.id
            );
        }
        let original_ids: Vec<Option<i64>> = events.iter().map(|e| e.id).collect();
        for event in &mut events {
            event.id = None;
        }
        match datastore.create_bucket_with_events(bucket, events) {
            Ok(None) => (),
            Ok(Some((bucket, mut events_vec))) => {
                // Bucket already exists — merge events, skipping duplicates
                info!("Bucket '{}' already exists, merging events", bucket.id);
                for (event, id) in events_vec.iter_mut().zip(original_ids) {
                    event.id = id;
                }
                if !events_vec.is_empty() {
                    // Stored events went through the privacy filter, so compare the
                    // *filtered* form of each incoming event (a redacted title never
                    // matches its raw source). The raw event is what gets inserted: the
                    // datastore filters it once on insert, so rules are never applied twice.
                    // Events the filter would drop leave here, so a bad time on one can't
                    // fail the import; the kept ones are checked before any arithmetic.
                    let filtered =
                        datastore
                            .filter_events(&bucket.id, &events_vec)
                            .map_err(|e| {
                                HttpErrorJson::new(
                                    Status::InternalServerError,
                                    format!(
                                        "Failed to preview privacy filter for '{}': {e:?}",
                                        bucket.id
                                    ),
                                )
                            })?;
                    let (events_vec, filtered): (Vec<_>, Vec<_>) = events_vec
                        .into_iter()
                        .zip(filtered)
                        .filter_map(|(event, filtered)| filtered.map(|f| (event, f)))
                        .unzip();
                    if events_vec.is_empty() {
                        continue;
                    }
                    validate_event_times(&events_vec).map_err(|e| {
                        HttpErrorJson::new(
                            error_status(&e),
                            format!("Failed to merge events into '{}': {e:?}", bucket.id),
                        )
                    })?;

                    // Determine time range of events to import
                    let start = events_vec.iter().map(|e| e.timestamp).min().unwrap();
                    let end = events_vec
                        .iter()
                        .map(|e| e.calculate_endtime())
                        .max()
                        .unwrap();

                    // Fetch existing events in that range to detect duplicates.
                    // Events without an explicit ID would otherwise be inserted as new rows
                    // via AUTOINCREMENT, silently creating duplicates on re-import.
                    //
                    // **Memory note**: This loads all events in the import time range into
                    // memory for O(1) dedup lookups. Typical Android re-imports involve a
                    // few thousand events (~1-2 MB), which is well within server bounds.
                    // Pathological cases (years of data) could be mitigated with pagination
                    // or a bloom filter if OOM issues arise in practice.
                    let existing = datastore
                        .get_events_unclipped(&bucket.id, Some(start), Some(end), None)
                        .map_err(|e| {
                            HttpErrorJson::new(
                                Status::InternalServerError,
                                format!(
                                    "Failed to fetch existing events for dedup in '{}': {e:?}",
                                    bucket.id
                                ),
                            )
                        })?;

                    let existing_identities: HashSet<_> = existing
                        .iter()
                        .map(event_identity)
                        .collect::<Result<_, _>>()?;

                    // An exported id is only kept if it names an event of this bucket with the
                    // same start time: re-importing an updated export (e.g. a heartbeat-extended
                    // duration) then replaces that event instead of adding an overlapping copy.
                    // An older/shorter export must not clobber a longer local event.
                    let existing_by_id: HashMap<i64, &Event> = existing
                        .iter()
                        .filter_map(|e| e.id.map(|id| (id, e)))
                        .collect();

                    // Filter out events already present (matched by timestamp, duration, data).
                    // Stored rows may predate a privacy rule (raw/unredacted) or postdate it
                    // (redacted), so match each incoming event against both its raw and its
                    // filtered form. Comparing only the filtered form would make a rule enabled
                    // after storage append copies of rows the raw comparison used to skip.
                    let mut new_events = Vec::new();
                    for (mut event, filtered) in events_vec.into_iter().zip(filtered) {
                        let raw_identity = event_identity(&event)?;
                        let filtered_identity = event_identity(&filtered)?;
                        if existing_identities.contains(&raw_identity)
                            || existing_identities.contains(&filtered_identity)
                        {
                            continue;
                        }
                        if let Some(id) = event.id {
                            match existing_by_id.get(&id) {
                                Some(existing_event)
                                    if existing_event.timestamp == event.timestamp =>
                                {
                                    // Stale backup of the same activity: keep the
                                    // longer local event. A data change at the same
                                    // id+start is a correction and must replace,
                                    // even if duration shrank. Compare both forms:
                                    // a stored row that predates the rule is raw,
                                    // so the filtered incoming data would not match.
                                    if event.duration < existing_event.duration
                                        && (filtered.data == existing_event.data
                                            || event.data == existing_event.data)
                                    {
                                        continue;
                                    }
                                }
                                _ => event.id = None,
                            }
                        }
                        new_events.push(event);
                    }

                    if !new_events.is_empty() {
                        if let Err(e) = datastore.insert_events(&bucket.id, &new_events) {
                            let err_msg = format!(
                                "Failed to merge events into existing bucket '{}': {e:?}",
                                bucket.id
                            );
                            warn!("{}", err_msg);
                            return Err(HttpErrorJson::new(error_status(&e), err_msg));
                        }
                    }
                }
            }
            Err(e) => {
                let err_msg = format!("Failed to import bucket: {e:?}");
                warn!("{}", err_msg);
                return Err(HttpErrorJson::new(error_status(&e), err_msg));
            }
        }
    }
    Ok(())
}

#[post("/", data = "<json_data>", format = "application/json")]
pub fn bucket_import_json(
    state: &State<ServerState>,
    json_data: ApiJson<BucketsExport>,
) -> Result<(), HttpErrorJson> {
    let result = import(&state.datastore, json_data.into_inner());
    // Clear even on failure: a multi-bucket import can write earlier buckets
    // and then fail on a later one, leaving those writes cached-over.
    state.bucket_list_changed();
    result
}

#[derive(FromForm)]
pub struct ImportForm {
    // FIXME: In the web-ui the name of this field is buckets.json, but "." is not allowed in field
    // names in Rocket and just simply "buckets" seems to work apparently but not sure why.
    // FIXME: In aw-server python it will import all fields rather just the one named
    // "buckets.json", that should probably be done here as well.
    #[field(name = "buckets")]
    import: Json<BucketsExport>,
}

#[post("/", data = "<form>", format = "multipart/form-data")]
pub fn bucket_import_form(
    state: &State<ServerState>,
    form: Result<Form<ImportForm>, Errors<'_>>,
) -> Result<(), HttpErrorJson> {
    // Without this the web UI can only show "Unprocessable Entity".
    let form = form.map_err(|errors| {
        let reasons: Vec<String> = errors
            .iter()
            .map(|e| match &e.name {
                Some(name) => format!("{name}: {}", e.kind),
                None => e.kind.to_string(),
            })
            .collect();
        // `Json` reports a parse error as `Custom`. Anything else, such as a
        // missing field, is about the request and not about the file.
        let is_parse_error = errors
            .iter()
            .any(|e| matches!(e.kind, ErrorKind::Custom(..)));
        let what = if is_parse_error {
            "This file is not a valid ActivityWatch export"
        } else {
            "Could not read the import form"
        };
        let err_msg = format!("{what}: {}", reasons.join(", "));
        warn!("{}", err_msg);
        HttpErrorJson::new(errors.status(), err_msg)
    })?;
    let result = import(&state.datastore, form.into_inner().import.into_inner());
    // Same partial-import failure mode as the JSON handler above.
    state.bucket_list_changed();
    result
}
