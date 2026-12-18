//! What a sync pass did.
//!
//! A pass used to return `()` on success, so JNI, `aw-sync status`, and the
//! daemon all had to invent a story (a fixed string, a boolean, or silence).
//! `SyncReport` is that story, persisted locally — never in the Syncthing
//! folder, which would leak one device's last pass onto every peer.

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[cfg(feature = "cli")]
use clap::ValueEnum;

#[derive(PartialEq, Eq, Copy, Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum SyncMode {
    Push,
    Pull,
    Both,
}

impl SyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncMode::Push => "push",
            SyncMode::Pull => "pull",
            SyncMode::Both => "both",
        }
    }
}

/// Facts about one completed (or failed-and-aborted) sync pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncReport {
    pub started: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub mode: SyncMode,
    /// One entry per peer considered on pull, including skipped and failed.
    pub peers: Vec<PeerReport>,
    /// Buckets written to this device's staging db on push.
    pub pushed: Vec<BucketReport>,
    /// Discovery / layout diagnostics from this pass. Empty-peer pulls must
    /// still leave a record (ActivityWatch/aw-server-rust#682 / #695).
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerReport {
    pub device_id: String,
    pub hostname: String,
    pub path: PathBuf,
    pub outcome: PeerOutcome,
    pub buckets: Vec<BucketReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PeerOutcome {
    Imported,
    Skipped { reason: String },
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BucketReport {
    pub bucket_id: String,
    /// Net event-count change (additions minus reconciled deletions), not a
    /// gross insertion count. Keep the serialized name for existing clients.
    pub events_new: i64,
    /// Rows removed by owner-deletion reconciliation. Gross insertions are
    /// `events_new + events_removed`. Absent in reports written before this
    /// field existed, which read as zero removals.
    #[serde(default)]
    pub events_removed: i64,
    pub resumed_at: Option<DateTime<Utc>>,
}

impl BucketReport {
    /// Gross insertions: the net change with reconciled removals added back.
    #[cfg(any(target_os = "android", test))]
    pub fn events_added(&self) -> i64 {
        self.events_new + self.events_removed
    }
}

impl SyncReport {
    pub fn new(mode: SyncMode) -> Self {
        let now = Utc::now();
        Self {
            started: now,
            finished: now,
            mode,
            peers: vec![],
            pushed: vec![],
            warnings: vec![],
        }
    }

    pub fn finish(&mut self) {
        self.finished = Utc::now();
    }

    /// Fold another pass into this one (pull then push, or per-peer pull_all).
    pub fn merge(&mut self, other: SyncReport) {
        self.started = self.started.min(other.started);
        self.finished = self.finished.max(other.finished);
        if self.mode != other.mode {
            self.mode = SyncMode::Both;
        }
        self.peers.extend(other.peers);
        self.pushed.extend(other.pushed);
        self.warnings.extend(other.warnings);
    }

    /// Log and keep discovery warnings on the report so a later `status` can
    /// show why a pass imported nobody.
    pub fn capture_warnings(&mut self, warnings: impl IntoIterator<Item = String>) {
        for line in warnings {
            warn!("{line}");
            self.warnings.push(line);
        }
    }

    /// Record a push abort so the persisted report is not a silent success.
    ///
    /// The caller still returns the `Err`. Without this, `aw-sync status` shows
    /// an empty pass (no peers, no pushed buckets, no warnings) and looks like
    /// a no-op rather than a failure.
    pub fn record_push_failure(&mut self, err: impl fmt::Display) {
        self.warnings.push(format!("push failed: {err}"));
    }

    /// Record a per-host pull abort on an aggregate report.
    ///
    /// Simple host-based sync (`aw-sync sync --host a,b`) merges each
    /// host's report. If a later host fails, the `?` would drop earlier hosts
    /// from `last-sync-report.json`. The caller records this, persists, then
    /// returns the `Err`.
    pub fn record_pull_failure(&mut self, host: &str, err: impl fmt::Display) {
        self.warnings
            .push(format!("pull from {host} failed: {err}"));
    }

    pub fn events_new(&self) -> i64 {
        self.peers
            .iter()
            .flat_map(|p| p.buckets.iter())
            .map(|b| b.events_new)
            .sum::<i64>()
            + self.pushed.iter().map(|b| b.events_new).sum::<i64>()
    }

    /// Gross insertions across pulled and pushed buckets.
    #[cfg(any(target_os = "android", test))]
    pub fn events_added(&self) -> i64 {
        self.all_buckets().map(BucketReport::events_added).sum()
    }

    /// Reconciled removals across pulled and pushed buckets.
    #[cfg(any(target_os = "android", test))]
    pub fn events_removed(&self) -> i64 {
        self.all_buckets().map(|b| b.events_removed).sum()
    }

    #[cfg(any(target_os = "android", test))]
    fn all_buckets(&self) -> impl Iterator<Item = &BucketReport> {
        self.peers
            .iter()
            .flat_map(|p| p.buckets.iter())
            .chain(self.pushed.iter())
    }

    pub fn events_pulled(&self) -> i64 {
        self.peers
            .iter()
            .flat_map(|p| p.buckets.iter())
            .map(|b| b.events_new)
            .sum()
    }

    pub fn events_pushed(&self) -> i64 {
        self.pushed.iter().map(|b| b.events_new).sum()
    }

    pub fn peers_imported(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| matches!(p.outcome, PeerOutcome::Imported))
            .count()
    }

    pub fn peers_skipped(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| matches!(p.outcome, PeerOutcome::Skipped { .. }))
            .count()
    }

    pub fn peers_failed(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| matches!(p.outcome, PeerOutcome::Failed { .. }))
            .count()
    }

    pub fn summary_message(&self) -> String {
        let pulled = self.events_pulled();
        let pushed = self.events_pushed();
        let imported = self.peers_imported();
        let skipped = self.peers_skipped();
        let failed = self.peers_failed();
        let peer_n = self.peers.len();
        let mut msg = match self.mode {
            SyncMode::Pull => format!(
                "Pulled {pulled} events (net change) from {imported}/{peer_n} peers \
                 ({skipped} skipped, {failed} failed)"
            ),
            SyncMode::Push => format!(
                "Pushed {pushed} events (net change) across {} bucket(s)",
                self.pushed.len()
            ),
            SyncMode::Both => format!(
                "Synced {pulled} events (net change) in from {imported}/{peer_n} peers \
                 ({skipped} skipped, {failed} failed); pushed {pushed} events (net change)"
            ),
        };
        // Daemon and JNI log this string. Warnings (push abort, empty-dir
        // diagnosis) must ride along or the line looks like a no-op success.
        if !self.warnings.is_empty() {
            msg.push_str("; ");
            msg.push_str(&self.warnings.join("; "));
        }
        msg
    }

    /// JSON `SyncInterface.performSyncAsync` already parses (`success` + `message`),
    /// plus the counts that ActivityWatch/aw-android#274 can render without a
    /// JNI-side redesign.
    #[cfg(any(target_os = "android", test))]
    pub fn to_jni_json(&self) -> String {
        serde_json::json!({
            "success": true,
            "message": self.summary_message(),
            "started": self.started.to_rfc3339(),
            "finished": self.finished.to_rfc3339(),
            "mode": self.mode,
            "events_new": self.events_new(),
            "events_added": self.events_added(),
            "events_removed": self.events_removed(),
            "events_pulled": self.events_pulled(),
            "events_pushed": self.events_pushed(),
            "peers_imported": self.peers_imported(),
            "peers_skipped": self.peers_skipped(),
            "peers_failed": self.peers_failed(),
            "peers": self.peers,
            "pushed": self.pushed,
            "warnings": self.warnings,
        })
        .to_string()
    }
}

