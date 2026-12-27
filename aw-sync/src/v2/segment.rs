//! Segment writer for aw-sync v2.
//!
//! Produces immutable JSONL+zstd segment files. Write pattern:
//!   1. Open a temp file (.{name}.tmp)
//!   2. Write zstd-compressed JSONL (header + events)
//!   3. fsync + atomic rename to the final path
//!   4. Update the manifest
//!
//! An open-tail segment (below the size threshold) is rewritten in-place each
//! daemon pass using the same tmp+rename sequence, so a reader always sees a
//! complete file.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use aw_models::{Bucket, Event};

use super::manifest::{bucket_slug, device_dir, BucketEntry, Manifest, SegmentEntry};

/// Minimum compressed segment size before sealing (1 MiB).
const SEAL_SIZE_BYTES: u64 = 1024 * 1024;

/// Maximum age of an open-tail generation before it is sealed regardless of
/// size, measured from when the generation was first written. Ensures a
/// low-volume bucket doesn't rewrite the same tail forever.
fn seal_max_age() -> chrono::Duration {
    chrono::Duration::days(1)
}

/// (n_events, start_ts, end_ts, sha256_hex, compressed_size)
type SegmentWriteResult = (
    u64,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    String,
    u64,
);

/// Segment header (line 1 of each segment JSONL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentHeader {
    pub v: u32,
    pub device_id: String,
    pub bucket_id: String,
    pub bucket_type: String,
    pub bucket_client: String,
    pub bucket_hostname: String,
    pub bucket_created: Option<DateTime<Utc>>,
    pub generation: u64,
    pub written_at: DateTime<Utc>,
    /// `null` for append-only; `{from, to}` for a range-replace segment.
    pub replaces: Option<ReplaceRange>,
}

/// Range-replace marker — reserved for future use; writer always emits null.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ReplaceRange {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

/// Wire event format matching the aw-core REST API response.
#[derive(Debug, Serialize)]
struct WireEvent<'a> {
    id: Option<i64>,
    timestamp: String,
    duration: f64,
    data: &'a serde_json::Map<String, serde_json::Value>,
}

/// Writes v2 segment files for a single bucket.
pub struct SegmentWriter {
    device_id: String,
    bucket_id: String,
    sync_dir: PathBuf,
    generation: u64,
    slug: String,
}

