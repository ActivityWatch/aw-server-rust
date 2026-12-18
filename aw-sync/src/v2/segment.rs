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
use sha2::{Digest, Sha256};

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
#[derive(Debug, Serialize, Deserialize)]
struct SegmentHeader {
    v: u32,
    device_id: String,
    bucket_id: String,
    bucket_type: String,
    bucket_client: String,
    bucket_hostname: String,
    bucket_created: Option<DateTime<Utc>>,
    generation: u64,
    written_at: DateTime<Utc>,
    /// `null` for append-only; `{from, to}` for a range-replace segment.
    replaces: Option<ReplaceRange>,
}

/// Range-replace marker — reserved for future use; writer always emits null.
#[derive(Debug, Serialize, Deserialize, Clone)]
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
        let generation = manifest
            .buckets
            .get(bucket_id)
            .map(|e| e.latest_generation)
            .unwrap_or(0);
        Ok(SegmentWriter {
            device_id: device_id.to_string(),
            bucket_id: bucket_id.to_string(),
            sync_dir: sync_dir.to_path_buf(),
            generation,
            slug: bucket_slug(bucket_id),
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

        // Determine whether to seal the previous segment and start a new one.
        let should_start_new = if self.generation == 0 {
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
                let prev_created = manifest
                    .buckets
                    .get(&self.bucket_id)
                    .and_then(|e| e.segments.iter().find(|s| s.generation == self.generation))
                    .and_then(|s| s.first_written_at);
                let too_old = prev_created
                    .map(|created| Utc::now() - created >= seal_max_age())
                    .unwrap_or(false);
                size >= SEAL_SIZE_BYTES || too_old
            } else {
                true
            }
        };

        // When rewriting the open tail, merge with whatever it already holds
        // so a caller passing only the events new since the last pass can't
        // make earlier events vanish from the sync folder.
        //
        // A tail that can't be decoded (truncated, half-synced, damaged) used
        // to fail this and every later write for the bucket. Instead, keep the
        // events that can still be read from it, move the damaged file aside,
        // and write the merged events to a new generation. A read that fails
        // at the file-system level is retried once and then propagated: it may
        // be transient, and nothing is moved on that path.
        let mut tail_damaged = false;
        let existing_tail = if should_start_new {
            None
        } else {
            let tail_path = self.segment_path(self.generation);
            let mut read = Self::read_segment_events(&tail_path);
            // Only a file-system error can clear on a second read; bytes that
            // don't decode will not decode differently a moment later.
            if matches!(read, Err(SegmentReadError::Io(_))) {
                read = Self::read_segment_events(&tail_path);
            }
            match read {
                Ok(existing) => Some(existing),
                Err(SegmentReadError::Corrupt(e)) => {
                    // The damaged file stays where it is until the new
                    // generation is written and the manifest no longer lists
                    // it (see the end of this function). Moving it aside first
                    // would leave the manifest pointing at a missing segment
                    // if the write failed or the process died in between.
                    let salvaged = Self::salvage_segment_events(&tail_path);
                    log::warn!(
                        "Open sync segment {} is unreadable ({e}); salvaged {} events from it and starting a new generation",
                        tail_path.display(),
                        salvaged.len(),
                    );
                    tail_damaged = true;
                    Some(salvaged)
                }
                Err(SegmentReadError::Io(e)) => return Err(e),
            }
        };
        let rewrite_tail = !tail_damaged && existing_tail.is_some();

        let start_new_generation = should_start_new || !rewrite_tail;
        let write_gen = if start_new_generation && self.generation > 0 {
            self.generation + 1
        } else if start_new_generation {
            1
        } else {
            self.generation
        };

        // Seal previous generation if we're moving forward. If the previous
        // file was moved aside as damaged, it is gone and its entry is dropped
        // below (the NotFound arm of the sealing step).
        let prev_sealed = start_new_generation && self.generation > 0;

        let merged_events;
        let events_to_write: &[Event] = match existing_tail {
            Some(existing) if !existing.is_empty() => {
                merged_events = merge_events(existing, events);
                &merged_events
            }
            _ => events,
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

        // If sealing the previous generation, mark it sealed in the manifest.
        // Guard: only seal if the file is actually present — if it was
        // externally deleted (NotFound), drop the dangling entry instead of
        // advertising a sealed segment with a stale sha256 that points
        // nowhere. Any other I/O error (permissions, hardware, sharing
        // violation on Windows) must propagate: silently dropping the entry
        // on a transient error would silently lose history.
        if prev_sealed && tail_damaged {
            // The previous generation is the damaged tail. It is still on
            // disk at this point, but it must not be sealed or advertised.
            segments.retain(|s| s.generation != self.generation);
        } else if prev_sealed {
            let prev_path = self.segment_path(self.generation);
            match fs::read(&prev_path) {
                Ok(bytes) => {
                    if let Some(s) = segments
                        .iter_mut()
                        .find(|s| s.generation == self.generation)
                    {
                        let mut h = Sha256::new();
                        h.update(&bytes);
                        s.sha256 = format!("{:x}", h.finalize());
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

        // Only now, with the new generation written and the manifest updated
        // to list it and drop the damaged one, move the damaged file aside.
        // A crash before this point leaves the damaged file at its original
        // path, still listed by the old manifest or simply unreferenced by
        // the new one. A failure to move it is not fatal: the file is no
        // longer referenced, and the next pass does not read it.
        if tail_damaged {
            let tail_path = self.segment_path(self.generation);
            match quarantine_segment(&tail_path) {
                Ok(aside) => log::warn!(
                    "Moved damaged sync segment {} to {}",
                    tail_path.display(),
                    aside.display()
                ),
                Err(e) => log::warn!(
                    "Could not move damaged sync segment {} aside: {e}",
                    tail_path.display()
                ),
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
        let mut hasher = Sha256::new();
        hasher.update(&compressed);
        let sha256_hex = format!("{:x}", hasher.finalize());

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
    ///
    /// `Io` means the file could not be read at all; `Corrupt` means its
    /// bytes were read but don't decode as a segment.
    fn read_segment_events(path: &Path) -> Result<Vec<Event>, SegmentReadError> {
        let compressed = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Also the case of a dangling symlink; a missing tail is empty.
                if path.symlink_metadata().is_ok() {
                    return Err(SegmentReadError::Corrupt(format!(
                        "read segment: dangling symlink ({e})"
                    )));
                }
                return Ok(Vec::new());
            }
            Err(e) => return Err(SegmentReadError::Io(format!("read segment: {e}"))),
        };
        let decompressed = zstd::decode_all(compressed.as_slice())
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

    /// Best effort recovery of the events in a damaged segment: as much of the
    /// zstd stream as decodes, then every complete line after the header that
    /// parses as an event. A line cut off at the end is dropped. Never fails;
    /// returns what could be read, which may be nothing.
    fn salvage_segment_events(path: &Path) -> Vec<Event> {
        let Ok(compressed) = fs::read(path) else {
            return Vec::new();
        };
        let mut decoder = zstd::zstd_safe::DCtx::default();
        let mut bytes = Vec::new();
        let mut input = zstd::zstd_safe::InBuffer::around(&compressed);
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            let before = input.pos();
            let mut output = zstd::zstd_safe::OutBuffer::around(&mut buf[..]);
            match decoder.decompress_stream(&mut output, &mut input) {
                Ok(_) => {
                    let n = output.pos();
                    bytes.extend_from_slice(&output.as_slice()[..n]);
                    if input.pos() == compressed.len() && n < buf.len() {
                        break;
                    }
                    if input.pos() == before && n == 0 {
                        break;
                    }
                }
                Err(_) => {
                    // Bytes decoded before the error are still in the output
                    // buffer; keep the complete lines among them.
                    let n = output.pos();
                    bytes.extend_from_slice(&output.as_slice()[..n]);
                    break;
                }
            }
        }
        // Only complete lines: a trailing partial line is cut off data.
        let complete = match bytes.iter().rposition(|b| *b == b'\n') {
            Some(last) => &bytes[..last],
            None => &[],
        };
        complete
            .split(|b| *b == b'\n')
            .skip(1) // header
            .filter(|line| !line.is_empty())
            .filter_map(|line| serde_json::from_slice::<Event>(line).ok())
            .collect()
    }

    fn segment_filename(&self, generation: u64) -> String {
        format!("{}.{:08}.jsonl.zst", self.slug, generation)
    }

    fn segment_path(&self, generation: u64) -> PathBuf {
        device_dir(&self.sync_dir, &self.device_id).join(self.segment_filename(generation))
    }
}

/// Why an existing segment couldn't be read: the file couldn't be read at all
/// (propagated, it may be transient), or its bytes don't decode.
#[derive(Debug)]
enum SegmentReadError {
    Io(String),
    Corrupt(String),
}

/// The path a damaged segment is moved to: `{file}.corrupt`, or
/// `{file}.corrupt.1`, `.2`, ... if an earlier damaged copy is already there,
/// so evidence is never overwritten. None of these end in `.zst`.
fn quarantine_path(path: &Path) -> PathBuf {
    let mut base = path.as_os_str().to_owned();
    base.push(".corrupt");
    let base = PathBuf::from(base);
    if base.symlink_metadata().is_err() {
        return base;
    }
    (1u32..)
        .map(|n| {
            let mut p = base.as_os_str().to_owned();
            p.push(format!(".{n}"));
            PathBuf::from(p)
        })
        .find(|p| p.symlink_metadata().is_err())
        .expect("an unused suffix exists")
}

/// Move an undecodable segment aside (see ``quarantine_path``) and return the
/// new path.
fn quarantine_segment(path: &Path) -> Result<PathBuf, String> {
    let aside = quarantine_path(path);
    fs::rename(path, &aside).map_err(|e| format!("move corrupt segment aside: {e}"))?;
    Ok(aside)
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

    #[test]
    fn test_corrupt_open_tail_is_moved_aside_and_writes_continue() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(
            writer.write_events(&bucket, &[make_event(0, 1)]).unwrap(),
            1
        );

        // Truncate the open tail, as a crash or a half-synced copy would.
        let tail = writer.segment_path(1);
        let bytes = fs::read(&tail).unwrap();
        fs::write(&tail, &bytes[..bytes.len() / 2]).unwrap();

        assert_eq!(
            writer.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
            2
        );
        assert_eq!(
            writer.write_events(&bucket, &[make_event(120, 3)]).unwrap(),
            2
        );

        // The damaged bytes are kept for inspection, outside the segment names.
        assert!(!tail.exists());
        let mut aside = tail.as_os_str().to_owned();
        aside.push(".corrupt");
        assert_eq!(
            fs::read(PathBuf::from(aside)).unwrap(),
            &bytes[..bytes.len() / 2]
        );

        let ids: Vec<_> = SegmentWriter::read_segment_events(&writer.segment_path(2))
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec![Some(2), Some(3)]);

        // The manifest no longer advertises the generation that was moved aside.
        let manifest = Manifest::load_or_default(dir.path(), device_id, "test-host").unwrap();
        let entry = manifest.buckets.get(&bucket.id).unwrap();
        let gens: Vec<u64> = entry.segments.iter().map(|s| s.generation).collect();
        assert_eq!(gens, vec![2]);
        assert_eq!(entry.latest_generation, 2);
        assert_eq!(entry.total_events, 2);
    }

    fn ids_in(writer: &SegmentWriter, generation: u64) -> Vec<Option<i64>> {
        SegmentWriter::read_segment_events(&writer.segment_path(generation))
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect()
    }

    fn quarantine_name(tail: &Path, suffix: &str) -> PathBuf {
        let mut p = tail.as_os_str().to_owned();
        p.push(suffix);
        PathBuf::from(p)
    }

    /// A tail holding many events, large enough to span several zstd blocks.
    fn write_large_tail(writer: &mut SegmentWriter, bucket: &Bucket, n: i64) -> PathBuf {
        let events: Vec<Event> = (0..n).map(|i| make_event(i, i + 1)).collect();
        assert_eq!(writer.write_events(bucket, &events).unwrap(), 1);
        writer.segment_path(1)
    }

    #[test]
    fn test_truncated_tail_keeps_the_events_that_still_decode() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let tail = write_large_tail(&mut writer, &bucket, 20000);
        let bytes = fs::read(&tail).unwrap();
        fs::write(&tail, &bytes[..bytes.len() * 9 / 10]).unwrap();

        let salvaged = SegmentWriter::salvage_segment_events(&tail);
        assert!(
            !salvaged.is_empty(),
            "a 90% prefix of the file should decode in part"
        );
        assert!(salvaged.len() < 20000);

        assert_eq!(
            writer
                .write_events(&bucket, &[make_event(30000, 30001)])
                .unwrap(),
            2
        );
        let ids = ids_in(&writer, 2);
        // Every salvaged event is still in the new generation, plus the new one.
        for e in &salvaged {
            assert!(ids.contains(&e.id), "salvaged event {:?} missing", e.id);
        }
        assert!(ids.contains(&Some(30001)));
        assert_eq!(ids.len(), salvaged.len() + 1);
        assert!(quarantine_name(&tail, ".corrupt").exists());
    }

    #[test]
    fn test_bad_json_line_in_valid_zstd_is_quarantined_and_other_events_kept() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(
            writer
                .write_events(
                    &bucket,
                    &[make_event(0, 1), make_event(60, 2), make_event(120, 3)]
                )
                .unwrap(),
            1
        );
        let tail = writer.segment_path(1);
        let text =
            String::from_utf8(zstd::decode_all(fs::read(&tail).unwrap().as_slice()).unwrap())
                .unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        // Replace the line of event 2 with something that isn't an event.
        lines[2] = "{not json".to_string();
        let damaged = zstd::encode_all((lines.join("\n") + "\n").as_bytes(), 0).unwrap();
        fs::write(&tail, &damaged).unwrap();

        assert_eq!(
            writer.write_events(&bucket, &[make_event(180, 4)]).unwrap(),
            2
        );
        assert_eq!(ids_in(&writer, 2), vec![Some(1), Some(3), Some(4)]);
        assert_eq!(
            fs::read(quarantine_name(&tail, ".corrupt")).unwrap(),
            damaged
        );
    }

    #[test]
    fn test_invalid_utf8_and_empty_tail_do_not_block_writes() {
        for replacement in ["utf8", "empty"] {
            let dir = tempfile::tempdir().unwrap();
            let device_id = "test-host_abc123";
            let bucket = make_bucket();
            let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
            assert_eq!(
                writer.write_events(&bucket, &[make_event(0, 1)]).unwrap(),
                1
            );
            let tail = writer.segment_path(1);
            let damaged: Vec<u8> = if replacement == "empty" {
                Vec::new()
            } else {
                zstd::encode_all(&b"{\"header\":1}\n\xff\xfe\n"[..], 0).unwrap()
            };
            fs::write(&tail, &damaged).unwrap();

            assert_eq!(
                writer.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
                2,
                "{replacement}"
            );
            assert_eq!(ids_in(&writer, 2), vec![Some(2)], "{replacement}");
            assert_eq!(
                fs::read(quarantine_name(&tail, ".corrupt")).unwrap(),
                damaged
            );
        }
    }

    #[test]
    fn test_second_damaged_tail_does_not_overwrite_the_first_backup() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(
            writer.write_events(&bucket, &[make_event(0, 1)]).unwrap(),
            1
        );
        let first = writer.segment_path(1);
        fs::write(&first, b"first damage").unwrap();
        assert_eq!(
            writer.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
            2
        );

        // The same generation number can't come back, but a backup from an
        // earlier incident may already sit at the name the next one would use.
        let second = writer.segment_path(2);
        fs::write(quarantine_name(&second, ".corrupt"), b"older backup").unwrap();
        fs::write(&second, b"second damage").unwrap();
        assert_eq!(
            writer.write_events(&bucket, &[make_event(120, 3)]).unwrap(),
            3
        );

        assert_eq!(
            fs::read(quarantine_name(&first, ".corrupt")).unwrap(),
            b"first damage"
        );
        assert_eq!(
            fs::read(quarantine_name(&second, ".corrupt")).unwrap(),
            b"older backup"
        );
        assert_eq!(
            fs::read(quarantine_name(&second, ".corrupt.1")).unwrap(),
            b"second damage"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_unreadable_tail_is_not_quarantined() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(
            writer.write_events(&bucket, &[make_event(0, 1)]).unwrap(),
            1
        );
        let tail = writer.segment_path(1);
        let before = fs::read(&tail).unwrap();
        fs::set_permissions(&tail, fs::Permissions::from_mode(0o000)).unwrap();

        let result = writer.write_events(&bucket, &[make_event(60, 2)]);

        fs::set_permissions(&tail, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(result.is_err(), "a permission error must be propagated");
        assert_eq!(fs::read(&tail).unwrap(), before);
        assert!(!quarantine_name(&tail, ".corrupt").exists());
    }

    #[test]
    fn test_directory_at_tail_path_is_not_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(
            writer.write_events(&bucket, &[make_event(0, 1)]).unwrap(),
            1
        );
        let tail = writer.segment_path(1);
        fs::remove_file(&tail).unwrap();
        fs::create_dir(&tail).unwrap();

        assert!(writer.write_events(&bucket, &[make_event(60, 2)]).is_err());
        assert!(tail.is_dir());
        assert!(!quarantine_name(&tail, ".corrupt").exists());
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

    // If writing the new generation fails, the damaged tail must still be at
    // its original path and still listed in the manifest, so the manifest
    // never points at a missing segment.
    #[test]
    fn test_damaged_tail_stays_in_place_when_new_generation_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        assert_eq!(
            writer.write_events(&bucket, &[make_event(0, 1)]).unwrap(),
            1
        );
        let tail = writer.segment_path(1);
        let bytes = fs::read(&tail).unwrap();
        let damaged = bytes[..bytes.len() / 2].to_vec();
        fs::write(&tail, &damaged).unwrap();

        // Block the new generation's path with a non-empty directory, so the
        // rename of the finished temp file onto it fails.
        let blocked = writer.segment_path(2);
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("blocker"), b"x").unwrap();
        let result = writer.write_events(&bucket, &[make_event(60, 2)]);
        fs::remove_dir_all(&blocked).unwrap();

        assert!(result.is_err(), "the new generation could not be written");
        assert_eq!(fs::read(&tail).unwrap(), damaged);
        assert!(!quarantine_name(&tail, ".corrupt").exists());
        let manifest = Manifest::load_or_default(dir.path(), device_id, "test-host").unwrap();
        let entry = manifest.buckets.get(&bucket.id).unwrap();
        let gens: Vec<u64> = entry.segments.iter().map(|s| s.generation).collect();
        assert_eq!(gens, vec![1]);
        assert!(tail.exists(), "every listed segment exists");

        // Once writing works again, the damaged tail is replaced and moved aside.
        assert_eq!(
            writer.write_events(&bucket, &[make_event(60, 2)]).unwrap(),
            2
        );
        assert!(!tail.exists());
        assert_eq!(
            fs::read(quarantine_name(&tail, ".corrupt")).unwrap(),
            damaged
        );
        let manifest = Manifest::load_or_default(dir.path(), device_id, "test-host").unwrap();
        let entry = manifest.buckets.get(&bucket.id).unwrap();
        let gens: Vec<u64> = entry.segments.iter().map(|s| s.generation).collect();
        assert_eq!(gens, vec![2]);
    }

    // Corruption in the middle of the compressed stream makes the decoder
    // return an error rather than stop at a truncation. Events decoded before
    // the damaged block are kept.
    #[test]
    fn test_corrupt_block_keeps_the_events_decoded_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let device_id = "test-host_abc123";
        let bucket = make_bucket();
        let mut writer = SegmentWriter::new(dir.path(), device_id, &bucket.id).unwrap();
        let tail = write_large_tail(&mut writer, &bucket, 20000);
        let mut bytes = fs::read(&tail).unwrap();
        let mid = bytes.len() - 6;
        for b in &mut bytes[mid..mid + 2] {
            *b ^= 0xff;
        }
        fs::write(&tail, &bytes).unwrap();
        assert!(SegmentWriter::read_segment_events(&tail).is_err());

        let salvaged = SegmentWriter::salvage_segment_events(&tail);
        assert!(
            salvaged.iter().any(|e| e.id == Some(1)),
            "events from the start of the segment are kept"
        );
        assert!(!salvaged.is_empty());
        assert!(salvaged.len() < 20000);
    }
}