impl PeerReport {
    pub fn imported(
        device_id: String,
        hostname: String,
        path: PathBuf,
        buckets: Vec<BucketReport>,
    ) -> Self {
        Self {
            device_id,
            hostname,
            path,
            outcome: PeerOutcome::Imported,
            buckets,
        }
    }

    pub fn skipped(device_id: String, hostname: String, path: PathBuf, reason: String) -> Self {
        Self {
            device_id,
            hostname,
            path,
            outcome: PeerOutcome::Skipped { reason },
            buckets: vec![],
        }
    }

    pub fn failed(device_id: String, hostname: String, path: PathBuf, error: String) -> Self {
        Self {
            device_id,
            hostname,
            path,
            outcome: PeerOutcome::Failed { error },
            buckets: vec![],
        }
    }
}

impl fmt::Display for SyncReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Last pass")?;
        writeln!(f, "---------")?;
        writeln!(f, "started:  {}", self.started.to_rfc3339())?;
        writeln!(f, "finished: {}", self.finished.to_rfc3339())?;
        writeln!(f, "mode:     {}", self.mode.as_str())?;
        writeln!(
            f,
            "peers:    {} imported, {} skipped, {} failed",
            self.peers_imported(),
            self.peers_skipped(),
            self.peers_failed()
        )?;
        writeln!(
            f,
            "events (net change): {} pulled, {} pushed ({} total)",
            self.events_pulled(),
            self.events_pushed(),
            self.events_new()
        )?;
        if self.peers.is_empty() {
            writeln!(f, "peers:    []")?;
        } else {
            writeln!(f, "peers:")?;
            for peer in &self.peers {
                writeln!(f, "  {}", format_peer_line(peer))?;
            }
        }
        if !self.warnings.is_empty() {
            writeln!(f, "warnings:")?;
            for line in &self.warnings {
                writeln!(f, "  ! {line}")?;
            }
        }
        if !self.pushed.is_empty() {
            writeln!(f, "pushed:")?;
            for bucket in &self.pushed {
                writeln!(
                    f,
                    "  {}  {} events (net change){}",
                    bucket.bucket_id,
                    format_event_delta(bucket.events_new),
                    match bucket.resumed_at {
                        Some(t) => format!("  resumed {}", t.to_rfc3339()),
                        None => String::new(),
                    }
                )?;
            }
        }
        Ok(())
    }
}