impl SegmentWriter {
    /// Load or initialize the writer for a bucket, restoring the generation
    /// counter from the existing manifest if present.
    pub fn new(sync_dir: &Path, device_id: &str, bucket_id: &str) -> Result<Self, String> {
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());
        let manifest = Manifest::load_or_default(sync_dir, device_id, &hostname)?;
        let manifest_gen = manifest
            .buckets
            .get(bucket_id)
            .map(|e| e.latest_generation)
            .unwrap_or(0);
        let slug = bucket_slug(bucket_id);
        let disk_gen = highest_disk_generation_in(&device_dir(sync_dir, device_id), &slug)?;
        let generation = manifest_gen.max(disk_gen);
        Ok(SegmentWriter {
            device_id: device_id.to_string(),
            bucket_id: bucket_id.to_string(),
            sync_dir: sync_dir.to_path_buf(),
            generation,
            slug,
        })
    }

    /// Write events to a segment and update the manifest.
    ///
    /// If the previous generation's segment is unsealed (< SEAL_SIZE_BYTES
    /// and younger than `SEAL_MAX_AGE`), it is rewritten under the same
    /// generation number — merged with whatever events that segment already
    /// held, so a caller passing only newly-available events never drops the
    /// existing tail. Otherwise a new generation is started.
    ///
    /// Returns the generation number written.
    pub fn write_events(&mut self, bucket: &Bucket, events: &[Event]) -> Result<u64, String> {
        if events.is_empty() {
            return Ok(self.generation);
        }

        let device_dir = device_dir(&self.sync_dir, &self.device_id);
        fs::create_dir_all(&device_dir).map_err(|e| format!("create device dir: {e}"))?;

        // Load once; reused both for the seal decision and the final update.
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());
        let mut manifest = Manifest::load_or_default(&self.sync_dir, &self.device_id, &hostname)?;

        // Sync generation with both the reloaded manifest and existing segment
        // files on disk so a missing/stale manifest or a second writer never
        // rewinds onto an already-sealed generation.
        let manifest_gen = manifest
            .buckets
            .get(&self.bucket_id)
            .map(|e| e.latest_generation)
            .unwrap_or(0);
        let disk_gens = disk_generations_in(&device_dir, &self.slug)?;
        let disk_gen = disk_gens.last().copied().unwrap_or(0);
        self.generation = self.generation.max(manifest_gen).max(disk_gen);

        // Determine whether to seal the previous segment and start a new one.
        // Age of an existing tail that no manifest entry vouches for, taken
        // from the file's mtime before the rewrite changes it.
        let mut recovered_first_written_at: Option<DateTime<Utc>> = None;
        let mut tail_is_open = false;
        let mut should_start_new = if self.generation == 0 {
            true // First ever segment
        } else {
            let prev_path = self.segment_path(self.generation);
            if prev_path.exists() {
                let size = fs::metadata(&prev_path).map(|m| m.len()).unwrap_or(0);
                // Age is measured from when this generation was first written
                // to disk, not from its oldest event timestamp — otherwise
                // importing events that are already older than SEAL_MAX_AGE
                // (e.g. a historical backfill) would seal on every single
                // pass instead of accumulating in the open tail.
                let prev_entry = manifest
                    .buckets
                    .get(&self.bucket_id)
                    .and_then(|e| e.segments.iter().find(|s| s.generation == self.generation));
                let already_sealed = prev_entry.map(|s| s.sealed).unwrap_or(false);
                let first_written_at = prev_entry.and_then(|s| s.first_written_at).or_else(|| {
                    // Lost/stale manifest: fall back to the file's mtime
                    // so an expired tail is not granted a fresh day.
                    fs::metadata(&prev_path)
                        .and_then(|m| m.modified())
                        .ok()
                        .map(DateTime::<Utc>::from)
                });
                if prev_entry.and_then(|s| s.first_written_at).is_none() {
                    recovered_first_written_at = first_written_at;
                }
                let too_old = first_written_at
                    .map(|created| Utc::now() - created >= seal_max_age())
                    .unwrap_or(false);
                tail_is_open = !already_sealed && size < SEAL_SIZE_BYTES;
                already_sealed || size >= SEAL_SIZE_BYTES || too_old
            } else {
                true
            }
        };

        // When rewriting the open tail, merge with whatever it already holds
        // so a caller passing only the events new since the last pass can't
        // make earlier events vanish from the sync folder. If the tail can't
        // be decoded, start a new generation instead of failing every pass
        // (#954); the corrupt file is moved aside once the new generation and
        // manifest are durable. A tail that expired is checked too,
        // or its old event count would be sealed over bytes that don't decode.
        let mut corrupt_tail: Option<u64> = None;
        let mut existing_tail = Vec::new();
        if tail_is_open {
            match Self::read_segment_events(&self.segment_path(self.generation)) {
                Ok(existing) => existing_tail = existing,
                Err(SegmentReadError::Corrupt(e)) => {
                    log::warn!(
                        "open-tail segment {} is undecodable ({e}); starting a new generation",
                        self.segment_path(self.generation).display()
                    );
                    corrupt_tail = Some(self.generation);
                    should_start_new = true;
                }
                Err(SegmentReadError::Io(e)) => return Err(e),
            }
        }

        let write_gen = if should_start_new && self.generation > 0 {
            self.generation + 1
        } else if should_start_new {
            1
        } else {
            self.generation
        };

        // Seal previous generation if we're moving forward
        let prev_sealed = should_start_new && self.generation > 0;

        let merged_events;
        let events_to_write: &[Event] = if !should_start_new {
            merged_events = merge_events(existing_tail, events);
            &merged_events
        } else {
            events
        };

        // Write the segment
        let (n_events, start_ts, end_ts, sha256_hex, compressed_size) =
            self.write_segment_file(bucket, events_to_write, write_gen)?;

        let sealed = compressed_size >= SEAL_SIZE_BYTES;

        let slug = self.slug.clone();
        let existing = manifest.buckets.remove(&self.bucket_id);
        let mut segments: Vec<SegmentEntry> = existing
            .as_ref()
            .map(|e| e.segments.clone())
            .unwrap_or_default();

        // Generations that exist on disk but are missing from (or still
        // unsealed in) a lost/stale manifest must be listed again. Otherwise
        // the saved manifest would skip them and a manifest-driven reader
        // would never see that history.
        self.reconcile_disk_segments(&mut segments, &disk_gens, write_gen)?;

        // If sealing the previous generation, mark it sealed in the manifest.
        // Guard: only seal if the file is actually present — if it was
        // externally deleted (NotFound), drop the dangling entry instead of
        // advertising a sealed segment with a stale sha256 that points
        // nowhere. Any other I/O error (permissions, hardware, sharing
        // violation on Windows) must propagate: silently dropping the entry
        // on a transient error would silently lose history.
        if let Some(gen) = corrupt_tail {
            // Never advertise an undecodable segment as sealed.
            segments.retain(|s| s.generation != gen);
        } else if prev_sealed {
            let prev_path = self.segment_path(self.generation);
            match fs::read(&prev_path) {
                Ok(bytes) => {
                    if let Some(s) = segments
                        .iter_mut()
                        .find(|s| s.generation == self.generation)
                    {
                        s.sha256 = super::sha256_hex(&bytes);
                        s.sealed = true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    segments.retain(|s| s.generation != self.generation);
                }
                Err(e) => {
                    return Err(format!("read previous segment for sealing: {e}"));
                }
            }
        }

        // Preserve the generation's original creation time across open-tail
        // rewrites; only a brand-new generation gets a fresh timestamp.
        let first_written_at = segments
            .iter()
            .find(|s| s.generation == write_gen)
            .and_then(|s| s.first_written_at)
            .or(if should_start_new {
                None
            } else {
                recovered_first_written_at
            })
            .unwrap_or_else(Utc::now);

        // Remove any existing entry for this generation (open-tail rewrite)
        segments.retain(|s| s.generation != write_gen);
        segments.push(SegmentEntry {
            generation: write_gen,
            file: self.segment_filename(write_gen),
            n_events,
            start_ts,
            end_ts,
            sha256: sha256_hex,
            sealed,
            first_written_at: Some(first_written_at),
        });
        segments.sort_by_key(|s| s.generation);

        let total_events = segments.iter().map(|s| s.n_events).sum();
        let bucket_entry = BucketEntry {
            slug,
            _type: bucket._type.clone(),
            client: bucket.client.clone(),
            hostname: bucket.hostname.clone(),
            created: bucket.created,
            latest_generation: write_gen,
            total_events,
            segments,
        };
        manifest.upsert_bucket(&self.bucket_id, bucket_entry);
        manifest.written_at = Utc::now();
        manifest.save(&self.sync_dir, &self.device_id)?;

        // Only now that nothing references it, move the corrupt tail aside so
        // it isn't mistaken for a valid segment. If this fails, writes still go
        // on; the next pass finds the file unlisted and lists it as sealed, so
        // a reader reports it (see `reconcile_disk_segments`).
        if let Some(gen) = corrupt_tail {
            let path = self.segment_path(gen);
            let aside = corrupt_aside_path(&path);
            if let Err(e) = fs::rename(&path, &aside) {
                log::warn!("move corrupt segment {} aside: {e}", path.display());
            }
        }

        self.generation = write_gen;
        Ok(write_gen)
    }

    /// Write the compressed JSONL segment file atomically.
    /// Returns (n_events, start_ts, end_ts, sha256_hex, compressed_size).
    fn write_segment_file(
        &self,
        bucket: &Bucket,
        events: &[Event],
        generation: u64,
    ) -> Result<SegmentWriteResult, String> {
        let segment_path = self.segment_path(generation);
        let tmp_path = segment_path
            .parent()
            .unwrap()
            .join(format!(".{}.tmp", self.segment_filename(generation)));

        // Build JSONL in memory, then compress
        let mut jsonl = Vec::new();

        // Line 1: header
        let header = SegmentHeader {
            v: 1,
            device_id: self.device_id.clone(),
            bucket_id: self.bucket_id.clone(),
            bucket_type: bucket._type.clone(),
            bucket_client: bucket.client.clone(),
            bucket_hostname: bucket.hostname.clone(),
            bucket_created: bucket.created,
            generation,
            written_at: Utc::now(),
            replaces: None,
        };
        serde_json::to_writer(&mut jsonl, &header).map_err(|e| format!("serialize header: {e}"))?;
        jsonl.push(b'\n');

        // Lines 2+: events in chronological order. Sort here rather than
        // trusting the caller — the datastore's own retrieval order is
        // newest-first, so passing that straight through would silently
        // violate the segment format's ordering contract.
        let mut sorted_events: Vec<&Event> = events.iter().collect();
        sorted_events.sort_by_key(|e| e.timestamp);

        let mut start_ts: Option<DateTime<Utc>> = None;
        let mut end_ts: Option<DateTime<Utc>> = None;
        let mut n_events: u64 = 0;

        for event in sorted_events {
            let ts_str = event
                .timestamp
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
            let duration_secs =
                event.duration.num_nanoseconds().unwrap_or(0) as f64 / 1_000_000_000.0;
            let wire = WireEvent {
                id: event.id,
                timestamp: ts_str,
                duration: duration_secs,
                data: &event.data,
            };
            serde_json::to_writer(&mut jsonl, &wire)
                .map_err(|e| format!("serialize event: {e}"))?;
            jsonl.push(b'\n');

            if start_ts.is_none() || event.timestamp < start_ts.unwrap() {
                start_ts = Some(event.timestamp);
            }
            let end = event.timestamp + event.duration;
            if end_ts.is_none() || end > end_ts.unwrap() {
                end_ts = Some(end);
            }
            n_events += 1;
        }

        // Compress with zstd
        let compressed =
            zstd::encode_all(jsonl.as_slice(), 0).map_err(|e| format!("zstd compress: {e}"))?;

        let compressed_size = compressed.len() as u64;

        // SHA-256 of compressed bytes
        let sha256_hex = super::sha256_hex(&compressed);

        // Atomic write
        {
            let f = fs::File::create(&tmp_path).map_err(|e| format!("create segment tmp: {e}"))?;
            let mut w = BufWriter::new(&f);
            w.write_all(&compressed)
                .map_err(|e| format!("write segment: {e}"))?;
            w.flush().map_err(|e| format!("flush segment: {e}"))?;
            f.sync_all().map_err(|e| format!("fsync segment: {e}"))?;
        }
        super::manifest::durable_rename(&tmp_path, &segment_path)?;
        super::manifest::fsync_dir(segment_path.parent().unwrap())?;

        Ok((n_events, start_ts, end_ts, sha256_hex, compressed_size))
    }

    /// Read and decode an existing segment's events (skipping the header
    /// line). Returns an empty vec if the segment doesn't exist yet.
    fn read_segment_events(path: &Path) -> Result<Vec<Event>, SegmentReadError> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let compressed =
            fs::read(path).map_err(|e| SegmentReadError::Io(format!("read segment: {e}")))?;
        Self::decode_segment_events(&compressed)
    }

    fn decode_segment_events(compressed: &[u8]) -> Result<Vec<Event>, SegmentReadError> {
        let decompressed = zstd::decode_all(compressed)
            .map_err(|e| SegmentReadError::Corrupt(format!("zstd decompress segment: {e}")))?;
        let text = String::from_utf8(decompressed)
            .map_err(|e| SegmentReadError::Corrupt(format!("segment utf8: {e}")))?;
        text.lines()
            .skip(1) // header
            .filter(|line| !line.is_empty())
            .map(|line| {
                serde_json::from_str::<Event>(line)
                    .map_err(|e| SegmentReadError::Corrupt(format!("parse event line: {e}")))
            })
            .collect()
    }

    /// Rebuild manifest entries for segment files on disk that the manifest
    /// does not list, or lists as unsealed although a later generation exists
    /// (a stale manifest). `skip_gen` is the generation about to be rewritten.
    fn reconcile_disk_segments(
        &self,
        segments: &mut Vec<SegmentEntry>,
        disk_gens: &[u64],
        skip_gen: u64,
    ) -> Result<(), String> {
        // Index once: the common case (complete manifest) must stay O(N), not
        // an N-way scan of `segments` per on-disk generation.
        let sealed_by_gen: std::collections::HashMap<u64, bool> =
            segments.iter().map(|s| (s.generation, s.sealed)).collect();
        for &g in disk_gens {
            if g == skip_gen {
                continue;
            }
            let stale = g < self.generation && sealed_by_gen.get(&g) == Some(&false);
            if sealed_by_gen.contains_key(&g) && !stale {
                continue;
            }
            let known = segments.iter().find(|s| s.generation == g);
            let path = self.segment_path(g);
            let bytes = match fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("read segment to rebuild manifest entry: {e}")),
            };
            // An undecodable file is still listed so a reader sees and reports
            // it instead of silently losing it. The hash is of the real bytes
            // (integrity, not decodability). Counts and time range come from
            // the manifest entry we already had, if any; with none they are
            // 0/None, not something recovered from the corrupt file.
            let (n_events, start_ts, end_ts) = match Self::decode_segment_events(&bytes) {
                Ok(events) => (
                    events.len() as u64,
                    events.iter().map(|e| e.timestamp).min(),
                    events.iter().map(|e| e.timestamp + e.duration).max(),
                ),
                Err(_) => known
                    .map(|s| (s.n_events, s.start_ts, s.end_ts))
                    .unwrap_or((0, None, None)),
            };
            let first_written_at = known.and_then(|s| s.first_written_at).or_else(|| {
                fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .map(DateTime::<Utc>::from)
            });
            let entry = SegmentEntry {
                generation: g,
                file: self.segment_filename(g),
                n_events,
                start_ts,
                end_ts,
                sha256: super::sha256_hex(&bytes),
                sealed: g < self.generation || bytes.len() as u64 >= SEAL_SIZE_BYTES,
                first_written_at,
            };
            segments.retain(|s| s.generation != g);
            segments.push(entry);
        }
        Ok(())
    }

    fn segment_filename(&self, generation: u64) -> String {
        format!("{}.{:08}.jsonl.zst", self.slug, generation)
    }

    fn segment_path(&self, generation: u64) -> PathBuf {
        device_dir(&self.sync_dir, &self.device_id).join(self.segment_filename(generation))
    }
}

