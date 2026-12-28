//! `aw-sync status` — a doctor command for the sync folder.
//!
//! Read-only: never creates staging databases. 3-level peers are the
//! `RemoteDb` list `pull_all` uses; classification of leftovers sits on top.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::io::{self, Write};

use aw_client_rust::blocking::AwClient;
use aw_models::Bucket;
use chrono::{DateTime, Duration, Utc};

use crate::staging::damaged_copies;
use crate::sync::{is_synced_bucket, sanitize_hostname};
use crate::util::{
    inspect_sync_db, scan_sync_dir, DbInspect, SyncDirEntry, SyncEntryKind, SyncLayout,
};

/// Sanitized hostnames of every peer already imported into a local bucket,
/// derived from the bucket ID's `-synced-from-{host}` suffix and the
/// `$aw.sync.origin` metadata.
///
/// Sanitized at build time: buckets imported before aw-android hostname
/// sanitization (ActivityWatch/aw-android#272) still hold the raw hostname in
/// both fields. Callers compare against `sanitize_hostname(host)`, so an
/// un-sanitized set would report those legacy imports as missing.
fn build_imported_origins(local_buckets: &HashMap<String, Bucket>) -> HashSet<String> {
    local_buckets
        .keys()
        .filter_map(|id| {
            id.split("-synced-from-")
                .nth(1)
                .filter(|s| !s.is_empty())
                .map(sanitize_hostname)
        })
        .chain(local_buckets.values().filter_map(|b| {
            b.data
                .get("$aw.sync.origin")
                .and_then(|v| v.as_str())
                .map(sanitize_hostname)
        }))
        .collect()
}

/// How far the own staging db may trail this device's own newest data before
/// status warns that the device may not be publishing. The daemon pushes every
/// 5 minutes and watchers extend their buckets between passes, so some lag is
/// normal; an hour is twelve missed passes.
const PUBLISH_LAG_TOLERANCE: chrono::Duration = chrono::Duration::hours(1);

/// Newest data end over the buckets push exports: this device's own buckets.
/// Buckets imported from peers (`…-synced-from-…`) are never pushed, so a peer
/// that was active more recently must not make the own staging db look stale.
fn own_local_newest(local_buckets: &HashMap<String, Bucket>) -> Option<DateTime<Utc>> {
    local_buckets
        .values()
        .filter(|b| !is_synced_bucket(b))
        .filter_map(|b| b.metadata.end.or(b.last_updated))
        .max()
}

pub fn run_status(
    client: &AwClient,
    host: &str,
    port: u16,
    profile: &str,
) -> Result<(), Box<dyn Error>> {
    let report = collect_status(client, host, port, profile)?;
    let mut stdout = io::stdout().lock();
    write!(stdout, "{report}")?;
    Ok(())
}