/// `events_new` is a net delta: the reconcile pass can remove rows the owner
/// deleted, so a bucket can legitimately report a negative value. Render the
/// sign instead of a bare `+` so the summary does not print `+-1 events`.
fn format_event_delta(events: i64) -> String {
    if events < 0 {
        events.to_string()
    } else {
        format!("+{events}")
    }
}

fn format_peer_line(peer: &PeerReport) -> String {
    let host = if peer.hostname.is_empty() {
        "?".to_string()
    } else {
        peer.hostname.clone()
    };
    let did = if peer.device_id.is_empty() {
        "?".to_string()
    } else {
        peer.device_id.clone()
    };
    let events: i64 = peer.buckets.iter().map(|b| b.events_new).sum();
    match &peer.outcome {
        PeerOutcome::Imported => format!(
            "{host} / {did}  imported  {} events (net change)",
            format_event_delta(events)
        ),
        PeerOutcome::Skipped { reason } => {
            format!("{host} / {did}  skipped  {reason}")
        }
        PeerOutcome::Failed { error } => format!("{host} / {did}  failed  {error}"),
    }
}

/// Override with `AW_SYNC_LAST_REPORT` (absolute path) in tests.
pub fn last_report_path() -> Result<PathBuf, Box<dyn Error>> {
    if let Ok(p) = std::env::var("AW_SYNC_LAST_REPORT") {
        if !p.is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    // Read-only resolution: aw-sync must not migrate (or create) the
    // server's data dir; it follows whichever dir the server uses.
    let dir = aw_server::dirs::data_dir_path().map_err(|_| "Could not get data dir")?;
    Ok(dir.join("aw-sync").join("last-sync-report.json"))
}

pub fn persist_last_report(report: &SyncReport) -> Result<PathBuf, Box<dyn Error>> {
    let path = last_report_path()?;
    persist_last_report_to(report, &path)?;
    Ok(path)
}

pub fn persist_last_report_to(report: &SyncReport, path: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Unique temp name so overlapping daemon/manual/Android writers cannot
    // truncate each other's `.json.tmp`.
    let tmp = {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("last-sync-report.json");
        path.with_file_name(format!(
            "{}.tmp.{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
    };
    fs::write(&tmp, serde_json::to_string_pretty(report)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Persist, but a write failure must not fail a pass that already succeeded.
pub fn persist_last_report_warn(report: &SyncReport) {
    match persist_last_report(report) {
        Ok(path) => debug!("Wrote last sync report to {}", path.display()),
        Err(e) => warn!("Failed to persist last sync report: {e}"),
    }
}

pub fn load_last_report() -> Result<Option<SyncReport>, Box<dyn Error>> {
    load_last_report_from(&last_report_path()?)
}

pub fn load_last_report_from(path: &Path) -> Result<Option<SyncReport>, Box<dyn Error>> {
    if !path.exists() {
        return Ok(None);
    }
    let body = fs::read_to_string(path)?;
    Ok(Some(serde_json::from_str(&body)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_report_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "aw-sync-report-{}.json",
            crate::util::unique_test_suffix(),
        ))
    }

    #[test]
    fn deletion_reports_describe_net_changes() {
        for mode in [SyncMode::Pull, SyncMode::Push, SyncMode::Both] {
            let mut report = SyncReport::new(mode);
            let bucket = BucketReport {
                bucket_id: "test".into(),
                events_new: -1,
                events_removed: 0,
                resumed_at: None,
            };
            report.peers.push(PeerReport::imported(
                "device".into(),
                "phone".into(),
                PathBuf::from("/sync/test.db"),
                vec![bucket.clone()],
            ));
            report.pushed.push(bucket);
            let summary = report.summary_message();
            assert!(summary.contains("net"), "{summary}");
            assert!(!summary.contains("new events"), "{summary}");
            assert!(summary.contains("-1"), "{summary}");
            let display = report.to_string();
            assert!(display.contains("net"), "{display}");
            assert!(!display.contains("+-1"), "{display}");
        }
    }

    #[test]
    fn jni_json_reports_gross_added_and_removed_beside_net() {
        let mut report = SyncReport::new(SyncMode::Pull);
        report.peers.push(PeerReport::imported(
            "device".into(),
            "phone".into(),
            PathBuf::from("/sync/test.db"),
            vec![
                // 2 inserted, 5 removed: net -3, which Android clamps to zero.
                BucketReport {
                    bucket_id: "a".into(),
                    events_new: -3,
                    events_removed: 5,
                    resumed_at: None,
                },
                BucketReport {
                    bucket_id: "b".into(),
                    events_new: 4,
                    events_removed: 0,
                    resumed_at: None,
                },
            ],
        ));
        let json: serde_json::Value = serde_json::from_str(&report.to_jni_json()).unwrap();
        assert_eq!(json["events_new"], 1, "net contract is unchanged");
        assert_eq!(json["events_added"], 6);
        assert_eq!(json["events_removed"], 5);
    }

    #[test]
    fn reports_written_before_removals_were_counted_still_load() {
        let bucket: BucketReport =
            serde_json::from_str(r#"{"bucket_id":"x","events_new":7,"resumed_at":null}"#).unwrap();
        assert_eq!(bucket.events_removed, 0);
        assert_eq!(bucket.events_added(), 7);
    }

    #[test]
    fn roundtrip_json_and_counts() {
        let mut report = SyncReport::new(SyncMode::Both);
        report.peers.push(PeerReport::imported(
            "dev-a".into(),
            "laptop".into(),
            PathBuf::from("/sync/laptop/dev-a/test.db"),
            vec![BucketReport {
                bucket_id: "aw-watcher-window".into(),
                events_new: 10,
                events_removed: 0,
                resumed_at: None,
            }],
        ));
        report.peers.push(PeerReport {
            device_id: "dev-a".into(),
            hostname: "old-name".into(),
            path: PathBuf::from("/sync/old-name/dev-a/test.db"),
            outcome: PeerOutcome::Skipped {
                reason: "duplicate device_id dev-a; kept larger db".into(),
            },
            buckets: vec![],
        });
        report.pushed.push(BucketReport {
            bucket_id: "aw-watcher-afk".into(),
            events_new: 3,
            events_removed: 0,
            resumed_at: None,
        });
        report.finish();

        assert_eq!(report.events_pulled(), 10);
        assert_eq!(report.events_pushed(), 3);
        assert_eq!(report.events_new(), 13);
        assert_eq!(report.peers_imported(), 1);
        assert_eq!(report.peers_skipped(), 1);
        assert_eq!(report.peers_failed(), 0);

        let path = temp_report_path();
        persist_last_report_to(&report, &path).unwrap();
        let loaded = load_last_report_from(&path).unwrap().unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(loaded.peers_imported(), 1);
        assert_eq!(loaded.peers_skipped(), 1);
        assert_eq!(loaded.pushed[0].events_new, 3);
        assert!(loaded.summary_message().contains("10 events"));
        let json = loaded.to_jni_json();
        assert!(json.contains("\"success\":true"));
        assert!(json.contains("\"peers_skipped\":1"));
    }

    #[test]
    fn load_missing_is_none() {
        let path = temp_report_path();
        let _ = fs::remove_file(&path);
        assert!(load_last_report_from(&path).unwrap().is_none());
    }

    #[test]
    fn display_includes_skipped_reason() {
        let mut report = SyncReport::new(SyncMode::Pull);
        report.peers.push(PeerReport {
            device_id: "abc".into(),
            hostname: "phone".into(),
            path: PathBuf::from("/sync/phone/abc/test.db"),
            outcome: PeerOutcome::Skipped {
                reason: "duplicate device_id abc; kept larger db".into(),
            },
            buckets: vec![],
        });
        let text = report.to_string();
        assert!(text.contains("Last pass"));
        assert!(text.contains("skipped  duplicate device_id abc"));
    }

    /// ActivityWatch/aw-server-rust#682 / #695: a pass that finds zero peers
    /// must still produce a report saying so — `peers: []` plus the discovery
    /// warnings. Logging them and discarding the report was the silent failure.
    #[test]
    fn zero_peer_pass_reports_empty_peers_and_captures_discovery_warnings() {
        let root = std::env::temp_dir().join(format!(
            "aw-sync-zero-peers-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&root).unwrap();

        let mut report = SyncReport::new(SyncMode::Pull);
        report.capture_warnings(crate::util::pull_discovery_warnings(
            &root,
            Some("local-device"),
            &[],
        ));
        report.finish();

        assert!(
            report.peers.is_empty(),
            "zero remotes → peers: [], got {:?}",
            report.peers
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("Found 0 remote db files")),
            "discovery warnings must live on the report, got {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("sync directory is empty")),
            "empty-dir diagnosis must be captured: {:?}",
            report.warnings
        );

        let path = temp_report_path();
        persist_last_report_to(&report, &path).unwrap();
        let body = fs::read_to_string(&path).unwrap();
        let loaded = load_last_report_from(&path).unwrap().unwrap();
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&root);

        assert!(loaded.peers.is_empty());
        assert!(
            body.contains("\"peers\": []"),
            "persisted JSON must say peers: [], got {body}"
        );
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("Found 0 remote db files")),
            "loaded report dropped discovery warnings: {:?}",
            loaded.warnings
        );
        let text = loaded.to_string();
        assert!(text.contains("peers:    []"), "display: {text}");
        assert!(
            text.contains("Found 0 remote db files"),
            "display must surface the warning: {text}"
        );
        let json = loaded.to_jni_json();
        assert!(json.contains("\"peers\":[]") || json.contains("\"peers\": []"));
        assert!(json.contains("Found 0 remote db files"));
    }

    /// A push abort must leave a warning on disk. The #695 contract is that
    /// a failed pass is visible afterwards; an empty report looks like success.
    #[test]
    fn push_failure_persisted_report_is_not_a_silent_success() {
        let mut report = SyncReport::new(SyncMode::Push);
        report.record_push_failure("disk full");
        report.finish();

        assert!(
            report
                .warnings
                .iter()
                .any(|w| w == "push failed: disk full"),
            "push abort must be on the report, got {:?}",
            report.warnings
        );

        let path = temp_report_path();
        persist_last_report_to(&report, &path).unwrap();
        let body = fs::read_to_string(&path).unwrap();
        let loaded = load_last_report_from(&path).unwrap().unwrap();
        let _ = fs::remove_file(&path);

        assert!(loaded.peers.is_empty());
        assert!(loaded.pushed.is_empty());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("push failed: disk full")),
            "loaded report dropped the push failure: {:?}",
            loaded.warnings
        );
        assert!(
            body.contains("push failed: disk full"),
            "persisted JSON must name the push failure, got {body}"
        );
        let text = loaded.to_string();
        assert!(
            text.contains("push failed: disk full"),
            "display must surface the push failure: {text}"
        );
        assert!(
            loaded.summary_message().contains("push failed: disk full"),
            "daemon/JNI summary must not look like success: {}",
            loaded.summary_message()
        );
    }

    /// A later host's pull abort must keep earlier hosts on disk. The
    /// `--host a,b` path merges into one report; dropping it on `?`
    /// would leave only the failing host's inner persist.
    #[test]
    fn later_host_pull_failure_keeps_earlier_hosts_on_disk() {
        let mut report = SyncReport::new(SyncMode::Both);
        report.peers.push(PeerReport::imported(
            "dev-a".into(),
            "host-a".into(),
            PathBuf::from("/sync/host-a/dev-a/test.db"),
            vec![BucketReport {
                bucket_id: "aw-watcher-window".into(),
                events_new: 7,
                events_removed: 0,
                resumed_at: None,
            }],
        ));
        report.record_pull_failure("host-b", "no db found");
        report.finish();

        assert!(
            report
                .warnings
                .iter()
                .any(|w| w == "pull from host-b failed: no db found"),
            "pull abort must be on the report, got {:?}",
            report.warnings
        );
        assert_eq!(report.peers_imported(), 1);
        assert!(
            report
                .summary_message()
                .contains("pull from host-b failed: no db found"),
            "daemon summary must name the failed host: {}",
            report.summary_message()
        );

        let path = temp_report_path();
        persist_last_report_to(&report, &path).unwrap();
        let loaded = load_last_report_from(&path).unwrap().unwrap();
        let _ = fs::remove_file(&path);

        assert_eq!(loaded.peers_imported(), 1);
        assert_eq!(loaded.peers[0].hostname, "host-a");
        assert_eq!(loaded.events_pulled(), 7);
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("pull from host-b failed: no db found")),
            "loaded report dropped the later-host failure: {:?}",
            loaded.warnings
        );
    }

    #[test]
    fn old_report_without_warnings_field_still_loads() {
        let path = temp_report_path();
        fs::write(
            &path,
            r#"{
                "started": "2026-09-16T08:00:00Z",
                "finished": "2026-09-16T08:00:01Z",
                "mode": "pull",
                "peers": [],
                "pushed": []
            }"#,
        )
        .unwrap();
        let loaded = load_last_report_from(&path).unwrap().unwrap();
        let _ = fs::remove_file(&path);
        assert!(loaded.peers.is_empty());
        assert!(loaded.warnings.is_empty());
    }
}