/// Scan `dir` for `{slug}.{gen}.jsonl.zst` files and return the highest
/// generation number found, or 0 if none exist (or the directory does not
/// exist yet).
fn highest_disk_generation_in(dir: &Path, slug: &str) -> Result<u64, String> {
    Ok(disk_generations_in(dir, slug)?.last().copied().unwrap_or(0))
}

/// All generation numbers of `{slug}.{gen}.jsonl.zst` files in `dir`,
/// ascending. Empty if there are none or the directory does not exist yet.
fn disk_generations_in(dir: &Path, slug: &str) -> Result<Vec<u64>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read device dir for segments: {e}")),
    };
    let prefix = format!("{slug}.");
    let suffix = ".jsonl.zst";
    let mut gens = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("read device dir entry: {e}"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(rest) = name.strip_prefix(&prefix) {
            if let Some(gen_str) = rest.strip_suffix(suffix) {
                if let Ok(gen_num) = gen_str.parse::<u64>() {
                    gens.push(gen_num);
                }
            }
        }
    }
    gens.sort_unstable();
    Ok(gens)
}

/// Why an existing segment couldn't be read back.
#[derive(Debug)]
enum SegmentReadError {
    /// The file couldn't be read (permissions, hardware, a directory in the
    /// way). Propagated: the file itself may be fine.
    Io(String),
    /// The bytes were read but don't decode as a segment.
    Corrupt(String),
}