pub fn collect_status(
    client: &AwClient,
    host: &str,
    port: u16,
    profile: &str,
) -> Result<String, Box<dyn Error>> {
    let sync_dir = crate::dirs::get_sync_dir()?;
    let server_info = client.get_info().ok();
    let local_hostname = server_info
        .as_ref()
        .map(|i| i.hostname.clone())
        .unwrap_or_else(|| client.hostname.clone());
    let device_id = server_info.as_ref().map(|i| i.device_id.clone());
    let server_ok = server_info.is_some();

    let local_buckets = if server_ok {
        client.get_buckets().unwrap_or_default()
    } else {
        Default::default()
    };
    let imported_origins = build_imported_origins(&local_buckets);
    let local_newest = own_local_newest(&local_buckets);

    let mut inspected: Vec<(SyncDirEntry, Option<Result<DbInspect, String>>)> = Vec::new();
    for entry in scan_sync_dir(&sync_dir, device_id.as_deref())? {
        let peek = entry.db_path.as_ref().map(|p| inspect_sync_db(p));
        inspected.push((entry, peek));
    }

    let mut out = String::new();
    out.push_str("aw-sync status\n");
    out.push_str("==============\n");
    out.push_str(&format!("sync dir: {}\n", sync_dir.display()));
    out.push_str(&format!("profile: {profile}\n"));
    out.push_str(&format!("local hostname: {local_hostname}\n"));
    match &device_id {
        Some(id) => out.push_str(&format!("device_id: {id}\n")),
        None => out.push_str("device_id: (unknown — could not reach local server)\n"),
    }
    out.push_str(&format!(
        "server: {host}:{port}  {}\n",
        if server_ok {
            "reachable"
        } else {
            "UNREACHABLE"
        }
    ));

    // Config-derived only: an explicit `--mode` on a running daemon overrides
    // this and status has no way to see that from here. "Last pass" below
    // reports the mode actually used on the last completed sync.
    let (pull, config_label) = match crate::dirs::config_dir_path()
        .and_then(|dir| crate::dirs::read_sync_config(&dir))
    {
        Ok((Some(cfg), path)) => {
            let effective_mode = crate::dirs::effective_daemon_mode(None, cfg.daemon.pull);
            out.push_str(&format!(
                    "daemon mode: {} (pull={}, config: {}) — config-derived; see 'Last pass' below for the mode actually used, which wins if --mode was passed explicitly\n",
                    effective_mode.as_str(),
                    cfg.daemon.pull,
                    path.display()
                ));
            (cfg.daemon.pull, path.display().to_string())
        }
        Ok((None, path)) => {
            out.push_str(&format!(
                    "daemon mode: push (pull=false, config: {} — not present, default) — config-derived; see 'Last pass' below for the mode actually used, which wins if --mode was passed explicitly\n",
                    path.display()
                ));
            (false, path.display().to_string())
        }
        Err(e) => {
            out.push_str(&format!(
                "daemon mode: (could not read aw-sync config: {e})\n"
            ));
            (false, String::new())
        }
    };
    out.push('\n');

    let mut pass_warnings = 0;
    match crate::report::load_last_report() {
        Ok(Some(report)) => {
            pass_warnings = report.warnings.len();
            out.push_str(&report.to_string());
            out.push('\n');
        }
        Ok(None) => {
            out.push_str("Last pass: (none — no pass has been persisted yet)\n\n");
        }
        Err(e) => {
            out.push_str(&format!(
                "Last pass: (could not read last-sync-report.json: {e})\n\n"
            ));
        }
    }

    if inspected.is_empty() {
        out.push_str("Entries: (none)\n");
    } else {
        out.push_str("Entries:\n");
        for (entry, peek) in &inspected {
            out.push_str(&entry.diagnostic_line());
            out.push('\n');
            if let Some(result) = peek {
                match result {
                    Ok(info) => out.push_str(&format_inspect(info, &imported_origins)),
                    Err(e) => out.push_str(&format!("    inspect: {e}\n")),
                }
            }
        }
    }

    let mut warnings = collect_warnings(
        &inspected,
        local_newest.as_ref(),
        &imported_origins,
        pull,
        &config_label,
        device_id.as_deref(),
    );
    if let Some(id) = &device_id {
        warnings.extend(own_damage_warnings(&inspected, id));
    }
    out.push('\n');
    if warnings.is_empty() && pass_warnings > 0 {
        // A bare "none" under a pass that warned reads as all clear.
        out.push_str("Warnings: none about the folder; see 'Last pass' above for more\n");
    } else if warnings.is_empty() {
        out.push_str("Warnings: none\n");
    } else {
        out.push_str("Warnings:\n");
        for w in warnings {
            out.push_str(&format!("  ! {w}\n"));
        }
    }

    Ok(out)
}

fn format_inspect(info: &DbInspect, imported_origins: &HashSet<String>) -> String {
    let mut s = String::new();
    if let Some(host) = &info.hostname {
        s.push_str(&format!("    hostname (buckets): {host}\n"));
    }
    s.push_str(&format!(
        "    buckets: {}  events: {}  newest: {}\n",
        info.bucket_count,
        info.event_count,
        info.newest_event
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| "-".to_string())
    ));
    if let Some(host) = &info.hostname {
        let imported = imported_origins.contains(sanitize_hostname(host).as_str());
        s.push_str(&format!(
            "    imported locally: {}\n",
            if imported { "yes" } else { "no" }
        ));
    }
    s
}