/// `<segment>.corrupt`, or `<segment>.corrupt.N` for the first free N, so an
/// earlier quarantined copy is never overwritten.
fn corrupt_aside_path(path: &Path) -> PathBuf {
    // Append to the `OsString` so non-UTF-8 bytes in the path survive.
    let with_suffix = |suffix: &str| {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    let mut candidate = with_suffix(".corrupt");
    let mut n = 1;
    while candidate.exists() {
        candidate = with_suffix(&format!(".corrupt.{n}"));
        n += 1;
    }
    candidate
}

/// Union of `existing` and `new`, deduped by event id (later entries win),
/// events without an id kept as-is, sorted chronologically.
fn merge_events(existing: Vec<Event>, new: &[Event]) -> Vec<Event> {
    let mut by_id: BTreeMap<i64, Event> = BTreeMap::new();
    let mut unkeyed: Vec<Event> = Vec::new();

    for event in existing.into_iter().chain(new.iter().cloned()) {
        match event.id {
            Some(id) => {
                by_id.insert(id, event);
            }
            None => unkeyed.push(event),
        }
    }

    let mut merged: Vec<Event> = by_id.into_values().collect();
    merged.extend(unkeyed);
    merged.sort_by_key(|e| e.timestamp);
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use aw_models::Event;
    use chrono::Duration;
    use serde_json::json;

    fn make_event(ts_offset_s: i64, id: i64) -> Event {
        let ts = chrono::Utc::now() + Duration::seconds(ts_offset_s);
        let mut data = serde_json::Map::new();
        data.insert("app".to_string(), json!("TestApp"));
        Event {
            id: Some(id),
            timestamp: ts,
            duration: Duration::seconds(30),
            data,
        }
    }

    fn make_bucket() -> Bucket {
        Bucket {
            bid: None,
            id: "aw-watcher-window_test-host".to_string(),
            _type: "currentwindow".to_string(),
            client: "aw-watcher-window".to_string(),
            hostname: "test-host".to_string(),
            created: Some(Utc::now()),
            data: serde_json::Map::new(),
            metadata: Default::default(),
            events: None,
            last_updated: None,
        }
    }

    fn manifest_generations(dir: &Path, device_id: &str, bucket_id: &str) -> Vec<u64> {
        let manifest = Manifest::load_or_default(dir, device_id, "h").unwrap();
        manifest.buckets[bucket_id]
            .segments
            .iter()
            .map(|s| s.generation)
            .collect()
    }

    #[test]
    fn test_truncated_open_tail_is_moved_aside_and_writes_continue() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_corrupt";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        let tail = writer.segment_path(1);
        let bytes = fs::read(&tail).unwrap();
        fs::write(&tail, &bytes[..bytes.len() / 2]).unwrap();

        // The pass after the damage starts a new generation instead of failing.
        assert_eq!(
            writer.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
            2
        );
        assert!(!tail.exists(), "corrupt tail must be moved aside");
        assert!(PathBuf::from(format!("{}.corrupt", tail.display())).exists());
        assert_eq!(
            manifest_generations(dir.path(), device_id, &bucket.id),
            vec![2]
        );

        // And later passes keep working on the new open tail.
        assert_eq!(
            writer.write_events(&bucket, &[make_event(120, 3)]).unwrap(),
            2
        );
        let ids: Vec<_> = SegmentWriter::read_segment_events(&writer.segment_path(2))
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec![Some(2), Some(3)]);
    }

    #[test]
    fn test_corrupt_tail_with_lost_manifest_is_moved_aside_and_stays_unlisted() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_corrupt_lost";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        let tail = writer.segment_path(1);
        fs::write(&tail, b"garbage").unwrap();
        fs::remove_file(super::super::manifest::manifest_path(dir.path(), device_id)).unwrap();

        // Rebuilding the lost manifest from disk must not list the corrupt
        // tail again, neither in this pass nor in a later one.
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        for (secs, id) in [(60, 2), (120, 3)] {
            assert_eq!(
                writer
                    .write_events(&bucket, &[make_event(secs, id)])
                    .unwrap(),
                2
            );
            assert_eq!(
                manifest_generations(dir.path(), device_id, &bucket.id),
                vec![2]
            );
        }
        assert!(!tail.exists());
    }

    #[test]
    fn test_bad_event_line_in_valid_zstd_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_badline";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        let tail = writer.segment_path(1);
        let jsonl = b"{\"v\":1}\nnot json\n";
        fs::write(&tail, zstd::encode_all(&jsonl[..], 0).unwrap()).unwrap();

        assert_eq!(
            writer.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
            2
        );
        assert!(!tail.exists());
    }

    #[test]
    fn test_second_quarantine_does_not_overwrite_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_twice";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        let tail = writer.segment_path(1);
        let first_aside = PathBuf::from(format!("{}.corrupt", tail.display()));
        fs::write(&first_aside, b"earlier copy").unwrap();
        fs::write(&tail, b"garbage").unwrap();

        writer.write_events(&bucket, &[make_event(60, 2)]).unwrap();
        assert_eq!(fs::read(&first_aside).unwrap(), b"earlier copy");
        let second = PathBuf::from(format!("{}.corrupt.1", tail.display()));
        assert_eq!(fs::read(&second).unwrap(), b"garbage");
    }

    #[test]
    fn test_unreadable_tail_propagates_and_is_not_moved() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_unreadable";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        // A directory in the tail's place is an I/O error, not corruption.
        let tail = writer.segment_path(1);
        fs::remove_file(&tail).unwrap();
        fs::create_dir(&tail).unwrap();

        assert!(writer.write_events(&bucket, &[make_event(60, 2)]).is_err());
        assert!(tail.is_dir(), "an I/O error must not quarantine the tail");
        assert_eq!(
            manifest_generations(dir.path(), device_id, &bucket.id),
            vec![1]
        );
    }

    #[test]
    fn test_segment_write_produces_valid_zstd() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let events = vec![make_event(0, 1), make_event(30, 2)];

        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let gen = writer.write_events(&bucket, &events).unwrap();
        assert_eq!(gen, 1);

        // File must exist and be decompressible
        let seg_path = dir
            .path()
            .join("devices")
            .join(device_id)
            .join(format!("{}.00000001.jsonl.zst", bucket_slug(&bucket.id)));
        assert!(seg_path.exists(), "segment file not found: {seg_path:?}");

        let compressed = fs::read(&seg_path).unwrap();
        let decompressed = zstd::decode_all(compressed.as_slice()).unwrap();
        let text = String::from_utf8(decompressed).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "header + 2 events");

        // Line 1 is the header
        let header: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(header["v"], 1);
        assert_eq!(header["bucket_id"], "aw-watcher-window_test-host");
        assert_eq!(header["generation"], 1);
        assert!(header["replaces"].is_null());
    }

    #[test]
    fn test_segment_immutability_after_seal() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_seal";
        let bucket = make_bucket();

        // Write enough data to cross the seal threshold
        // We use a compressed-size trick: write a first small segment, manually
        // mark it as >= SEAL_SIZE_BYTES by creating a large fake file.
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let events_a = vec![make_event(0, 1)];
        let gen_a = writer.write_events(&bucket, &events_a).unwrap();
        assert_eq!(gen_a, 1);

        // Read first segment bytes before the second write
        let seg_path_1 = dir
            .path()
            .join("devices")
            .join(device_id)
            .join(format!("{}.00000001.jsonl.zst", bucket_slug(&bucket.id)));
        let bytes_before = fs::read(&seg_path_1).unwrap();

        // Force the first segment to be "large" so the writer seals it
        // by replacing it with a file of >= SEAL_SIZE_BYTES
        let fake_large = vec![0u8; SEAL_SIZE_BYTES as usize];
        fs::write(&seg_path_1, &fake_large).unwrap();

        // Second write — should create generation 2, not overwrite generation 1
        let events_b = vec![make_event(60, 2)];
        let gen_b = writer.write_events(&bucket, &events_b).unwrap();
        assert_eq!(gen_b, 2, "second write should start a new generation");

        // Generation 1 must NOT have been touched (it was large/sealed)
        let bytes_after = fs::read(&seg_path_1).unwrap();
        assert_eq!(
            bytes_after.len(),
            fake_large.len(),
            "sealed segment must not be overwritten"
        );
        // The original small content must not have come back
        assert_ne!(
            bytes_after, bytes_before,
            "sanity: the large file we wrote is still there"
        );

        // Generation 2 must exist
        let seg_path_2 = dir
            .path()
            .join("devices")
            .join(device_id)
            .join(format!("{}.00000002.jsonl.zst", bucket_slug(&bucket.id)));
        assert!(seg_path_2.exists(), "generation 2 segment not found");
    }

    #[test]
    fn test_manifest_reflects_two_segments() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_manifest";
        let bucket = make_bucket();
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());

        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();

        // Write first segment (small, will stay unsealed)
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        // Force segment 1 to be large so segment 2 starts
        let seg1_path = dir
            .path()
            .join("devices")
            .join(device_id)
            .join(format!("{}.00000001.jsonl.zst", bucket_slug(&bucket.id)));
        fs::write(&seg1_path, vec![0u8; SEAL_SIZE_BYTES as usize]).unwrap();

        // Write second segment
        writer.write_events(&bucket, &[make_event(60, 2)]).unwrap();

        // Manifest must reflect both segments
        let manifest = Manifest::load_or_default(dir.path(), device_id, &hostname).unwrap();
        let entry = manifest
            .buckets
            .get(&bucket.id)
            .expect("bucket in manifest");
        assert_eq!(entry.latest_generation, 2);
        assert_eq!(entry.segments.len(), 2, "both segments must be listed");
        assert_eq!(entry.segments[0].generation, 1);
        assert_eq!(entry.segments[1].generation, 2);
        // Generation 1 is now sealed (was made large)
        assert!(entry.segments[0].sealed, "gen 1 should be sealed");
        // Generation 2 is small, unsealed
        assert!(
            !entry.segments[1].sealed,
            "gen 2 should be unsealed (small)"
        );
    }

    #[test]
    fn test_no_events_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_noop";
        let bucket = make_bucket();

        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let gen = writer.write_events(&bucket, &[]).unwrap();
        // Should not advance generation or create any files
        assert_eq!(gen, 0);
        let device_path = dir.path().join("devices").join(device_id);
        assert!(!device_path.exists() || fs::read_dir(&device_path).unwrap().count() == 0);
    }

    #[test]
    fn test_open_tail_rewrite_preserves_earlier_events() {
        // Regression test for the open-tail data loss found in review: a
        // daemon pass that supplies only the events new since the last pass
        // must not make the earlier events of that generation disappear.
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_tail_merge";
        let bucket = make_bucket();
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());

        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();

        // Pass 1: write event A.
        let events_a = vec![make_event(0, 1)];
        let gen_a = writer.write_events(&bucket, &events_a).unwrap();
        assert_eq!(gen_a, 1);

        // Pass 2: caller only passes event B (new since last pass) — the
        // segment stays well under SEAL_SIZE_BYTES, so this rewrites gen 1.
        let events_b = vec![make_event(60, 2)];
        let gen_b = writer.write_events(&bucket, &events_b).unwrap();
        assert_eq!(gen_b, 1, "still the open tail, not a new generation");

        // The decoded tail must contain A ∪ B, not just B.
        let seg_path = dir
            .path()
            .join("devices")
            .join(device_id)
            .join(format!("{}.00000001.jsonl.zst", bucket_slug(&bucket.id)));
        let compressed = fs::read(&seg_path).unwrap();
        let decompressed = zstd::decode_all(compressed.as_slice()).unwrap();
        let text = String::from_utf8(decompressed).unwrap();
        let ids: Vec<i64> = text
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str::<Event>(line).unwrap().id.unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2], "decoded tail must contain A union B");

        // The manifest's n_events must reflect the union too.
        let manifest = Manifest::load_or_default(dir.path(), device_id, &hostname).unwrap();
        let entry = manifest.buckets.get(&bucket.id).unwrap();
        assert_eq!(
            entry.total_events, 2,
            "manifest n_events must be |A union B|"
        );
        assert_eq!(entry.segments.len(), 1);
        assert_eq!(entry.segments[0].n_events, 2);
    }

    #[test]
    fn test_segments_written_chronologically_regardless_of_input_order() {
        // Regression test: the datastore's natural retrieval order is
        // newest-first. The writer must not trust caller order.
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_chrono";
        let bucket = make_bucket();

        // Pass events in reverse-chronological order (newest first).
        let events = vec![make_event(60, 2), make_event(0, 1)];

        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &events).unwrap();

        let seg_path = dir
            .path()
            .join("devices")
            .join(device_id)
            .join(format!("{}.00000001.jsonl.zst", bucket_slug(&bucket.id)));
        let compressed = fs::read(&seg_path).unwrap();
        let decompressed = zstd::decode_all(compressed.as_slice()).unwrap();
        let text = String::from_utf8(decompressed).unwrap();
        let ids: Vec<i64> = text
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str::<Event>(line).unwrap().id.unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![1, 2],
            "segment lines must be chronological, oldest first"
        );
    }

    #[test]
    fn test_historical_import_does_not_seal_every_pass() {
        // Regression test for review finding: seal-by-age must be measured
        // from the generation's own creation time, not from the oldest event
        // timestamp. A historical backfill (events already older than
        // SEAL_MAX_AGE) must still accumulate in one open tail across passes
        // instead of sealing a tiny segment on every single write.
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_historical";
        let bucket = make_bucket();
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());

        // Events dated well before SEAL_MAX_AGE (a "historical" backfill).
        let old_offset = -(seal_max_age().num_seconds() * 3);
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();

        let events_a = vec![make_event(old_offset, 1)];
        let gen_a = writer.write_events(&bucket, &events_a).unwrap();
        assert_eq!(gen_a, 1);

        let events_b = vec![make_event(old_offset + 60, 2)];
        let gen_b = writer.write_events(&bucket, &events_b).unwrap();
        assert_eq!(
            gen_b, 1,
            "old event timestamps must not trigger seal-by-age; only wall-clock \
             time since the generation's own creation should"
        );

        let manifest = Manifest::load_or_default(dir.path(), device_id, &hostname).unwrap();
        let entry = manifest.buckets.get(&bucket.id).unwrap();
        assert_eq!(entry.segments.len(), 1, "must stay a single open tail");
        assert!(!entry.segments[0].sealed);
        assert_eq!(entry.segments[0].n_events, 2);
    }

    #[test]
    fn test_externally_deleted_segment_drops_manifest_entry() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let hostname = "test-host";
        let bucket = make_bucket();

        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let events_a = vec![make_event(0, 1)];
        writer.write_events(&bucket, &events_a).unwrap();

        // Confirm segment exists in manifest
        {
            let m = Manifest::load_or_default(dir.path(), device_id, hostname).unwrap();
            assert_eq!(m.buckets[&bucket.id].segments.len(), 1);
        }

        // Externally delete the segment file
        let seg_path = writer.segment_path(1);
        fs::remove_file(&seg_path).unwrap();

        // A second write with enough size/events to force a new generation
        // would normally try to seal gen 1 — but the file is gone.
        // We simulate by calling write_events again; since the file is absent,
        // should_start_new triggers and the old entry must be removed, not
        // marked sealed with a stale sha256.
        let events_b = vec![make_event(120, 2)];
        writer.write_events(&bucket, &events_b).unwrap();

        let m = Manifest::load_or_default(dir.path(), device_id, hostname).unwrap();
        let entry = &m.buckets[&bucket.id];
        // Gen 1 entry must not be present — it would have a stale/empty sha256
        for seg in &entry.segments {
            assert_ne!(seg.generation, 1, "dangling gen=1 entry must be removed");
            assert!(
                !seg.sealed || !seg.sha256.is_empty(),
                "sealed segment must have a valid sha256"
            );
        }
    }

    // On Unix: replace a "large" gen-1 segment with a self-referential symlink.
    // Path::exists() follows the link and returns false (so should_start_new
    // fires and prev_sealed = true), but fs::read fails with ELOOP (not
    // ENOENT) — which must propagate rather than silently drop the history.
    #[cfg(unix)]
    #[test]
    fn test_io_error_during_seal_propagates() {
        use std::os::unix::fs as unix_fs;

        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_io_err";
        let bucket = make_bucket();

        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        // Inflate gen 1 past SEAL_SIZE_BYTES so the writer knows to advance.
        let seg_path = writer.segment_path(1);
        fs::write(&seg_path, vec![0u8; SEAL_SIZE_BYTES as usize]).unwrap();

        // Replace with a self-referential symlink: seg_path -> seg_path.
        // exists() resolves the chain, hits ELOOP, and returns false, so the
        // writer treats it as missing (starts gen 2) and sets prev_sealed=true.
        // fs::read on the loop symlink returns ELOOP, not ENOENT.
        fs::remove_file(&seg_path).unwrap();
        unix_fs::symlink(&seg_path, &seg_path).unwrap();

        let result = writer.write_events(&bucket, &[make_event(60, 2)]);

        // Remove the loop symlink so tempdir cleanup can proceed.
        fs::remove_file(&seg_path).ok();

        assert!(
            result.is_err(),
            "non-NotFound I/O error must propagate, not silently drop history"
        );
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .contains("read previous segment"),
            "error must name the seal-read failure, got: {:?}",
            result
        );
    }

    #[test]
    fn test_lost_manifest_does_not_overwrite_sealed_segment() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_lost_manifest";
        let bucket = make_bucket();

        let mut w = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        let p1 = w.segment_path(1);
        fs::write(&p1, vec![7u8; SEAL_SIZE_BYTES as usize]).unwrap();
        assert_eq!(w.write_events(&bucket, &[make_event(60, 2)]).unwrap(), 2);
        let before = fs::read(&p1).unwrap();

        fs::remove_file(super::super::manifest::manifest_path(dir.path(), device_id)).unwrap();

        let mut w2 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let gen = w2.write_events(&bucket, &[make_event(120, 3)]).unwrap();
        assert_eq!(gen, 2);
        assert_eq!(
            before,
            fs::read(&p1).unwrap(),
            "sealed gen 1 was overwritten"
        );
    }

    /// Decoded event ids of one generation's segment file.
    fn segment_ids(w: &SegmentWriter, generation: u64) -> Vec<i64> {
        SegmentWriter::read_segment_events(&w.segment_path(generation))
            .unwrap()
            .into_iter()
            .map(|e| e.id.unwrap())
            .collect()
    }

    #[test]
    fn test_stale_manifest_does_not_overwrite_sealed_segment() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_stale_manifest";
        let bucket = make_bucket();
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());

        let mut w = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        let mpath = super::super::manifest::manifest_path(dir.path(), device_id);
        let stale_manifest = fs::read(&mpath).unwrap();

        let p1 = w.segment_path(1);
        fs::write(&p1, vec![9u8; SEAL_SIZE_BYTES as usize]).unwrap();
        assert_eq!(w.write_events(&bucket, &[make_event(60, 2)]).unwrap(), 2);
        let before = fs::read(&p1).unwrap();

        // Restore older manifest that only knows about generation 1.
        fs::write(&mpath, &stale_manifest).unwrap();

        let mut w2 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let gen = w2.write_events(&bucket, &[make_event(120, 3)]).unwrap();
        assert_eq!(gen, 2);
        assert_eq!(
            before,
            fs::read(&p1).unwrap(),
            "sealed gen 1 was overwritten"
        );
        // The old code resumed at gen 1 and replaced the open gen 2 with
        // event 3 alone; gen 2 must still hold event 2.
        assert_eq!(segment_ids(&w2, 2), vec![2, 3], "gen 2 lost event 2");

        // The stale entry for gen 1 is refreshed from disk and sealed.
        let m = Manifest::load_or_default(dir.path(), device_id, &hostname).unwrap();
        let entry = &m.buckets[&bucket.id];
        assert_eq!(entry.latest_generation, 2);
        assert_eq!(entry.segments.len(), 2);
        assert!(entry.segments[0].sealed, "stale gen 1 entry must be sealed");
        assert_eq!(entry.segments[1].n_events, 2);
    }

    #[test]
    fn test_second_writer_reloads_generation_from_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_second_writer";
        let bucket = make_bucket();

        let mut w1 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w1.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        // Second writer caches generation 1 before w1 seals it and advances to 2.
        let mut w2 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();

        let p1 = w1.segment_path(1);
        fs::write(&p1, vec![5u8; SEAL_SIZE_BYTES as usize]).unwrap();
        assert_eq!(w1.write_events(&bucket, &[make_event(60, 2)]).unwrap(), 2);
        let before = fs::read(&p1).unwrap();

        let gen = w2.write_events(&bucket, &[make_event(120, 3)]).unwrap();
        assert_eq!(gen, 2);
        assert_eq!(
            before,
            fs::read(&p1).unwrap(),
            "sealed gen 1 was overwritten"
        );
        // The old code kept the cached gen 1, advanced to 2 and replaced w1's
        // open gen 2 with event 3 alone.
        assert_eq!(segment_ids(&w2, 2), vec![2, 3], "gen 2 lost event 2");
    }

    /// Mark generation `generation` of `bucket` as sealed in the manifest
    /// without growing the file, so a small, real, decodable segment can stand
    /// in for a sealed one.
    fn mark_sealed_in_manifest(dir: &Path, device_id: &str, bucket_id: &str, generation: u64) {
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());
        let mut m = Manifest::load_or_default(dir, device_id, &hostname).unwrap();
        let entry = m.buckets.get_mut(bucket_id).unwrap();
        let seg = entry
            .segments
            .iter_mut()
            .find(|s| s.generation == generation)
            .unwrap();
        seg.sealed = true;
        m.save(dir, device_id).unwrap();
    }

    #[test]
    fn test_manifest_sealed_flag_forces_new_generation() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_sealed_flag";
        let bucket = make_bucket();

        let mut w = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        // Small and young, so only the manifest flag can force a new generation.
        mark_sealed_in_manifest(dir.path(), device_id, &bucket.id, 1);
        let before = fs::read(w.segment_path(1)).unwrap();

        let gen = w.write_events(&bucket, &[make_event(60, 2)]).unwrap();
        assert_eq!(gen, 2);
        assert_eq!(
            before,
            fs::read(w.segment_path(1)).unwrap(),
            "sealed gen 1 was rewritten"
        );
        assert_eq!(segment_ids(&w, 2), vec![2]);
    }

    #[test]
    fn test_lost_manifest_relists_generations_found_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_relist";
        let bucket = make_bucket();
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());

        // gen 1 sealed, gen 2 open tail, both with real content.
        let mut w = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        mark_sealed_in_manifest(dir.path(), device_id, &bucket.id, 1);
        assert_eq!(w.write_events(&bucket, &[make_event(60, 2)]).unwrap(), 2);
        let sealed_bytes = fs::read(w.segment_path(1)).unwrap();

        fs::remove_file(super::super::manifest::manifest_path(dir.path(), device_id)).unwrap();

        let mut w2 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(w2.write_events(&bucket, &[make_event(120, 3)]).unwrap(), 2);

        let m = Manifest::load_or_default(dir.path(), device_id, &hostname).unwrap();
        let entry = &m.buckets[&bucket.id];
        assert_eq!(entry.latest_generation, 2);
        assert_eq!(entry.segments.len(), 2, "gen 1 must be listed again");
        let g1 = &entry.segments[0];
        assert_eq!(g1.generation, 1);
        assert!(g1.sealed);
        assert_eq!(g1.n_events, 1);
        assert_eq!(g1.sha256, crate::v2::sha256_hex(&sealed_bytes));
        assert_eq!(entry.segments[1].n_events, 2);
        assert_eq!(entry.total_events, 3);
        assert_eq!(segment_ids(&w2, 2), vec![2, 3]);
    }

    #[test]
    fn test_stale_manifest_keeps_counts_of_undecodable_known_segment() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_undecodable";
        let bucket = make_bucket();
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());

        let mut w = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        let mpath = super::super::manifest::manifest_path(dir.path(), device_id);
        let stale_manifest = fs::read(&mpath).unwrap();

        // gen 1 becomes a sealed-size file that is not valid zstd, then gen 2 exists.
        let p1 = w.segment_path(1);
        fs::write(&p1, vec![9u8; SEAL_SIZE_BYTES as usize]).unwrap();
        assert_eq!(w.write_events(&bucket, &[make_event(60, 2)]).unwrap(), 2);

        // Restore the older manifest, which still lists gen 1 as unsealed with 1 event.
        fs::write(&mpath, &stale_manifest).unwrap();
        let mut w2 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(w2.write_events(&bucket, &[make_event(120, 3)]).unwrap(), 2);

        let m = Manifest::load_or_default(dir.path(), device_id, &hostname).unwrap();
        let g1 = &m.buckets[&bucket.id].segments[0];
        assert_eq!(g1.generation, 1);
        assert!(g1.sealed);
        assert_eq!(g1.n_events, 1, "undecodable gen 1 lost its known count");
        assert!(g1.start_ts.is_some() && g1.end_ts.is_some());
        assert_eq!(g1.sha256, crate::v2::sha256_hex(&fs::read(&p1).unwrap()));
    }

    #[test]
    fn test_lost_manifest_relists_highest_generation_at_seal_size() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_relist_highest";
        let bucket = make_bucket();
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or_else(|_| "unknown".to_string());

        let mut w = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        let p1 = w.segment_path(1);
        fs::write(&p1, vec![3u8; SEAL_SIZE_BYTES as usize]).unwrap();
        fs::remove_file(super::super::manifest::manifest_path(dir.path(), device_id)).unwrap();

        // The highest file is at the seal size and nothing lists it: the
        // sealing branch must still record it rather than skip it.
        let mut w2 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(w2.write_events(&bucket, &[make_event(60, 2)]).unwrap(), 2);

        let m = Manifest::load_or_default(dir.path(), device_id, &hostname).unwrap();
        let entry = &m.buckets[&bucket.id];
        assert_eq!(entry.segments.len(), 2);
        assert_eq!(entry.segments[0].generation, 1);
        assert!(entry.segments[0].sealed);
        assert_eq!(
            entry.segments[0].sha256,
            crate::v2::sha256_hex(&vec![3u8; SEAL_SIZE_BYTES as usize])
        );
    }

    #[test]
    fn test_corrupt_expired_tail_is_moved_aside_not_sealed() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_corrupt_expired";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        writer.write_events(&bucket, &[make_event(0, 1)]).unwrap();

        // The machine was off for two days and a syncer truncated the tail.
        let mut manifest = Manifest::load_or_default(dir.path(), device_id, "host").unwrap();
        let entry = manifest.buckets.get_mut(&bucket.id).unwrap();
        entry.segments[0].first_written_at = Some(Utc::now() - chrono::Duration::days(2));
        manifest.save(dir.path(), device_id).unwrap();
        let tail = writer.segment_path(1);
        fs::write(&tail, b"garbage").unwrap();

        assert_eq!(
            writer.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
            2
        );
        assert_eq!(
            manifest_generations(dir.path(), device_id, &bucket.id),
            vec![2]
        );
        assert!(!tail.exists());
        assert!(corrupt_aside_path(&tail)
            .to_string_lossy()
            .ends_with(".corrupt.1"));
    }

    #[test]
    fn test_lost_manifest_expired_tail_is_sealed_by_file_age() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_expired_tail";
        let bucket = make_bucket();

        let mut w = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        w.write_events(&bucket, &[make_event(0, 1)]).unwrap();
        // Last written two days ago, then the manifest is lost.
        let p1 = w.segment_path(1);
        let two_days_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        fs::File::options()
            .write(true)
            .open(&p1)
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();
        fs::remove_file(super::super::manifest::manifest_path(dir.path(), device_id)).unwrap();

        let mut w2 = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let before = fs::read(&p1).unwrap();
        assert_eq!(
            w2.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
            2,
            "an expired tail must roll over, not get a fresh day"
        );
        assert_eq!(before, fs::read(&p1).unwrap());
    }

    // Linux only: macOS (APFS) refuses to create a non-UTF-8 name (EILSEQ).
    #[cfg(target_os = "linux")]
    #[test]
    fn corrupt_aside_path_keeps_non_utf8_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let dir = tempfile::tempdir().unwrap();
        let bad_dir = dir.path().join(OsString::from_vec(b"sync-\xff".to_vec()));
        fs::create_dir(&bad_dir).unwrap();
        let seg = bad_dir.join("1.seg");
        fs::write(&seg, b"x").unwrap();

        let aside = corrupt_aside_path(&seg);

        assert_eq!(aside.parent(), Some(bad_dir.as_path()));
        assert!(aside.as_os_str().as_bytes().ends_with(b"1.seg.corrupt"));
        fs::rename(&seg, &aside).expect("rename into the non-UTF-8 directory must work");
    }
}