/// This device's own file is damaged, or was: nothing else tells the user why
/// the other devices don't get anything new, or what the extra file is.
fn own_damage_warnings(
    inspected: &[(SyncDirEntry, Option<Result<DbInspect, String>>)],
    own_device_id: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut own_dirs = BTreeSet::new();
    for (entry, peek) in inspected {
        if entry.device_id.as_deref() != Some(own_device_id) {
            continue;
        }
        let Some(db) = &entry.db_path else {
            own_dirs.insert(entry.path.as_path());
            continue;
        };
        own_dirs.extend(db.parent());
        let damage = match (peek, db.to_str()) {
            (Some(Err(_)), Some(path)) => aw_datastore::find_damage(path, true).ok().flatten(),
            _ => None,
        };
        if let Some(damage) = damage {
            // The check here reads the whole file; a push only reads the schema
            // before it writes, so damage deep in pages the push never touches
            // does not fail it and no pass moves the file aside. Say what the
            // user can do instead of promising a repair that may never come.
            warnings.push(format!(
                "this device's own sync file {} is damaged ({damage}). A pass that fails to \
                 write it moves it aside and starts a new one; to repair it now, stop aw-sync \
                 and delete the file, and the next push writes a new one from the local \
                 database",
                db.display()
            ));
        }
    }
    for copy in own_dirs.into_iter().flat_map(damaged_copies) {
        if !copy.to_string_lossy().ends_with("-wal") {
            // Name the file: a copy of `test.db` next to a repaired `sync.db` is
            // not the current staging file, and neither is the one just moved.
            warnings.push(format!(
                "a damaged copy of this device's own sync file was kept as {}; you can delete \
                 it when you no longer need it",
                copy.display()
            ));
        }
    }
    warnings
}

fn collect_warnings(
    inspected: &[(SyncDirEntry, Option<Result<DbInspect, String>>)],
    local_newest: Option<&DateTime<Utc>>,
    imported_origins: &HashSet<String>,
    pull: bool,
    config_label: &str,
    local_device_id: Option<&str>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let now = Utc::now();

    // When pull is off, say so once at the top (if there are visible peers) instead
    // of emitting a per-peer "not imported locally" warning for every peer.
    let has_peers = inspected.iter().any(|(e, _)| e.kind == SyncEntryKind::Peer);
    if !pull && has_peers && !config_label.is_empty() {
        warnings.push(format!(
            "pull is off in {config_label}; peers below are visible but not imported by the \
             daemon (set pull = true, or run `aw-sync sync`)"
        ));
    }

    let has_two = inspected
        .iter()
        .any(|(e, _)| e.layout == Some(SyncLayout::TwoLevel) && e.db_path.is_some());
    let has_three = inspected
        .iter()
        .any(|(e, _)| e.layout == Some(SyncLayout::ThreeLevel) && e.db_path.is_some());
    if has_two && has_three {
        warnings.push(
            "sync folder has both 2-level ({device_id}/*.db) and 3-level \
             ({hostname}/{device_id}/*.db) databases; new daemon pushes should use the \
             3-level host layout (ActivityWatch/aw-server-rust#682 / #685)"
                .to_string(),
        );
    }

    let mut by_device: BTreeMap<String, Vec<&SyncDirEntry>> = BTreeMap::new();
    for (entry, _) in inspected {
        if let (Some(did), Some(_)) = (&entry.device_id, &entry.db_path) {
            by_device.entry(did.clone()).or_default().push(entry);
        }
    }
    for (did, group) in &by_device {
        if group.len() > 1 {
            let folders: Vec<String> = group
                .iter()
                .map(|e| {
                    e.hostname_folder
                        .clone()
                        .unwrap_or_else(|| e.path.display().to_string())
                })
                .collect();
            warnings.push(format!(
                "device_id {did} appears under {} folders: {} — pulling both can truncate history (ActivityWatch/aw-server-rust#683)",
                group.len(),
                folders.join(", ")
            ));
        }

        // A duplicate 3-level entry does not make a 2-level db obsolete:
        // both local and peer daemons still write the 2-level layout. File
        // sizes cannot prove that staging has been retired (#887 / #689).
        let has_three = group
            .iter()
            .any(|e| e.layout == Some(SyncLayout::ThreeLevel));
        if has_three {
            for orphan in group
                .iter()
                .filter(|e| e.layout == Some(SyncLayout::TwoLevel))
            {
                let size = orphan
                    .db_size
                    .map(crate::util::format_bytes)
                    .unwrap_or_else(|| "?".to_string());
                // This device's own 2-level db is not a leftover: `aw-sync
                // daemon` still stages at {sync_dir}/{device_id}/ (sync_run ->
                // setup_local_remote), while plain `aw-sync sync` writes the
                // 3-level entry. Deleting it forces a full re-export and
                // Syncthing propagates the delete to every peer (#887).
                if orphan.kind == SyncEntryKind::OwnStaging {
                    warnings.push(format!(
                        "{} ({size}) is this device's 2-level staging db, which `aw-sync \
                         daemon` still writes (plain `aw-sync sync` writes the 3-level \
                         entry); it is not orphaned — do NOT delete it. Deleting it forces \
                         a full re-export, and Syncthing can spread the deletion to peers \
                         even while the daemon is stopped (ActivityWatch/aw-server-rust#887)",
                        orphan.path.display(),
                    ));
                    continue;
                }
                if local_device_id.is_none() {
                    warnings.push(format!(
                        "{} ({size}) is a 2-level staging db for device_id {did}, but the \
                         local device_id is unknown — this may be this device's own \
                         daemon staging db; do NOT delete it. Restore access to the \
                         local server and rerun `aw-sync status` before considering \
                         cleanup (ActivityWatch/aw-server-rust#887)",
                        orphan.path.display(),
                    ));
                    continue;
                }
                warnings.push(format!(
                    "{} ({size}) is a peer's 2-level staging db for device_id {did}; \
                     the peer's daemon may still write it even when a 3-level entry \
                     exists. File sizes do not establish that it is obsolete — do NOT \
                     delete it. Syncthing can propagate the deletion to the owning \
                     peer and force a full re-export (ActivityWatch/aw-server-rust#887)",
                    orphan.path.display(),
                ));
            }
        }
    }

    for (entry, peek) in inspected {
        let Some(Ok(info)) = peek else { continue };
        if let (Some(folder), Some(host)) = (&entry.hostname_folder, &info.hostname) {
            if folder != host {
                warnings.push(format!(
                    "folder name '{folder}' ≠ bucket hostname '{host}' ({})",
                    entry.path.display()
                ));
            }
        }
        if pull && entry.kind == SyncEntryKind::Peer {
            if let Some(host) = &info.hostname {
                if !imported_origins.contains(sanitize_hostname(host).as_str()) {
                    warnings.push(format!(
                        "peer {} ({}) has not been imported locally",
                        entry.device_id.as_deref().unwrap_or("?"),
                        host
                    ));
                }
            }
        }
        if entry.kind == SyncEntryKind::OwnStaging {
            if let (Some(staging_newest), Some(local)) = (info.newest_event, local_newest) {
                if *local - staging_newest > PUBLISH_LAG_TOLERANCE {
                    warnings.push(format!(
                        "own staging newest event ({}) is more than {}h older than this device's own newest local data ({}) — this device may not be publishing",
                        staging_newest.to_rfc3339(),
                        PUBLISH_LAG_TOLERANCE.num_hours(),
                        local.to_rfc3339()
                    ));
                }
            }
        }
        if let Some(newest) = info.newest_event.filter(|t| *t > now + Duration::days(1)) {
            warnings.push(format!(
                "{} has an event in the future ({}), probably from a time when that device's clock was wrong — \
                 only newer events are synced, so its bucket stands still until then (ActivityWatch/aw-server-rust#696)",
                entry.path.display(),
                newest.to_rfc3339()
            ));
        }
        if info.buckets.iter().any(|b| b.id.contains("-synced-from-")) {
            let fix = if entry.kind == SyncEntryKind::OwnStaging {
                "; prune with `aw-sync status --clean-legacy --dry-run`"
            } else {
                "; only its owning device can prune it"
            };
            warnings.push(format!(
                "{} still contains re-exported …-synced-from-… buckets (leftover from before ActivityWatch/aw-server-rust#648){fix}",
                entry.path.display()
            ));
        }
    }

    if inspected
        .iter()
        .any(|(e, _)| e.db_path.as_ref().is_some_and(|p| p.ends_with("test.db")))
    {
        warnings.push(
            "staging databases are still named test.db — leftover test scaffolding in a directory users are told to inspect".to_string(),
        );
    }

    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket_with_origin(id: &str, hostname: &str, origin: Option<&str>) -> Bucket {
        let mut data = serde_json::Map::new();
        if let Some(origin) = origin {
            data.insert(
                "$aw.sync.origin".to_string(),
                serde_json::Value::String(origin.to_string()),
            );
        }
        Bucket {
            bid: None,
            id: id.to_string(),
            _type: "currentwindow".to_string(),
            client: "test".to_string(),
            hostname: hostname.to_string(),
            created: None,
            data,
            metadata: Default::default(),
            events: None,
            last_updated: None,
        }
    }

    #[test]
    fn build_imported_origins_recognizes_legacy_raw_hostname_imports() {
        // aw-server-rust#712 P2: a bucket imported before aw-android hostname
        // sanitization (aw-android#272) holds the raw "POCO F8 Ultra" in both
        // the bucket ID suffix and $aw.sync.origin. Lookups compare against
        // sanitize_hostname(host) ("poco_f8_ultra"), so the set itself must
        // be sanitized at build time or legacy imports look "not imported".
        let mut local_buckets = HashMap::new();
        local_buckets.insert(
            "aw-watcher-window_POCO F8 Ultra-synced-from-POCO F8 Ultra".to_string(),
            bucket_with_origin(
                "aw-watcher-window_POCO F8 Ultra-synced-from-POCO F8 Ultra",
                "local-host",
                Some("POCO F8 Ultra"),
            ),
        );

        let imported_origins = build_imported_origins(&local_buckets);

        assert!(imported_origins.contains(sanitize_hostname("POCO F8 Ultra").as_str()));
        assert!(imported_origins.contains("poco_f8_ultra"));
    }

    #[test]
    fn collect_warnings_peer_two_level_staging_is_not_safe_to_delete() {
        // #887 applies to peers too: their daemon can still write the 2-level
        // db, and neither an equal nor a larger 3-level file proves otherwise.
        use crate::util::{SyncDirEntry, SyncEntryKind, SyncLayout};
        use std::path::PathBuf;

        let did = "d7bc68e7-aaaa-bbbb-cccc-dddddddddddd";
        let two_level = SyncDirEntry {
            path: PathBuf::from(format!("/sync/{did}/test.db")),
            db_path: Some(PathBuf::from(format!("/sync/{did}/test.db"))),
            db_size: Some(273_000_000),
            layout: Some(SyncLayout::TwoLevel),
            kind: SyncEntryKind::Peer,
            hostname_folder: None,
            device_id: Some(did.to_string()),
            not_visible_to_daemon: None,
        };
        let three_level = SyncDirEntry {
            path: PathBuf::from(format!("/sync/my-host/{did}/test.db")),
            db_path: Some(PathBuf::from(format!("/sync/my-host/{did}/test.db"))),
            db_size: Some(1_200_000_000),
            layout: Some(SyncLayout::ThreeLevel),
            kind: SyncEntryKind::Peer,
            hostname_folder: Some("my-host".to_string()),
            device_id: Some(did.to_string()),
            not_visible_to_daemon: None,
        };

        let mut inspected: Vec<(SyncDirEntry, Option<Result<crate::util::DbInspect, String>>)> =
            vec![(two_level, None), (three_level, None)];

        // Smaller, equal, larger, and unknown peer staging sizes. File size
        // cannot establish that the owning peer has retired its daemon db.
        for size in [
            Some(273_000_000),
            Some(1_200_000_000),
            Some(2_000_000_000),
            None,
        ] {
            inspected[0].0.db_size = size;
            let joined =
                collect_warnings(&inspected, None, &HashSet::new(), false, "", Some("local"))
                    .join("\n");
            assert!(
                !joined.contains("safe to delete") && !joined.contains("orphaned 2-level"),
                "peer daemon staging must not be called orphaned/safe to delete: {joined}"
            );
            assert!(
                joined.contains(did)
                    && joined.contains("do NOT delete")
                    && joined.contains("peer's daemon"),
                "must identify the peer and explain why its staging db stays: {joined}"
            );
            assert!(
                !joined.contains("until the sizes equalise"),
                "equalising sizes must not imply deletion becomes safe: {joined}"
            );
        }
    }

    #[test]
    fn collect_warnings_two_level_larger_than_three_warns_unsafe() {
        // When the 2-level file is LARGER than the 3-level counterpart,
        // discover_peers keeps the 2-level file for syncing — its history
        // is not yet absorbed. The warning must NOT say "safe to delete".
        use crate::util::{SyncDirEntry, SyncEntryKind, SyncLayout};
        use std::path::PathBuf;

        let did = "d7bc68e7-aaaa-bbbb-cccc-dddddddddddd";
        let two_level = SyncDirEntry {
            path: PathBuf::from(format!("/sync/{did}/test.db")),
            db_path: Some(PathBuf::from(format!("/sync/{did}/test.db"))),
            db_size: Some(1_200_000_000), // ~1.19 GB — the real-world case from #689
            layout: Some(SyncLayout::TwoLevel),
            kind: SyncEntryKind::Peer,
            hostname_folder: None,
            device_id: Some(did.to_string()),
            not_visible_to_daemon: None,
        };
        let three_level = SyncDirEntry {
            path: PathBuf::from(format!("/sync/my-host/{did}/test.db")),
            db_path: Some(PathBuf::from(format!("/sync/my-host/{did}/test.db"))),
            db_size: Some(273_000_000), // smaller — history not yet absorbed
            layout: Some(SyncLayout::ThreeLevel),
            kind: SyncEntryKind::Peer,
            hostname_folder: Some("my-host".to_string()),
            device_id: Some(did.to_string()),
            not_visible_to_daemon: None,
        };

        let inspected: Vec<(SyncDirEntry, Option<Result<crate::util::DbInspect, String>>)> =
            vec![(two_level, None), (three_level, None)];

        let warnings =
            collect_warnings(&inspected, None, &HashSet::new(), false, "", Some("local"));
        let joined = warnings.join("\n");
        assert!(
            joined.contains("peer's daemon"),
            "must explain that the peer's staging db may still be live: {joined}"
        );
        assert!(
            joined.contains("do NOT delete"),
            "unsafe case must say do NOT delete: {joined}"
        );
        assert!(
            !joined.contains("safe to delete"),
            "unsafe case must not say safe to delete: {joined}"
        );
        assert!(
            joined.contains("1.1 GB") || joined.contains("1.2 GB"),
            "warning must include size: {joined}"
        );
    }

    #[test]
    fn collect_warnings_own_two_level_staging_is_not_orphaned() {
        // #887: the daemon stages at the 2-level path while plain `aw-sync
        // sync` writes the 3-level layout, so this device's own 2-level db is
        // live even when an equal-size 3-level entry exists.
        use crate::util::{SyncDirEntry, SyncEntryKind, SyncLayout};
        use std::path::PathBuf;

        let did = "d7bc68e7-aaaa-bbbb-cccc-dddddddddddd";
        let entry = |path: String, layout, folder: Option<&str>| SyncDirEntry {
            path: PathBuf::from(&path),
            db_path: Some(PathBuf::from(&path)),
            db_size: Some(200_000_000),
            layout: Some(layout),
            kind: SyncEntryKind::OwnStaging,
            hostname_folder: folder.map(str::to_string),
            device_id: Some(did.to_string()),
            not_visible_to_daemon: Some("own device_id, excluded from pull".to_string()),
        };
        let inspected: Vec<(SyncDirEntry, Option<Result<crate::util::DbInspect, String>>)> = vec![
            (
                entry(format!("/sync/{did}/test.db"), SyncLayout::TwoLevel, None),
                None,
            ),
            (
                entry(
                    format!("/sync/my-host/{did}/test.db"),
                    SyncLayout::ThreeLevel,
                    Some("my-host"),
                ),
                None,
            ),
        ];

        let warnings = collect_warnings(&inspected, None, &HashSet::new(), false, "", Some(did));
        let joined = warnings.join("\n");
        assert!(
            !joined.contains("safe to delete") && !joined.contains("orphaned 2-level"),
            "own daemon staging db must not be called orphaned/safe to delete: {joined}"
        );
        assert!(
            joined.contains("do NOT delete") && joined.contains("aw-sync daemon"),
            "own 2-level db must be explained as the daemon's live staging: {joined}"
        );
        assert!(
            !joined.contains("while the daemon runs")
                && joined.contains("even while the daemon is stopped"),
            "stopping the daemon must not imply deletion is safe: {joined}"
        );
    }

    #[test]
    fn collect_warnings_unknown_device_never_recommends_deletion() {
        let root = tempfile::tempdir().unwrap();
        let did = "d7bc68e7-aaaa-bbbb-cccc-dddddddddddd";
        let two = root.path().join(did);
        let three = root.path().join("my-host").join(did);
        std::fs::create_dir_all(&two).unwrap();
        std::fs::create_dir_all(&three).unwrap();
        std::fs::write(two.join("test.db"), b"db").unwrap();

        // Without a local device ID, scan_sync_dir classifies even our own
        // staging db as a peer. Exercise both equal and larger 3-level copies.
        for contents in [b"db".as_slice(), b"larger db".as_slice()] {
            std::fs::write(three.join("test.db"), contents).unwrap();
            let inspected: Vec<_> = scan_sync_dir(root.path(), None)
                .unwrap()
                .into_iter()
                .map(|entry| (entry, None))
                .collect();
            assert!(inspected.iter().all(|(e, _)| e.kind == SyncEntryKind::Peer));
            let joined =
                collect_warnings(&inspected, None, &HashSet::new(), false, "", None).join("\n");
            assert!(
                !joined.contains("safe to delete") && !joined.contains("orphaned 2-level"),
                "unknown ownership must not allow deletion advice: {joined}"
            );
            assert!(
                joined.contains("local device_id is unknown") && joined.contains("do NOT delete"),
                "must explain why cleanup advice is withheld: {joined}"
            );
        }
    }

    #[test]
    fn collect_warnings_no_orphan_warning_for_two_level_only() {
        // A pure 2-level layout (no 3-level successor) should not fire the
        // orphaned warning — the 2-level db is the legitimate staging db.
        use crate::util::{SyncDirEntry, SyncEntryKind, SyncLayout};
        use std::path::PathBuf;

        let did = "d7bc68e7-aaaa-bbbb-cccc-dddddddddddd";
        let two_level = SyncDirEntry {
            path: PathBuf::from(format!("/sync/{did}/test.db")),
            db_path: Some(PathBuf::from(format!("/sync/{did}/test.db"))),
            db_size: Some(100_000_000),
            layout: Some(SyncLayout::TwoLevel),
            kind: SyncEntryKind::OwnStaging,
            hostname_folder: None,
            device_id: Some(did.to_string()),
            not_visible_to_daemon: Some("own device_id, excluded from pull".to_string()),
        };

        let inspected: Vec<(SyncDirEntry, Option<Result<crate::util::DbInspect, String>>)> =
            vec![(two_level, None)];

        let warnings = collect_warnings(&inspected, None, &HashSet::new(), false, "", Some(did));
        let joined = warnings.join("\n");
        assert!(
            !joined.contains("orphaned"),
            "must not warn about orphan when no 3-level successor exists: {joined}"
        );
    }

    #[test]
    fn collect_warnings_names_a_database_with_an_event_in_the_future() {
        let warnings_for = |newest: DateTime<Utc>| {
            let entry = SyncDirEntry {
                path: "/sync/dev/sync.db".into(),
                db_path: Some("/sync/dev/sync.db".into()),
                db_size: Some(1),
                layout: Some(SyncLayout::TwoLevel),
                kind: SyncEntryKind::OwnStaging,
                hostname_folder: None,
                device_id: Some("dev".to_string()),
                not_visible_to_daemon: None,
            };
            let info = DbInspect {
                hostname: Some("laptop".to_string()),
                bucket_count: 1,
                event_count: 1,
                newest_event: Some(newest),
                buckets: vec![],
            };
            collect_warnings(
                &[(entry, Some(Ok(info)))],
                None,
                &HashSet::new(),
                false,
                "",
                None,
            )
        };

        // An AFK event may end a few minutes ahead.
        assert!(warnings_for(Utc::now() + Duration::hours(1)).is_empty());
        let warnings = warnings_for(Utc::now() + Duration::days(365));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("in the future"), "{}", warnings[0]);
    }

    #[test]
    fn own_damaged_file_is_named_before_and_after_it_is_moved_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for db in ["me/dev-me", "peer/dev-peer"] {
            std::fs::create_dir_all(root.join(db)).unwrap();
            std::fs::write(root.join(db).join("sync.db"), [7; 9000]).unwrap();
        }
        let warnings = || {
            let inspected: Vec<_> = scan_sync_dir(root, Some("dev-me"))
                .unwrap()
                .into_iter()
                .map(|entry| {
                    // 9000 bytes of 7 is no database, so reading either file fails.
                    let unreadable = || Err("file is not a database".to_string());
                    let peek = entry.db_path.as_ref().map(|_| unreadable());
                    (entry, peek)
                })
                .collect();
            own_damage_warnings(&inspected, "dev-me")
        };

        // Only our own file: the damaged one of the peer is not ours to report as such.
        let before = warnings();
        assert_eq!(before.len(), 1, "{before:?}");
        assert!(before[0].contains("is damaged"), "{before:?}");
        assert!(before[0].contains("dev-me"), "{before:?}");
        // A push only reads the schema, so damage deep in pages it never reads
        // does not fail it. The warning must not promise a repair that only an
        // incomplete push triggers; it must tell the user what they can do.
        assert!(before[0].contains("delete the file"), "{before:?}");
        assert!(!before[0].contains("next pass that writes"), "{before:?}");

        let own_dir = root.join("me/dev-me");
        crate::staging::set_aside_damaged(&own_dir, false).unwrap();
        let after = warnings();
        assert_eq!(after.len(), 1, "{after:?}");
        assert!(after[0].contains("sync.db.damaged-"), "{after:?}");

        std::fs::remove_file(&damaged_copies(&own_dir)[0]).unwrap();
        assert!(warnings().is_empty());
    }

    #[test]
    fn build_imported_origins_ignores_buckets_without_origin_markers() {
        let mut local_buckets = HashMap::new();
        local_buckets.insert(
            "aw-watcher-window".to_string(),
            bucket_with_origin("aw-watcher-window", "local-host", None),
        );

        let imported_origins = build_imported_origins(&local_buckets);

        assert!(imported_origins.is_empty());
    }

    fn own_staging_with_newest(
        newest: DateTime<Utc>,
    ) -> (SyncDirEntry, Option<Result<DbInspect, String>>) {
        use std::path::PathBuf;
        let did = "d7bc68e7-aaaa-bbbb-cccc-dddddddddddd";
        let own = SyncDirEntry {
            path: PathBuf::from(format!("/sync/my-host/{did}/sync.db")),
            db_path: Some(PathBuf::from(format!("/sync/my-host/{did}/sync.db"))),
            db_size: Some(1_000),
            layout: Some(SyncLayout::ThreeLevel),
            kind: SyncEntryKind::OwnStaging,
            hostname_folder: Some("my-host".to_string()),
            device_id: Some(did.to_string()),
            not_visible_to_daemon: None,
        };
        let info = DbInspect {
            hostname: Some("my-host".to_string()),
            bucket_count: 1,
            event_count: 1,
            newest_event: Some(newest),
            buckets: vec![],
        };
        (own, Some(Ok(info)))
    }

    fn publishing_warnings(
        staging_newest: DateTime<Utc>,
        local_newest: DateTime<Utc>,
    ) -> Vec<String> {
        collect_warnings(
            &[own_staging_with_newest(staging_newest)],
            Some(&local_newest),
            &HashSet::new(),
            false,
            "",
            Some("local"),
        )
        .into_iter()
        .filter(|w| w.contains("may not be publishing"))
        .collect()
    }

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn collect_warnings_no_publishing_warning_right_after_push() {
        // Issue #928 case 1: a watcher heartbeat 5 s after a successful push.
        let pushed_until = ts("2026-12-04T10:00:00Z");
        let warnings =
            publishing_warnings(pushed_until, pushed_until + chrono::Duration::seconds(5));
        assert!(warnings.is_empty(), "healthy device warned: {warnings:?}");
    }

    #[test]
    fn collect_warnings_still_warns_when_publishing_stalled() {
        // The case the warning exists for: own data far ahead of the last push.
        let pushed_until = ts("2026-12-04T10:00:00Z");
        let warnings = publishing_warnings(pushed_until, pushed_until + chrono::Duration::hours(3));
        assert_eq!(
            warnings.len(),
            1,
            "stalled device not flagged: {warnings:?}"
        );
    }

    #[test]
    fn own_local_newest_ignores_imported_peer_buckets() {
        // Issue #928 case 2: a peer imported after it was active more recently
        // than this device. Push never exports its bucket, so it must not count.
        let mut own = bucket_with_origin("aw-watcher-window_my-host", "my-host", None);
        own.metadata.end = Some(ts("2026-12-04T10:00:00Z"));
        let mut peer = bucket_with_origin(
            "aw-watcher-window_phone-synced-from-phone",
            "my-host",
            Some("phone"),
        );
        peer.metadata.end = Some(ts("2026-12-04T15:00:00Z"));
        let local_buckets: HashMap<String, Bucket> =
            [own, peer].into_iter().map(|b| (b.id.clone(), b)).collect();

        let newest = own_local_newest(&local_buckets).expect("own bucket has an end");

        assert_eq!(newest, ts("2026-12-04T10:00:00Z"));
        assert!(publishing_warnings(ts("2026-12-04T10:00:00Z"), newest).is_empty());
    }
}
