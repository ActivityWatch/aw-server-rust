/// Basic syncing for ActivityWatch
/// Based on: https://github.com/ActivityWatch/aw-server/pull/50
///
/// This does not handle any direct peer interaction/connections/networking, it works as a "bring your own folder synchronizer".
///
/// It manages a sync-folder by syncing the aw-server datastore with a copy/staging datastore in the folder (one for each host).
/// The sync folder is then synced with remotes using Syncthing/Dropbox/whatever.
extern crate chrono;
extern crate reqwest;
extern crate serde_json;

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use aw_client_rust::blocking::AwClient;
use chrono::{DateTime, Duration, Utc};

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};

use crate::accessmethod::AccessMethod;
use crate::report::{BucketReport, PeerReport};
use crate::util::{
    find_remotes_nonlocal_selection, list_remote_dbs, select_remote_dbs_detailed, RemoteDb,
};

pub use crate::report::{SyncMode, SyncReport};

#[derive(Debug)]
pub struct SyncSpec {
    /// Path of sync folder
    pub path: PathBuf,
    /// Path of sync db
    /// If None, will use all
    pub path_db: Option<PathBuf>,
    /// Bucket IDs to sync
    pub buckets: Option<Vec<String>>,
    /// Start of time range to sync
    pub start: Option<DateTime<Utc>>,
    /// Delete destination rows the source no longer has (owner-originated
    /// deletions). Off by default: absence inside the lookback window cannot
    /// distinguish a deliberate deletion from a source restored from an older
    /// backup, and pruning then drops activity the destination may hold the
    /// only copy of. Edits and historical repair do not depend on this.
    pub prune_deletions: bool,
}

impl Default for SyncSpec {
    fn default() -> Self {
        // TODO: Better default path
        let path = Path::new("/tmp/aw-sync").to_path_buf();
        SyncSpec {
            path,
            path_db: None,
            buckets: None,
            start: None,
            prune_deletions: false,
        }
    }
}

/// Discover all sync peers reachable from `sync_root`, excluding `own_device_id`.
///
/// Unions the 3-level Android/new-desktop walker (`list_remote_dbs`) with the
/// 2-level legacy-desktop walker (`find_remotes_nonlocal_selection`), then
/// deduplicates by device_id keeping the largest file per device
/// (`select_remote_dbs_detailed`).  Called by `sync_run` when `path_db` is
/// `None` (daemon / root call) and by the regression tests so both exercise the
/// same production path.
pub(crate) fn discover_peers(
    sync_root: &Path,
    own_device_id: &str,
) -> Result<crate::util::RemoteSelection, Box<dyn Error>> {
    let mut all_dbs: Vec<RemoteDb> = list_remote_dbs(sync_root)?
        .into_iter()
        .filter(|db| db.device_id != own_device_id)
        .collect();
    let two_level = find_remotes_nonlocal_selection(sync_root, own_device_id, None)?;
    all_dbs.extend(two_level.selected);
    all_dbs.extend(two_level.skipped.into_iter().map(|s| s.db));
    Ok(select_remote_dbs_detailed(all_dbs))
}

/// Performs a single sync pass and returns what it did.
///
/// A `Ok` report is complete. On error, a partial report (failed peer, any
/// peers already imported) is persisted so `aw-sync status` can show the
/// failure without the process having to stay alive.
pub fn sync_run(
    client: &AwClient,
    sync_spec: &SyncSpec,
    mode: SyncMode,
) -> Result<SyncReport, Box<dyn Error>> {
    let mut report = SyncReport::new(mode);
    let info = client.get_info()?;

    // FIXME: Here it is assumed that the device_id for the local server is the one used by
    // aw-server-rust, which is not necessarily true (aw-server-python has seperate device_id).
    // Therefore, this may sometimes fail to pick up the correct local datastore.
    let device_id = info.device_id.as_str();

    // FIXME: Bad device_id assumption?
    // Only stage a local db when this pass actually pushes. Pull-only
    // `sync_run` is how `sync_wrapper::pull` walks a *peer's* host folder;
    // creating `{peer_host}/{our_device_id}/sync.db` there breaks the
    // "each device only writes files it owns" invariant (see
    // ActivityWatch/aw-server-rust#682).
    let ds_localremote = maybe_setup_local_remote(sync_spec.path.as_path(), device_id, mode)?;

    // Peer discovery: union 3-level (Android / new desktop layout) and
    // 2-level (legacy desktop) walkers so the daemon finds the same peers
    // that `pull_all` and `aw-sync status` report.
    //
    // When a specific path_db is provided (sync_wrapper::pull, which passes a
    // peer's host folder + the exact db file), stay on the 2-level path — the
    // path is already a host subdirectory, not the sync root, so list_remote_dbs
    // would walk into grandchildren and find nothing useful.
    let selection = if sync_spec.path_db.is_none() {
        discover_peers(sync_spec.path.as_path(), device_id)?
    } else {
        find_remotes_nonlocal_selection(
            sync_spec.path.as_path(),
            device_id,
            sync_spec.path_db.as_ref(),
        )?
    };
    let remote_dbfiles: Vec<_> = selection.selected.iter().map(|d| d.path.clone()).collect();

    // Log if remotes found
    // TODO: Only log remotes of interest
    if !remote_dbfiles.is_empty() {
        info!(
            "Found {} remote db files: {:?}",
            remote_dbfiles.len(),
            remote_dbfiles
        );
    }

    // Finding zero peers in a configured sync dir is the interesting case —
    // ActivityWatch/aw-server-rust#682 / #695. Do not stay silent: keep the
    // warnings on the report, not just in the log.
    if mode == SyncMode::Pull || mode == SyncMode::Both {
        report.capture_warnings(crate::util::pull_discovery_warnings(
            sync_spec.path.as_path(),
            Some(device_id),
            &remote_dbfiles,
        ));
        for skipped in &selection.skipped {
            report.peers.push(PeerReport::skipped(
                skipped.db.device_id.clone(),
                skipped.db.hostname.clone(),
                skipped.db.path.clone(),
                skipped.reason.clone(),
            ));
        }
    }

    // Peer files are opened read-only: never migrate, never flip WAL
    // (ActivityWatch/aw-server-rust#693). Version mismatch is skipped, not fatal —
    // but it must be *visible*: record it on the report so status/JNI do not
    // present an all-incompatible pass as a clean empty one.
    // A single unreadable db must not abort the pass
    // (ActivityWatch/aw-server-rust#688): record it and keep walking; only a
    // total open failure is fatal.
    // Peer datastores are only needed for pulling: a Push-only pass must not
    // open (or abort on) peer databases at all — pushing only uses the local
    // staging datastore, and unreadable/incompatible peers would otherwise
    // block or silently taint a push pass.
    let mut ds_remotes = Vec::new();
    if mode == SyncMode::Pull || mode == SyncMode::Both {
        match open_peer_datastores(&selection.selected, &mut report, true) {
            Ok(opened) => ds_remotes = opened,
            Err(e) => {
                report.finish();
                crate::report::persist_last_report_warn(&report);
                close_opened_datastores(&ds_remotes, &ds_localremote);
                return Err(e.into());
            }
        }
    }

    if !ds_remotes.is_empty() {
        info!(
            "Found {} remote datastores: {:?}",
            ds_remotes.len(),
            ds_remotes.iter().map(|(_, ds)| ds).collect::<Vec<_>>()
        );
    }

    // Pull
    if mode == SyncMode::Pull || mode == SyncMode::Both {
        info!("Pulling...");
        let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> = ds_remotes
            .iter()
            .map(|(db, ds)| (db, ds as &dyn AccessMethod))
            .collect();
        if let Err(e) = pull_from_remotes(&remotes, client, sync_spec, &mut report, true) {
            report.finish();
            crate::report::persist_last_report_warn(&report);
            close_opened_datastores(&ds_remotes, &ds_localremote);
            return Err(e.into());
        }
    }

    // Push local server buckets to sync folder
    if let Some(ds_local) = &ds_localremote {
        info!("Pushing...");
        match sync_datastores(client, ds_local, true, Some(device_id), sync_spec) {
            Ok(buckets) => report.pushed = buckets,
            Err(e) => {
                report.record_push_failure(&e);
                report.finish();
                crate::report::persist_last_report_warn(&report);
                close_opened_datastores(&ds_remotes, &ds_localremote);
                return Err(e.into());
            }
        }
    }

    // Close open database connections
    close_opened_datastores(&ds_remotes, &ds_localremote);

    // Dropping also works to close the database connections, weirdly enough.
    // Probably because once the database is dropped, the thread will stop,
    // and then the Connection will be dropped, which closes the connection.
    std::mem::drop(ds_remotes);
    std::mem::drop(ds_localremote);

    // NOTE: Will fail if db connections not closed (as it will open them again)
    //list_buckets(&client, sync_spec.path.as_path());

    report.finish();
    Ok(report)
}

/// Stop datastore worker threads. Drop alone does not wait for the sqlite
/// lock; the success path already called `close()` for that reason. Error
/// returns must do the same or a long-lived daemon can leak connections
/// across failed passes.
fn close_opened_datastores(
    ds_remotes: &[(crate::util::RemoteDb, Datastore)],
    ds_localremote: &Option<Datastore>,
) {
    for (_, ds_from) in ds_remotes {
        ds_from.close();
    }
    if let Some(ds) = ds_localremote {
        ds.close();
    }
}

#[allow(dead_code)]
pub fn list_buckets(client: &AwClient) -> Result<(), Box<dyn Error>> {
    let sync_directory = crate::dirs::get_sync_dir().map_err(|_| "Could not get sync dir")?;
    let sync_directory = sync_directory.as_path();
    let info = client.get_info()?;

    // FIXME: Incorrect device_id assumption?
    let device_id = info.device_id.as_str();
    let ds_localremote = setup_local_remote(sync_directory, device_id)?;

    let remote_dbfiles = crate::util::find_remotes_nonlocal(sync_directory, device_id, None)?;
    info!("Found remotes: {:?}", remote_dbfiles);

    let mut ds_remotes = Vec::new();
    for path in &remote_dbfiles {
        if let OpenedPeer::Ready(ds) = open_peer_datastore(path)? {
            ds_remotes.push(ds);
        }
    }

    log_buckets(client)?;
    log_buckets(&ds_localremote)?;
    for ds_from in &ds_remotes {
        log_buckets(ds_from)?;
    }

    Ok(())
}

fn maybe_setup_local_remote(
    path: &Path,
    device_id: &str,
    mode: SyncMode,
) -> Result<Option<Datastore>, Box<dyn Error>> {
    if mode == SyncMode::Push || mode == SyncMode::Both {
        Ok(Some(setup_local_remote(path, device_id)?))
    } else {
        // `get_sync_dir()` is path construction only. Push/Both used to create
        // the root as a side effect of staging; pull-only still needs the root
        // so `find_remotes` does not NotFound (advanced CLI / pull-only daemon
        // on a fresh machine). Do not create `{path}/{device_id}/`.
        fs::create_dir_all(path)?;
        Ok(None)
    }
}

fn setup_local_remote(path: &Path, device_id: &str) -> Result<Datastore, Box<dyn Error>> {
    // FIXME: Don't run twice if already exists
    fs::create_dir_all(path)?;

    let remotedir = path.join(device_id);
    fs::create_dir_all(&remotedir)?;

    let dbfile = local_staging_db_path(&remotedir)?;

    // Print a message if dbfile doesn't already exist
    if !dbfile.exists() {
        info!("Creating new database file: {}", dbfile.display());
    }

    let ds_localremote = create_datastore(&dbfile)?;
    Ok(ds_localremote)
}

fn local_staging_db_path(remotedir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let legacy = remotedir.join("test.db");
    let current = remotedir.join("sync.db");

    if legacy.exists() && current.exists() {
        // Both names present: leave BOTH databases and their sidecars untouched.
        // Two main files coexisting does not prove an interrupted migration — a
        // completed rename removes test.db — so adopting test.db's `-wal`/`-shm`
        // onto sync.db could attach frames written against test.db's page layout
        // and corrupt the database (ActivityWatch/aw-server-rust#800). Manual
        // recovery: checkpoint test.db, then remove it once its writes are
        // confirmed present in sync.db. If test.db looks like the one holding
        // the data, surface it instead of dropping it silently.
        let legacy_len = fs::metadata(&legacy).map(|m| m.len()).unwrap_or(0);
        let current_len = fs::metadata(&current).map(|m| m.len()).unwrap_or(0);
        warn!(
            "Both {} and {} exist; using sync.db and leaving test.db and its sidecars \
             untouched for manual inspection",
            current.display(),
            legacy.display(),
        );
        if legacy_len > current_len {
            warn!(
                "test.db is larger than sync.db ({} vs {} bytes); if sync.db is a \
                 placeholder, checkpoint and reconcile test.db manually before deleting it",
                legacy_len, current_len,
            );
        }
        return Ok(current);
    }

    if legacy.exists() {
        // Move the SQLite sidecars BEFORE the main database. Renaming the main
        // file first would open a window where sync.db exists but its WAL is
        // still named test.db-wal; a reader could then create sync.db-wal and
        // the legacy frames would be skipped or, worse, a later run could adopt
        // an orphaned test.db-wal that belongs to a *deleted* database onto
        // sync.db and corrupt it. With this ordering a crash at any point leaves
        // the sidecars associated with the database being renamed, so the next
        // run simply completes the rename, and a leftover test.db-* sidecar with
        // no test.db is always a stale orphan that we must NOT adopt.
        for suffix in ["-wal", "-shm"] {
            let legacy_sidecar = remotedir.join(format!("test.db{suffix}"));
            let current_sidecar = remotedir.join(format!("sync.db{suffix}"));
            if legacy_sidecar.exists() && !current_sidecar.exists() {
                if let Err(e) = fs::rename(&legacy_sidecar, &current_sidecar) {
                    // Lost the race to a concurrent run: fine only if the
                    // source is actually gone.
                    if legacy_sidecar.exists() {
                        return Err(e.into());
                    }
                    info!(
                        "Legacy sidecar {} was already moved by a concurrent run",
                        legacy_sidecar.display()
                    );
                }
            }
        }

        match fs::rename(&legacy, &current) {
            Ok(()) => info!(
                "Renamed legacy staging database {} to {}",
                legacy.display(),
                current.display(),
            ),
            // `rename` is atomic; a concurrent push run may have renamed the
            // same file first, so a vanished source is benign, not an error
            // (ActivityWatch/aw-server-rust#800).
            Err(_) if !legacy.exists() => info!(
                "Legacy staging database {} was already renamed by a concurrent run",
                legacy.display()
            ),
            Err(e) => return Err(e.into()),
        }
    } else if current.exists() {
        // No legacy main database, but a `test.db-*` sidecar may remain. We
        // cannot tell whether it belongs to an interrupted rename of sync.db or
        // to a `test.db` that was deleted, and adopting it could attach frames
        // written against a different page layout. Leave it and warn.
        for suffix in ["-wal", "-shm"] {
            let legacy_sidecar = remotedir.join(format!("test.db{suffix}"));
            if legacy_sidecar.exists() {
                warn!(
                    "Found orphaned {} while {} exists; leaving it untouched for manual \
                     inspection",
                    legacy_sidecar.display(),
                    current.display(),
                );
            }
        }
    }

    Ok(current)
}

/// Open (or create) the sqlite datastore at `path`.
///
/// `Datastore::new` takes a `String`, so a non-UTF-8 path cannot be passed
/// through faithfully. Report that as an error rather than unwrapping (a panic
/// here aborts the app on Android, aw-android#220) and rather than lossily
/// converting it, which would silently open a *different* file than the caller
/// asked for.
pub fn create_datastore(path: &Path) -> Result<Datastore, String> {
    let pathstr = utf8_db_path(path)?;
    Ok(Datastore::new(pathstr.to_string(), false))
}

/// Open a *peer* database for pull: read-only, no migration, no WAL sidecars.
///
/// Returns `OpenedPeer::Incompatible` when `user_version` does not match this
/// binary so the caller can skip that peer and keep walking, keeping the
/// version-mismatch reason for reporting (ActivityWatch/aw-server-rust#693).
enum OpenedPeer {
    Ready(Datastore),
    Incompatible(String),
}

fn open_peer_datastore(path: &Path) -> Result<OpenedPeer, String> {
    let pathstr = utf8_db_path(path)?;
    match Datastore::open_read_only(pathstr.to_string()) {
        Ok(ds) => Ok(OpenedPeer::Ready(ds)),
        Err(DatastoreError::OldDbVersion(msg)) => {
            warn!("Skipping peer db {}: {msg}", path.display());
            Ok(OpenedPeer::Incompatible(msg))
        }
        Err(e) => Err(format!(
            "Failed to open remote db {}: {e:?}",
            path.display()
        )),
    }
}

/// Open each discovered peer db, skipping unreadable ones.
///
/// A single unreadable peer is recorded (when `record_peers`) and skipped, not
/// fatal (ActivityWatch/aw-server-rust#688). Only a total open failure — every
/// discovered peer failed to open, none usable — is `Err`, so a broken folder
/// is not reported as a clean empty pass.
fn open_peer_datastores(
    selected: &[RemoteDb],
    report: &mut SyncReport,
    record_peers: bool,
) -> Result<Vec<(RemoteDb, Datastore)>, String> {
    let mut opened: Vec<(RemoteDb, Datastore)> = Vec::new();
    let mut failures = 0usize;
    let mut last_err: Option<String> = None;
    for db in selected {
        match open_peer_datastore(&db.path) {
            Ok(OpenedPeer::Ready(ds)) => opened.push((db.clone(), ds)),
            Ok(OpenedPeer::Incompatible(msg)) => {
                if record_peers {
                    report.peers.push(PeerReport::skipped(
                        db.device_id.clone(),
                        db.hostname.clone(),
                        db.path.clone(),
                        format!("incompatible database version: {msg}"),
                    ));
                }
            }
            Err(e) => {
                warn!("Skipping unreadable peer db {}: {e}", db.path.display());
                failures += 1;
                last_err = Some(e.clone());
                if record_peers {
                    report.peers.push(PeerReport::failed(
                        db.device_id.clone(),
                        db.hostname.clone(),
                        db.path.clone(),
                        e.clone(),
                    ));
                }
            }
        }
    }
    if opened.is_empty() && failures > 0 {
        return Err(format!(
            "all {failures} discovered peers failed to open; last error: {}",
            last_err.as_deref().unwrap_or("unknown")
        ));
    }
    Ok(opened)
}

/// Pull each remote independently so a broken peer does not abort the pass
/// (ActivityWatch/aw-server-rust#688). Partial failure is recorded (when
/// `record_peers`) and non-fatal; total failure (every remote failed, none
/// succeeded) is still Err so a down destination is not reported as success.
fn pull_from_remotes(
    remotes: &[(&RemoteDb, &dyn AccessMethod)],
    dest: &dyn AccessMethod,
    sync_spec: &SyncSpec,
    report: &mut SyncReport,
    record_peers: bool,
) -> Result<(), String> {
    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut last_err: Option<String> = None;
    for (db, ds_from) in remotes {
        attempted += 1;
        match sync_datastores(*ds_from, dest, false, None, sync_spec) {
            Ok(buckets) => {
                succeeded += 1;
                if record_peers {
                    report.peers.push(PeerReport::imported(
                        db.device_id.clone(),
                        db.hostname.clone(),
                        db.path.clone(),
                        buckets,
                    ));
                }
            }
            Err(e) => {
                warn!("Skipping peer {}: {e}", db.hostname);
                last_err = Some(e.clone());
                if record_peers {
                    report.peers.push(PeerReport::failed(
                        db.device_id.clone(),
                        db.hostname.clone(),
                        db.path.clone(),
                        e.clone(),
                    ));
                }
            }
        }
    }
    if attempted > 0 && succeeded == 0 {
        return Err(format!(
            "all {attempted} peers failed; last error: {}",
            last_err.as_deref().unwrap_or("unknown")
        ));
    }
    Ok(())
}

fn utf8_db_path(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("Sync database path is not valid UTF-8: {}", path.display()))
}

/// Sanitize a device hostname so it is a legal bucket hostname and a stable
/// sync-ID suffix.
///
/// Must stay byte-identical to aw-android's `sanitizeDeviceHostname`
/// (`mobile/src/main/java/net/activitywatch/android/DeviceHostname.kt`):
/// trim, lowercase, replace `[^a-z0-9_-]+` with `_`, trim `_`. Empty result
/// becomes `"unknown"`.
///
/// Divergence here forks destination buckets the day Android migrates its
/// hostname column (ActivityWatch/aw-android#272) onto a different
/// `-synced-from-` ID (ActivityWatch/activitywatch#1373).
pub fn sanitize_hostname(raw: &str) -> String {
    let value = raw.trim();
    if value.is_empty() {
        return "unknown".to_string();
    }
    let lower = value.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut in_run = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Returns the sync-destination bucket for a given bucket, creates it if it doesn't exist.
///
/// Returns an error rather than panicking on a datastore failure or on bucket
/// metadata of an unexpected shape: this runs inside a JNI call on Android,
/// where an unwind out of the `extern "C"` frame aborts the app
/// (ActivityWatch/aw-android#220).
fn get_or_create_sync_bucket(
    bucket_from: &Bucket,
    ds_to: &dyn AccessMethod,
    is_push: bool,
) -> Result<Bucket, String> {
    // On pull/import: derive the origin from $aw.sync.origin metadata (preferred) or the
    // hostname (legacy fallback for buckets that predate the metadata field).  On push-staging
    // the bucket keeps its original ID and we do NOT stamp $aw.sync.origin — staging copies
    // should not look like synced-from-remote buckets.
    let (new_id, sync_origin) = if is_push {
        (bucket_from.id.clone(), None)
    } else {
        // `split` always yields at least one item, so this cannot be None.
        let orig_bucketid = bucket_from
            .id
            .split("-synced-from-")
            .next()
            .unwrap_or(bucket_from.id.as_str());
        let origin = match bucket_from.data.get("$aw.sync.origin") {
            Some(value) => value.as_str().map(str::to_string).ok_or_else(|| {
                format!(
                    "Bucket '{}' has a non-string $aw.sync.origin: {}",
                    bucket_from.id, value
                )
            })?,
            None => bucket_from.hostname.clone(),
        };
        (
            format!("{orig_bucketid}-synced-from-{origin}"),
            Some(origin),
        )
    };

    // Look up the unsanitized ID first.  Any device that was synced before
    // aw-android added hostname sanitization (ActivityWatch/aw-android#272) may
    // have left a local bucket whose ID and hostname contain whitespace (e.g.
    // `…-synced-from-POCO F8 Ultra`) or a case-only fork (`…-synced-from-PIXEL8`).
    // Keep using that ID to avoid a full re-import (ActivityWatch/activitywatch#1373).
    match ds_to.get_bucket(new_id.as_str()) {
        Ok(bucket) => return Ok(bucket),
        Err(DatastoreError::NoSuchBucket(_)) => {}
        Err(e) => return Err(format!("Failed to get bucket '{new_id}': {e:?}")),
    }

    // Always sanitize. DeviceHostname.kt lowercases and replaces punctuation,
    // not just whitespace — `PIXEL8` vs `pixel8` is the same fork as
    // `POCO F8 Ultra` vs `poco_f8_ultra`, just without spaces. Lookup order
    // stays *raw ID → sanitized ID*; create under the sanitized ID whenever it
    // differs from raw so Android's hostname-column migration lands on an
    // existing bucket regardless of which character class differed.
    //
    // Desktop peers with dots (`erb-m2.localdomain`) will create
    // `…-synced-from-erb-m2_localdomain` for *new* imports; existing ones are
    // found via the raw lookup. That is a display wart the `(device_id, id)`
    // identity work in ActivityWatch/activitywatch#302 removes — not a reason
    // to keep the fork open.
    let sanitized_hostname = sanitize_hostname(&bucket_from.hostname);
    let sanitized_id = if let Some(ref origin) = sync_origin {
        let orig_bucketid = bucket_from
            .id
            .split("-synced-from-")
            .next()
            .unwrap_or(bucket_from.id.as_str());
        format!("{orig_bucketid}-synced-from-{}", sanitize_hostname(origin))
    } else {
        // Push path: keep the original bucket ID; only the hostname field
        // needs to be a legal create_bucket value.
        new_id.clone()
    };
    // Android maps empty/punctuation-only names to the "unknown" sentinel.
    // Creating `-synced-from-unknown` on pull would mix every such remote
    // into one destination — the same provenance hole the
    // `hostname == "unknown"` guard in `sync_datastores` exists to close.
    // Refuse; the per-bucket warn+continue then skips this bucket.
    if !is_push
        && (sanitized_hostname == "unknown" || sanitized_id.ends_with("-synced-from-unknown"))
    {
        return Err(format!(
            "Bucket '{}' hostname sanitizes to the unknown sentinel; \
             refusing to sync it without provenance",
            bucket_from.id
        ));
    }
    if sanitized_id != new_id {
        match ds_to.get_bucket(sanitized_id.as_str()) {
            Ok(bucket) => return Ok(bucket),
            Err(DatastoreError::NoSuchBucket(_)) => {}
            Err(e) => return Err(format!("Failed to get bucket '{sanitized_id}': {e:?}")),
        }
    }

    // Pre-#697 origin-based fallback (ActivityWatch/aw-server-rust#707):
    // Both exact lookups missed.  A desktop that imported the peer before
    // ActivityWatch/aw-server-rust#697 landed holds the raw hostname from that
    // day (e.g. `…-synced-from-POCO F8 Ultra`) with `$aw.sync.origin` set to
    // that same raw value.  After ActivityWatch/aw-android#273 migrates the
    // phone's staging hostname to `poco_f8_ultra`, first-hand buckets carry no
    // `$aw.sync.origin`, so both lookups above miss and the whole history gets
    // re-imported.  Scan the destination's -synced-from- buckets for one whose
    // base ID matches and whose `$aw.sync.origin` sanitizes to the same target.
    if !is_push {
        let target_base = bucket_from
            .id
            .split("-synced-from-")
            .next()
            .unwrap_or(bucket_from.id.as_str());
        let target_sanitized = sanitize_hostname(
            sync_origin
                .as_deref()
                .unwrap_or(bucket_from.hostname.as_str()),
        );
        let all_dest = ds_to
            .get_buckets()
            .map_err(|e| format!("Failed to list dest buckets for origin scan: {e:?}"))?;
        let mut candidates: Vec<Bucket> = all_dest
            .into_values()
            .filter(|b| {
                let b_base = b.id.split("-synced-from-").next().unwrap_or(&b.id);
                if b_base != target_base {
                    return false;
                }
                // $aw.sync.origin must be present and sanitize to the same value.
                b.data
                    .get("$aw.sync.origin")
                    .and_then(|v| v.as_str())
                    .map(|s| sanitize_hostname(s) == target_sanitized)
                    .unwrap_or(false)
            })
            .collect();
        match candidates.len() {
            0 => {} // fall through to create a new bucket
            1 => {
                let found = candidates.remove(0);
                info!(
                    "   ↩  Reusing pre-#697 bucket '{}' for '{}'",
                    found.id, bucket_from.id
                );
                return Ok(found);
            }
            n => {
                // Two distinct pre-#697 buckets share the same sanitized origin —
                // ambiguous.  Refuse rather than silently merging distinct histories
                // (ActivityWatch/aw-server-rust#697 :368).
                let ids: Vec<&str> = candidates.iter().map(|b| b.id.as_str()).collect();
                return Err(format!(
                    "Cannot resolve destination for '{}': {n} pre-#697 buckets share \
                     sanitized origin '{}': {ids:?}; deduplicate manually",
                    bucket_from.id, target_sanitized
                ));
            }
        }
    }

    let (final_id, final_hostname) = (sanitized_id, sanitized_hostname);

    let mut bucket_new = bucket_from.clone();
    bucket_new.id = final_id.clone();
    bucket_new.hostname = final_hostname;
    // Only stamp $aw.sync.origin on pull/import.  The derived origin already handles
    // the legacy case: hostname is used when the source bucket has no metadata field.
    if let Some(origin) = sync_origin {
        bucket_new
            .data
            .insert("$aw.sync.origin".to_string(), serde_json::json!(origin));
    } else {
        // Push path: strip any stale $aw.sync.origin that bucket_from may carry
        // (e.g. if it was previously imported by a pull).  Staging copies must
        // never look like synced-from-remote buckets.
        bucket_new.data.remove("$aw.sync.origin");
    }
    ds_to
        .create_bucket(&bucket_new)
        .map_err(|e| format!("Failed to create bucket '{final_id}': {e:?}"))?;
    ds_to
        .get_bucket(final_id.as_str())
        .map_err(|e| format!("Failed to read back bucket '{final_id}': {e:?}"))
}

/// Number of events fetched per page in the chunked-fetch loop in `sync_one`.
/// Reduced in tests so multi-page paths can be exercised with a small event count.
#[cfg(not(test))]
const BATCH_SIZE: usize = 5000;
#[cfg(test)]
const BATCH_SIZE: usize = 5;

/// How far before the resume cursor to look for owner-originated edits of
/// already-synced events (ActivityWatch/aw-android#253). Bounded so a full
/// historical bucket is never loaded into memory on Android.
const EDIT_RECONCILE_LOOKBACK: Duration = Duration::days(7);

/// Whether a bucket holds data synced from another host, rather than data
/// collected on this host.
///
/// The `-synced-from-<origin>` ID suffix is the marker, matching how
/// `get_or_create_sync_bucket` builds and parses these IDs. Note that
/// `$aw.sync.origin` cannot be used here: it is written on push-staging as well
/// as on import (see the FIXME on `sync_datastores`), so it is set on a host's
/// own exported buckets too and would make every bucket look second-hand.
///
/// `-synced-from-` is a **reserved token** in aw-sync's ID grammar, not merely a
/// convention: `get_or_create_sync_bucket` splits on it to recover the original
/// ID, so a first-hand bucket whose own ID contained it would already have that
/// ID truncated on import, independently of this check. Treating it as a marker
/// therefore adds no new failure mode. Issue #649 tracks moving provenance to
/// bucket metadata, which removes the dependency on the ID string entirely.
pub(crate) fn is_synced_bucket(bucket: &Bucket) -> bool {
    is_synced_bucket_id(&bucket.id)
}

/// [`is_synced_bucket`] for callers that only have the id (e.g. a raw sqlite peek).
#[cfg_attr(not(feature = "cli"), allow(dead_code))]
pub(crate) fn is_synced_bucket_id(id: &str) -> bool {
    id.contains("-synced-from-")
}

/// Syncs all buckets from `ds_from` to `ds_to` with `-synced` appended to the ID of the destination bucket.
///
/// Buckets that were themselves synced from another host are skipped in both
/// directions, so data is only ever exchanged first-hand.
///
/// is_push: a bool indicating if we're pushing local buckets to the sync dir
///          (as opposed to pulling from remotes)
/// src_did: source device ID
///
/// Returns an error instead of panicking: this is the step the abort in
/// ActivityWatch/aw-android#220 happens in (the sync directory and its
/// datastore are already created by the time the process dies), and on Android
/// it runs inside a JNI `extern "C"` frame where an unwind is an abort rather
/// than a caught exception.
pub fn sync_datastores(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    is_push: bool,
    src_did: Option<&str>,
    sync_spec: &SyncSpec,
) -> Result<Vec<BucketReport>, String> {
    // FIXME: "-synced" should only be appended when synced to the local database, not to the
    // staging area for local buckets.
    info!("Syncing {:?} to {:?}", ds_from, ds_to);

    let mut buckets_from: Vec<Bucket> = ds_from
        .get_buckets()
        .map_err(|e| format!("Failed to list buckets in {ds_from:?}: {e}"))?
        .iter_mut()
        // Never sync a bucket that is itself a copy synced from another host.
        // A host must only ever offer data it collected itself. Without this,
        // HOSTA's buckets reach HOSTB, are re-exported by HOSTB's next push, and
        // come back to HOSTA as `<bucket>_HOSTA-synced-from-HOSTA` — a duplicate
        // of the local bucket, so /timeline renders every event twice.
        // See https://github.com/orgs/ActivityWatch/discussions/1373
        .filter(|tup| {
            if is_synced_bucket(tup.1) {
                debug!(" - Skipping already-synced bucket '{}'", tup.1.id);
                false
            } else {
                true
            }
        })
        // Only filter buckets if specific bucket IDs are provided
        .filter(|tup| {
            let bucket = &tup.1;
            if let Some(buckets) = &sync_spec.buckets {
                // If "*" is in the buckets list or no buckets specified, sync all buckets
                if buckets.iter().any(|b_id| b_id == "*") || buckets.is_empty() {
                    true
                } else {
                    buckets.iter().any(|b_id| b_id == &bucket.id)
                }
            } else {
                // By default, sync all buckets
                true
            }
        })
        .map(|tup| {
            // TODO: Refuse to sync buckets without hostname/device ID set, or if set to 'unknown'
            if tup.1.hostname == "unknown" {
                // Only the push path carries a source device ID to substitute.
                // On pull there is none, and continuing would give the bucket a
                // `-synced-from-unknown` destination ID shared by every remote
                // with that bucket ID, mixing events from unrelated devices.
                // Refuse the sync instead (the previous code unwrapped the None
                // here, which on Android aborts the whole app).
                let did = src_did.ok_or_else(|| {
                    format!(
                        "Bucket '{}' has an unknown hostname/device ID and there is no source \
                         device ID to substitute; refusing to sync it without provenance",
                        tup.1.id
                    )
                })?;
                warn!(" ! Bucket hostname/device ID was invalid, setting to device ID/hostname");
                tup.1.hostname = did.to_string();
            }
            Ok(tup.1.clone())
        })
        .collect::<Result<Vec<Bucket>, String>>()?;

    // Log warning for buckets requested but not found
    if let Some(buckets) = &sync_spec.buckets {
        for b_id in buckets {
            if !buckets_from.iter().any(|b| b.id == *b_id) {
                error!(" ! Bucket \"{}\" not found in source datastore", b_id);
            }
        }
    }

    // Sync buckets in order of most recently updated
    buckets_from.sort_by_key(|b| b.metadata.end);

    // Partial failure is non-fatal (one bad bucket must not skip the rest).
    // Total failure must still be Err: otherwise a destination that is down
    // reports success, which is the #682 silence reintroduced via #688's skip.
    let mut buckets = Vec::with_capacity(buckets_from.len());
    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut last_err: Option<String> = None;
    for bucket_from in buckets_from {
        attempted += 1;
        let bucket_id = bucket_from.id.clone();
        let bucket_to = match get_or_create_sync_bucket(&bucket_from, ds_to, is_push) {
            Ok(b) => b,
            Err(e) => {
                warn!(" ! Skipping bucket '{}': {}", bucket_id, e);
                last_err = Some(e);
                continue;
            }
        };
        match sync_one(ds_from, ds_to, bucket_from, bucket_to, sync_spec) {
            Ok(synced) => {
                succeeded += 1;
                buckets.push(synced);
            }
            Err(e) => {
                warn!(
                    " ! Skipping sync for bucket '{bucket_id}': {e}. \
                     Destination may already contain a partial write; next pass resumes from dest newest"
                );
                last_err = Some(e);
            }
        }
    }
    if attempted > 0 && succeeded == 0 {
        return Err(format!(
            "all {attempted} buckets failed; last error: {}",
            last_err.as_deref().unwrap_or("unknown")
        ));
    }

    Ok(buckets)
}

fn event_identity(event: &Event) -> (DateTime<Utc>, i64) {
    (
        event.timestamp,
        event.duration.num_nanoseconds().unwrap_or(0),
    )
}

/// Clip-invariant event identity used by the resume-boundary dedup and by the
/// deletion reconcile.
///
/// A `get_events` call bounded at `resume` clips an event straddling the bound:
/// its returned start moves forward to the bound and its duration shrinks to
/// compensate, but its end time and payload survive unchanged. An event's end
/// is therefore the only representation that matches a clipped copy to its
/// unclipped counterpart.
fn boundary_fingerprint(event: &Event) -> (i64, String) {
    (
        (event.timestamp + event.duration).timestamp_micros(),
        serde_json::to_string(&event.data).unwrap_or_default(),
    )
}

/// Replace dest events whose timestamp+duration still exist on the source but
/// whose data changed.
///
/// WebUI/Android title edits are delete+insert at the same timestamp and
/// duration. The resume cursor starts at the destination's latest event end,
/// so those replacements are outside the incremental fetch window. Under the
/// single-writer model the source is authoritative for its own buckets, so a
/// same-identity row with different data is an owner-originated edit, not a
/// conflict. Identity includes duration so two events that share a timestamp
/// are not collapsed into one HashMap slot.
///
/// Duration-only updates of the live last event stay on the incremental
/// heartbeat path. Must run *before* that copy: a latest-event title edit is
/// also re-fetched as a start-clipped fragment, and heartbeat() refuses to
/// merge different data, which would insert a duplicate unless dest already
/// holds the new payload.
/// Returns the number of destination rows removed as owner-originated
/// deletions, so the caller can distinguish that expected shrink from the
/// incremental copy losing events.
/// What one reconcile pass removed from the destination.
#[derive(Debug, Default, Clone, Copy)]
struct ReconcileCounts {
    /// Removals net of replacement inserts: the shrink the copy invariant allows.
    net_removed: usize,
    /// Every destination row deleted, including rows replaced by an edit.
    rows_removed: usize,
}

fn reconcile_updated_events(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: &Bucket,
    bucket_to: &Bucket,
    resume_sync_at: Option<DateTime<Utc>>,
    repair_start: Option<DateTime<Utc>>,
    prune_deletions: bool,
) -> Result<ReconcileCounts, String> {
    let Some(resume) = resume_sync_at else {
        return Ok(ReconcileCounts::default());
    };
    let lookback_start = resume - EDIT_RECONCILE_LOOKBACK;

    // Bound both fetches to the lookback window ending at `resume`.
    // end=None would load every newer source event when dest is far behind,
    // exhausting Android RAM and bypassing the paginated incremental copy.
    // get_events clips to the query range; dest-latest ends at `resume`, so
    // that clip is a no-op on its (timestamp, duration) identity. Title edits
    // keep duration; duration-only updates stay on the heartbeat path. Do not
    // also cap by count — a newest-first cap silently skips older in-window
    // edits.
    //
    // Datastore errors return rather than unwrap: a panic here aborts the
    // whole pass (and on Android, the JNI frame). The per-bucket skip in
    // ActivityWatch/aw-server-rust#697 then drops this bucket, not the daemon.
    let mut source_events = ds_from.get_events(
        bucket_from.id.as_str(),
        Some(lookback_start),
        Some(resume),
        None,
    )?;
    let mut dest_events = ds_to.get_events(
        bucket_to.id.as_str(),
        Some(lookback_start),
        Some(resume),
        None,
    )?;

    // A timestamp tie can put the cursor at a zero-duration row while another
    // row at that timestamp extends past it. The range query returns both with
    // duration zero, erasing the identity/fingerprint needed for deletion.
    // Any row ending at the cursor may be end-clipped, including rows that
    // start earlier. Hydrate these by ID on both sides before matching so a
    // deleted duration sibling cannot be substituted for a live longer row.
    // The single-event lookups keep the window bounded and fail before writes.
    for (events, datastore, bucket) in [
        (&mut source_events, ds_from, bucket_from),
        (&mut dest_events, ds_to, bucket_to),
    ] {
        for event in events
            .iter_mut()
            .filter(|event| event.timestamp + event.duration == resume)
        {
            let id = event.id.ok_or_else(|| {
                format!("Missing event ID at reconciliation cursor in {}", bucket.id)
            })?;
            *event = datastore.get_event(bucket.id.as_str(), id)?;
            // Undo only the end clip. Retain the window-start representation
            // on both sides so overlapping rows still participate and match
            // their non-hydrated counterparts without expanding the window.
            if event.timestamp < lookback_start {
                let end = event.timestamp + event.duration;
                event.timestamp = lookback_start;
                event.duration = end - lookback_start;
            }
        }
    }

    // Python destinations keep microseconds; Rust keeps nanoseconds. Match at
    // the shared precision, or every unchanged sub-microsecond row reads as
    // missing (repair re-inserts it) and its rounded copy as deleted.
    // Replacements are written with the source's own precision.
    let source_geometry: HashMap<i64, (DateTime<Utc>, Duration)> = source_events
        .iter()
        .filter_map(|event| event.id.map(|id| (id, (event.timestamp, event.duration))))
        .collect();
    for event in source_events.iter_mut().chain(dest_events.iter_mut()) {
        if let (Some(timestamp), Some(duration)) = (
            DateTime::from_timestamp_micros(event.timestamp.timestamp_micros()),
            event.duration.num_microseconds(),
        ) {
            event.timestamp = timestamp;
            event.duration = Duration::microseconds(duration);
        }
    }

    // Compare window bounds at the same precision. Truncation is monotone, so
    // the window's ordering is preserved.
    let micros_floor = |instant: DateTime<Utc>| {
        DateTime::from_timestamp_micros(instant.timestamp_micros()).unwrap_or(instant)
    };
    let lookback_start = micros_floor(lookback_start);
    let resume = micros_floor(resume);

    // Missing historical rows can be replacements inserted after an earlier
    // pass observed the delete half of an edit. Retain destination geometry
    // before consuming the identity map so repair does not duplicate a
    // start-clipped copy or interfere with duration updates at the same start.
    let dest_starts: HashSet<_> = dest_events.iter().map(|event| event.timestamp).collect();
    let dest_fingerprints: HashSet<_> = dest_events.iter().map(boundary_fingerprint).collect();
    let dest_zero_starts: HashSet<_> = dest_events
        .iter()
        .filter(|event| event.duration == chrono::Duration::zero())
        .map(|event| event.timestamp)
        .collect();
    let mut sorted_dest_starts: Vec<_> = dest_starts.iter().copied().collect();
    sorted_dest_starts.sort_unstable();
    // heartbeat() coalesces adjacent rows. A later payload edit inside that
    // interval must not be inserted alongside it, even when the data differs:
    // without split provenance, preserving stale data is safer than counting
    // the same activity twice. Index geometry independently of payload.
    let mut dest_coverage: Vec<_> = dest_events
        .iter()
        .map(|event| {
            (
                event.timestamp,
                (event.timestamp + event.duration, event.id),
            )
        })
        .collect();
    dest_coverage.sort_unstable_by_key(|(start, _)| *start);
    let mut max_end: Option<(DateTime<Utc>, Option<i64>)> = None;
    for (_, covering) in &mut dest_coverage {
        let best = max_end.map_or(*covering, |previous| previous.max(*covering));
        *covering = best;
        max_end = Some(best);
    }
    let dest_covering_id = |src: &Event| {
        let index = dest_coverage
            .partition_point(|(start, _)| *start <= src.timestamp)
            .checked_sub(1)?;
        let (end, id) = dest_coverage[index].1;
        (end >= src.timestamp + src.duration)
            .then_some(id)
            .flatten()
    };
    let mut repair_backing_ids = HashSet::new();
    let mut dest_by_identity: HashMap<(DateTime<Utc>, i64), Vec<Event>> = HashMap::new();
    for event in dest_events {
        // Deletions also own a zero-duration row exactly at the cursor. The
        // edit map below remains strictly before it for the heartbeat path.
        if event.timestamp >= lookback_start && event.timestamp <= resume {
            dest_by_identity
                .entry(event_identity(&event))
                .or_default()
                .push(event);
        }
    }

    // Query-start clipping changes an event's identity. A later duration or
    // payload edit must not turn its still-live suffix into evidence of
    // deletion. Without clip provenance, conservatively preserve a destination
    // start covered by an earlier source interval, even if its end changed.
    // Prefix maxima support overlap checks without a scan per destination row.
    let mut source_coverage: Vec<_> = source_events
        .iter()
        .map(|event| (event.timestamp, event.timestamp + event.duration))
        .collect();
    source_coverage.sort_unstable_by_key(|(start, _)| *start);

    let mut max_end = None;
    for (_, end) in &mut source_coverage {
        let covered_end = max_end.map_or(*end, |previous: DateTime<Utc>| previous.max(*end));
        *end = covered_end;
        max_end = Some(covered_end);
    }
    let mut src_by_identity: HashMap<(DateTime<Utc>, i64), Vec<Event>> = HashMap::new();
    let mut src_timestamps: HashSet<DateTime<Utc>> = HashSet::new();
    let mut pending_duration_timestamps: HashSet<DateTime<Utc>> = HashSet::new();
    let mut src_boundary_fingerprints: HashSet<(i64, String)> = HashSet::new();
    for src in source_events {
        // A live boundary row (including a clipped ongoing event) backs its
        // destination copy even though the incremental path owns its edits.
        if src.timestamp >= lookback_start && src.timestamp <= resume {
            src_timestamps.insert(src.timestamp);
            // A source identity already on dest is a surviving sibling, not
            // evidence that another duration at this timestamp was updated.
            // Only an unmatched source identity needs the incremental path's
            // duration-update protection.
            if !dest_by_identity.contains_key(&event_identity(&src)) {
                pending_duration_timestamps.insert(src.timestamp);
            }
            src_boundary_fingerprints.insert(boundary_fingerprint(&src));
        }
        // Skip events that start at/after the dest cursor; the incremental
        // copy owns those. Do not use end>resume: the dest-latest event starts
        // before resume and must still be title-reconciled.
        if src.timestamp < lookback_start || src.timestamp >= resume {
            continue;
        }
        src_by_identity
            .entry(event_identity(&src))
            .or_default()
            .push(src);
    }

    let mut counts = ReconcileCounts::default();
    for (identity, srcs) in src_by_identity {
        let mut dsts = match dest_by_identity.remove(&identity) {
            Some(dsts) if !dsts.is_empty() => dsts,
            _ => {
                if dest_starts.contains(&identity.0) {
                    // A different duration at this start is still owned by
                    // the incremental duration-update path.
                    continue;
                }
                let mut missing = Vec::new();
                for src in srcs {
                    let end = src.timestamp + src.duration;
                    let next_start = sorted_dest_starts
                        .get(sorted_dest_starts.partition_point(|start| *start <= src.timestamp));
                    if let Some(id) = dest_covering_id(&src) {
                        // Repair relies on this row to preserve live activity.
                        // Keep that exact backing row through the deletion pass,
                        // including when every surviving segment changed payload.
                        repair_backing_ids.insert(id);
                        continue;
                    }
                    if dest_fingerprints.contains(&boundary_fingerprint(&src))
                        || next_start.is_some_and(|start| {
                            *start < end || (*start == end && dest_zero_starts.contains(start))
                        })
                    {
                        // It may already exist as a start-clipped copy. At
                        // the source end only a zero-duration row can be a
                        // clipped suffix; a positive-duration adjacent event
                        // does not cover this source row.
                        continue;
                    }
                    // The range query can only move a timestamp forward. A
                    // row still before the import floor cannot be repaired;
                    // avoid an individual HTTP fetch on every daemon pass.
                    if repair_start.is_some_and(|start| src.timestamp < start) {
                        continue;
                    }
                    // Range queries clip both ends. Repair only complete
                    // historical rows within the configured import floor;
                    // live/cross-boundary intervals stay on the existing path.
                    let id = src.id.ok_or_else(|| {
                        format!(
                            "Missing event ID during historical repair in {}",
                            bucket_from.id
                        )
                    })?;
                    let mut original = ds_from.get_event(bucket_from.id.as_str(), id)?;
                    if original.timestamp < lookback_start
                        || repair_start.is_some_and(|start| original.timestamp < start)
                        || original.timestamp + original.duration > resume
                    {
                        continue;
                    }
                    original.id = None;
                    missing.push(original);
                }
                if !missing.is_empty() {
                    ds_to.insert_events(bucket_to.id.as_str(), missing)?;
                    info!(
                        "   + Recovered missing historical event at {:?}",
                        identity.0
                    );
                }
                continue;
            }
        };
        let mut to_insert = Vec::new();
        for src in srcs {
            if let Some(idx) = dsts.iter().position(|dst| dst.data == src.data) {
                // Still present on dest — keep it, including same-identity
                // siblings a later source row must not treat as stale.
                dsts.remove(idx);
            } else {
                to_insert.push(src);
            }
        }
        if to_insert.is_empty() && dsts.is_empty() {
            continue;
        }
        let ts = identity.0;
        let inserted_count = to_insert.len();
        // Insert before delete so a crash cannot drop the row. A later pass
        // sees matching data, skips insert, and still removes remaining stale ids.
        if !to_insert.is_empty() {
            let replacements: Vec<Event> = to_insert
                .into_iter()
                .map(|mut src| {
                    if let Some((timestamp, duration)) =
                        src.id.and_then(|id| source_geometry.get(&id))
                    {
                        src.timestamp = *timestamp;
                        src.duration = *duration;
                    }
                    src.id = None;
                    src
                })
                .collect();
            ds_to.insert_events(bucket_to.id.as_str(), replacements)?;
        }
        let stale: Vec<i64> = dsts.into_iter().filter_map(|dst| dst.id).collect();
        if !stale.is_empty() {
            let removed_count = stale.len();
            ds_to.delete_events_by_id(bucket_to.id.as_str(), stale)?;
            counts.net_removed += removed_count.saturating_sub(inserted_count);
            counts.rows_removed += removed_count;
        }
        info!("   ~ Reconciled edited event at {:?}", ts);
    }

    // Owner-originated deletions. Everything left in `dest_by_identity` is an
    // identity that exists only on the destination inside the window. Under the
    // single-writer model the source is authoritative for its own bucket, so a
    // row the source no longer has was deleted by its owner — the same
    // authority argument that makes a differing payload an edit rather than a
    // conflict. Deletion needs no tombstone record: absence inside the bounded
    // window is the signal.
    //
    // An unmatched source identity at the same timestamp can be a duration
    // edit the incremental path owns (e.g. the latest event shrank). Keep its
    // old destination row for that path. A source identity already matched on
    // dest cannot justify keeping a different, deleted timestamp sibling.
    //
    // Also keep rows that still match a live source event by the clip-invariant
    // boundary fingerprint: the incremental copy can insert a start-clipped
    // copy of a source event (different timestamp, zeroed duration), which then
    // looks like a destination-only identity.
    //
    // An empty source window means the source's state cannot be distinguished
    // from a reset datastore, so it must not be read as "the owner deleted
    // everything".
    //
    // Pruning is opt-in. A source restored from an older nonempty backup keeps
    // its bucket creation provenance and has events in the window, so absence
    // cannot tell it from a deliberate deletion; the destination would drop
    // newer imported activity it may hold the only copy of. Without a
    // tombstone or watermark there is no cheap signal beyond absence, so
    // callers that accept that limitation must ask for it.
    if !prune_deletions || src_timestamps.is_empty() {
        return Ok(counts);
    }
    for (identity, dsts) in dest_by_identity {
        let ts = identity.0;
        if pending_duration_timestamps.contains(&ts) {
            continue;
        }
        // Range clipping can collapse distinct durations into one identity.
        // A live row backs only its own fingerprint, not every sibling in
        // that identity group.
        let stale: Vec<Event> = dsts
            .into_iter()
            .filter(|dst| {
                !src_boundary_fingerprints.contains(&boundary_fingerprint(dst))
                    && !dst.id.is_some_and(|id| repair_backing_ids.contains(&id))
                    && !source_coverage
                        .partition_point(|(start, _)| *start < dst.timestamp)
                        .checked_sub(1)
                        .is_some_and(|index| {
                            // Endpoint contact alone is not coverage of an
                            // adjacent positive-duration event. A zero-length
                            // suffix can legitimately sit at the source end.
                            let end = source_coverage[index].1;
                            end > dst.timestamp
                                || (end == dst.timestamp
                                    && dst.duration == chrono::Duration::zero())
                        })
            })
            .collect();
        let mut stale_ids = Vec::new();
        let mut inserted_count = 0;
        for dst in stale {
            let Some(id) = dst.id else { continue };
            // A row clipped at the window start may be a straddler whose
            // owner shortened it to end before `lookback_start`. The source
            // window then omits it, so absence is not a deletion signal.
            // Look for a source row with the same true start and replace the
            // destination copy with it instead of dropping the live prefix.
            if dst.timestamp == lookback_start {
                inserted_count += replace_shortened_straddler(
                    ds_from,
                    ds_to,
                    bucket_from,
                    bucket_to,
                    id,
                    (lookback_start, repair_start),
                )?;
            }
            stale_ids.push(id);
        }
        if stale_ids.is_empty() {
            continue;
        }
        counts.net_removed += stale_ids.len().saturating_sub(inserted_count);
        counts.rows_removed += stale_ids.len();
        ds_to.delete_events_by_id(bucket_to.id.as_str(), stale_ids)?;
        info!("   - Reconciled deleted event at {:?}", ts);
    }
    Ok(counts)
}

/// Copy the source rows that share a destination straddler's true start and
/// now end before `lookback_start`, i.e. the owner shortened the straddler out
/// of the window. Returns how many rows were inserted.
///
/// The caller deletes the destination copy afterwards (insert before delete,
/// as for edits). A crash in between leaves an inserted row that a later pass
/// recognises and does not insert again.
fn replace_shortened_straddler(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: &Bucket,
    bucket_to: &Bucket,
    dest_id: i64,
    bounds: (DateTime<Utc>, Option<DateTime<Utc>>),
) -> Result<usize, String> {
    let (lookback_start, repair_start) = bounds;
    let start = ds_to.get_event(bucket_to.id.as_str(), dest_id)?.timestamp;
    if start >= lookback_start {
        return Ok(0);
    }
    // A one-second probe keeps the fetch bounded. Hydrate by ID because the
    // probe clips ends, and range clipping moves any predecessor that touches
    // or crosses `start` to `start` (an adjacent one as a zero-duration row).
    // Only the hydrated start tells those apart from a row that truly starts
    // here, which may itself have been shortened to zero duration. At the
    // configured import floor, however, the destination itself can be clipped:
    // compare source rows after the same floor clip instead of losing their
    // still-live suffix. An adjacent predecessor ending there is not a suffix.
    let probe_end = start + Duration::seconds(1);
    let starting_here =
        |datastore: &dyn AccessMethod, bucket: &Bucket| -> Result<Vec<Event>, String> {
            datastore
                .get_events(bucket.id.as_str(), Some(start), Some(probe_end), None)?
                .into_iter()
                .filter(|event| event.timestamp.timestamp_micros() == start.timestamp_micros())
                .map(|event| {
                    let id = event.id.ok_or_else(|| {
                        format!("Missing event ID during straddler repair in {}", bucket.id)
                    })?;
                    datastore.get_event(bucket.id.as_str(), id)
                })
                .filter_map(|event| match event {
                    Ok(mut event) => {
                        if event.timestamp.timestamp_micros() == start.timestamp_micros() {
                            Some(Ok(event))
                        } else if repair_start == Some(start)
                            && event.timestamp < start
                            && event.timestamp + event.duration > start
                        {
                            event.duration = event.timestamp + event.duration - start;
                            event.timestamp = start;
                            Some(Ok(event))
                        } else {
                            None
                        }
                    }
                    Err(error) => Some(Err(error)),
                })
                .collect()
        };
    let key = |event: &Event| {
        (
            event.duration.num_microseconds().unwrap_or(0),
            serde_json::to_string(&event.data).unwrap_or_default(),
        )
    };
    let existing: HashSet<_> = starting_here(ds_to, bucket_to)?
        .iter()
        .filter(|event| event.id != Some(dest_id))
        .map(key)
        .collect();
    let replacements: Vec<Event> = starting_here(ds_from, bucket_from)?
        .into_iter()
        .filter(|event| event.timestamp + event.duration < lookback_start)
        .filter(|event| !existing.contains(&key(event)))
        .map(|mut event| {
            event.id = None;
            event
        })
        .collect();
    let inserted = replacements.len();
    if inserted > 0 {
        ds_to.insert_events(bucket_to.id.as_str(), replacements)?;
        info!("   ~ Replaced straddler shortened out of the lookback at {start:?}");
    }
    Ok(inserted)
}

/// The `end` for fetching the page of events that is older than `page` (oldest first), or `None`
/// if there's nothing older left: then `page` has fewer events than requested.
///
/// Naively taking `oldest.timestamp - 1ns` silently drops events if the page happens to end
/// mid-run of same-timestamp events: anything else at that exact timestamp would fall outside
/// the next page's range. So the next page (whose `end` is inclusive) fetches the whole tied run
/// at the oldest timestamp again, and `drop_border` takes out what `page` has already.
///
/// Pathological case: every event in the full page shares the exact same timestamp, so we can't
/// tell where the tied run ends without an unbounded query. This can't occur with AW's event
/// model in practice (activity records span seconds+) — accept the page as-is rather than
/// looping forever.
fn next_page_end(page: &[Event]) -> Option<DateTime<Utc>> {
    if page.len() < BATCH_SIZE {
        return None;
    }
    let (oldest, newest) = (page.first()?, page.last()?);
    if newest.timestamp == oldest.timestamp {
        Some(oldest.timestamp - Duration::nanoseconds(1))
    } else {
        Some(oldest.timestamp)
    }
}

/// Drops the events from `page` that the page after it starts with (`border`).
///
/// They start at the `end` that `page` was fetched with. `get_events` cuts events off there, so
/// these copies have no duration left, while the page after it has them whole.
///
/// Known limit: if several events start at that very time and the page after it has only some of
/// them, the others are in `page` alone, and stay without their duration.
fn drop_border(page: &mut Vec<Event>, border: &[Event]) {
    let mut border: Vec<&Event> = border.iter().collect();
    page.retain(|e| {
        let same = |b: &&Event| b.timestamp == e.timestamp && b.data == e.data;
        match border.iter().position(same) {
            Some(i) => {
                border.swap_remove(i);
                false
            }
            None => true,
        }
    });
}

/// A page that `sync_one` found on its way back and fetches again when it is its turn.
struct PlannedPage {
    end: DateTime<Utc>,
    /// The oldest timestamp in it
    oldest: DateTime<Utc>,
    /// The events at `end` that the page after it has, too
    border: Vec<Event>,
}

/// Syncs a single bucket from one datastore to another
fn sync_one(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: Bucket,
    bucket_to: Bucket,
    sync_spec: &SyncSpec,
) -> Result<BucketReport, String> {
    // A hostname-derived destination can collide across devices. Creation
    // provenance is copied on first import and is not replaced on reuse.
    // A hostname alone is not evidence of single-writer ownership. Legacy
    // destinations without matching provenance must not accept more rows into
    // nonempty history: a later pull from the original owner could prune those
    // additions. An empty legacy bucket is safe to populate, but further sync
    // requires repairing its provenance or importing into a fresh bucket.
    // Python datetime (aw-server) preserves microseconds, while Rust preserves
    // nanoseconds. Compare at the shared precision, not with a time tolerance:
    // genuinely different creation instants must still refuse mixed history.
    let can_reconcile = match (bucket_from.created, bucket_to.created) {
        (Some(source), Some(destination)) => {
            source.timestamp_micros() == destination.timestamp_micros()
        }
        _ => false,
    };
    let eventcount_to_old = ds_to.get_event_count(bucket_to.id.as_str())?;
    // Only opted-in pruning can destroy a colliding device's rows, so only it
    // refuses. By default a provenance mismatch (a recreated bucket, an older
    // import) degrades to the append-only behaviour sync had before
    // reconciliation existed, with a warning below.
    if !can_reconcile && eventcount_to_old > 0 && sync_spec.prune_deletions {
        return Err(format!(
            "Refusing to sync '{}' into nonempty '{}': bucket creation provenance is missing or differs; repair provenance or import into a fresh destination",
            bucket_from.id, bucket_to.id
        ));
    }
    info!(" ⟳  Syncing bucket '{}'", bucket_to.id);

    // Sync events
    // FIXME: This should use bucket_to.metadata.end, but it doesn't because it doesn't work
    // for empty buckets (Should be None, is Some(unknown_time))
    // let resume_sync_at = bucket_to.metadata.end;
    let most_recent_events = ds_to.get_events(bucket_to.id.as_str(), None, None, Some(1))?;
    // If the destination bucket already has events, resume from where it left off.
    // Otherwise (first sync of this bucket), fall back to sync_spec.start, if specified.
    let resume_sync_at = most_recent_events
        .first()
        .map(|e| e.timestamp + e.duration)
        .or(sync_spec.start);

    if let Some(resume_time) = resume_sync_at {
        info!("   + Resuming at {:?}", resume_time);
    } else {
        info!("   + Starting from beginning");
    }

    let ReconcileCounts {
        net_removed: reconciled_deletions,
        rows_removed,
    } = if can_reconcile {
        reconcile_updated_events(
            ds_from,
            ds_to,
            &bucket_from,
            &bucket_to,
            resume_sync_at,
            sync_spec.start,
            sync_spec.prune_deletions,
        )?
    } else {
        warn!("   ! Skipping edit/deletion reconciliation for '{}': creation provenance is missing or differs", bucket_to.id);
        ReconcileCounts::default()
    };

    // Reconciliation can delete the cursor row. Resume from the surviving
    // destination tail, not its old end, or a replacement crossing that end
    // is imported with its still-live prefix clipped away permanently.
    let most_recent_events = if rows_removed > 0 {
        ds_to.get_events(bucket_to.id.as_str(), None, None, Some(1))?
    } else {
        most_recent_events
    };
    let newest_timestamp = most_recent_events.first().map(|event| event.timestamp);
    let resume_sync_at = most_recent_events
        .first()
        .map(|event| event.timestamp + event.duration)
        .or(sync_spec.start);

    // Build a fingerprint set of events already at the tail of the destination, to dedup
    // the source fetch against events that overlap the resume boundary. The source fetch
    // uses get_events(start=resume_sync_at) with overlap semantics: it returns any event
    // whose (timestamp + duration >= resume_sync_at). This includes:
    //   - duration=0 events at resume_sync_at (Symptom 1: re-imported every pass)
    //   - events at newest.timestamp with duration > 0 whose end == resume_sync_at
    //     (Symptom 2: timestamp-tie — a different event at the same timestamp)
    //   - events that started before resume_sync_at and straddle it (Symptom 3: the source
    //     query clips such an event's returned start forward to resume_sync_at, zeroing its
    //     returned duration)
    //
    // Fetch by LIMIT rather than a start-time filter: an unfiltered get_events() cannot clip
    // anything (clipping only triggers when a start/end bound cuts into an event), so these
    // destination fingerprints are always the true, unclipped values. This also removes the
    // dependency on peewee-vs-Rust-datastore asymmetry in start-boundary inclusivity that
    // motivated the old `-1ms` workaround.
    //
    // Fingerprint on (end_time, data) instead of (start_time, duration, data): an event's end
    // time is invariant under the source-side start-clipping described above (clipping only
    // moves the returned start forward and shrinks duration to compensate; the end is
    // unchanged), so it's the only representation that reliably matches a clipped chunk event
    // to its unclipped destination counterpart. Microsecond precision matches the
    // Python destination's storage, as in historical reconciliation, and avoids
    // repeatedly writing a sub-microsecond source suffix to that destination.
    //
    // Counted (not a HashSet): the fetched page can legitimately contain more than one event
    // sharing a fingerprint (e.g. a bucket already corrupted by this bug pre-fix, or two
    // genuinely distinct events that happen to share end-time and data). A HashSet would drop
    // *every* source event with a matching fingerprint; counting only skips as many as are
    // actually confirmed present in the destination, so any additional occurrences in the
    // source are still treated as new and synced.
    //
    // Bounded by LIMIT rather than a start/end filter: any bound on this fetch would let
    // clip_to_query_range clip events straddling it (the same failure mode this fingerprint
    // scheme exists to route around — see the source-fetch comment above), and the AccessMethod
    // trait has no HTTP-safe unclipped variant to page backward with instead. A page this large
    // covers every observed real-world tie run (see #711 — up to ~550 duplicate rows at one
    // timestamp) with over an order of magnitude of margin; a bucket with a longer unresolved
    // tie than this is already corrupted well beyond what a resume-boundary dedup can repair —
    // that's the one-off cleanup tracked as a separate follow-up issue.
    const BOUNDARY_DEDUP_LOOKBACK: u64 = 2000;
    let boundary_dedup: std::collections::HashMap<(i64, String), usize> = if newest_timestamp
        .is_some()
    {
        let mut counts = std::collections::HashMap::new();
        for e in ds_to
            .get_events(
                bucket_to.id.as_str(),
                None,
                None,
                Some(BOUNDARY_DEDUP_LOOKBACK),
            )
            .map_err(|e| format!("Failed to fetch destination boundary events for dedup: {e}"))?
        {
            *counts.entry(boundary_fingerprint(&e)).or_insert(0) += 1;
        }
        counts
    } else {
        std::collections::HashMap::new()
    };

    // Fetch events in bounded pages to avoid OOM on devices with limited RAM (e.g. Android).
    // get_events returns the newest events first, so the pages can only be found by walking
    // backwards from the newest event, using the `end` parameter.
    //
    // They must be *written* oldest first, though. The next pass resumes at the newest event in
    // `ds_to`, so whatever is there has to be complete up to that event. If the newest page were
    // written first and this pass stopped halfway (device switched off, server gone), or a peer
    // imported a copy of the file taken halfway, all the older events would never be fetched
    // again (ActivityWatch/aw-server-rust#875).
    //
    // So walk back once and note where each page ends, then write from the oldest page to the
    // newest. The two pages at the ends are kept and only those in between are fetched again, so
    // peak memory stays O(BATCH_SIZE), not O(total events in the bucket).
    let fetch_page = |end: Option<DateTime<Utc>>| -> Result<Vec<Event>, String> {
        let mut page = ds_from.get_events(
            bucket_from.id.as_str(),
            resume_sync_at,
            end,
            Some(BATCH_SIZE as u64),
        )?;
        // Oldest first. This also preserves consistent ID assignment across source and
        // destination, which the sync tests rely on.
        page.reverse();
        // Unset ID on events, as they are not globally unique
        page.iter_mut().for_each(|e| e.id = None);
        Ok(page)
    };
    let mut newest_page: Option<Vec<Event>> = None;
    let mut pages_between: Vec<PlannedPage> = Vec::new(); // newest page first
    let mut page = fetch_page(None)?;
    let mut fetched_with: Option<(DateTime<Utc>, Vec<Event>)> = None; // `end` and `border` of `page`
    while let Some(next_end) = next_page_end(&page) {
        let older = fetch_page(Some(next_end))?;
        let newer = std::mem::replace(&mut page, older);
        let next_border = newer
            .iter()
            .take_while(|e| e.timestamp == next_end)
            .cloned()
            .collect();
        match fetched_with.replace((next_end, next_border)) {
            None => newest_page = Some(newer),
            Some((end, border)) => pages_between.push(PlannedPage {
                end,
                oldest: newer[0].timestamp,
                border,
            }),
        }
    }
    let mut oldest_page = page;
    if let Some((_, border)) = fetched_with {
        drop_border(&mut oldest_page, &border);
    }

    // Dedup: skip boundary events already in the destination, up to the count
    // confirmed present there. Consuming from the count (rather than a blanket
    // `contains` check) means a source page with MORE occurrences of a fingerprint
    // than exist in the destination still lets the extra ones through as genuinely
    // new — a plain set would silently drop all of them. Handles the duration=0
    // re-import, same-timestamp tie, and clipped-overlap cases (#711). Fingerprint
    // must match the (end_time, data) scheme used to build `boundary_dedup` above —
    // see the comment there for why.
    let mut remaining = boundary_dedup;
    let mut skip_known = |page: &mut Vec<Event>| {
        if remaining.is_empty() {
            return;
        }
        let before_dedup = page.len();
        page.retain(|e| match remaining.get_mut(&boundary_fingerprint(e)) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        });
        let skipped = before_dedup - page.len();
        if skipped > 0 {
            info!("  - Skipped {} boundary duplicate(s)", skipped);
        }
    };
    skip_known(&mut oldest_page);

    // Use heartbeat() for the oldest event in the single-page case: the destination's last
    // event is the resume-boundary row, so heartbeat() can merge an adjacent new event into it
    // (delta=0.0 → exact adjacency). Longer syncs insert it as an event of its own.
    if newest_page.is_none() && !oldest_page.is_empty() {
        let oldest = oldest_page.remove(0);
        ds_to.heartbeat(bucket_to.id.as_str(), oldest, 0.0)?;
    }

    let mut events_sent = 0usize;
    let mut write_page = |page: Vec<Event>| -> Result<(), String> {
        if page.is_empty() {
            return Ok(());
        }
        events_sent += page.len();
        print!("({}/…)\r", events_sent);
        ds_to.insert_events(bucket_to.id.as_str(), page)
    };
    write_page(oldest_page)?;
    for planned in pages_between.iter().rev() {
        let mut page = fetch_page(Some(planned.end))?;
        // Events may have been added to the source since this page was planned (e.g. by an
        // importer), or deleted. If the page now begins later than it did, there is a gap before
        // it; if it begins earlier, it repeats what is written already. So stop here: that much
        // is complete, and the next pass continues from there.
        if page.first().map(|e| e.timestamp) != Some(planned.oldest) {
            return Err(format!(
                "Bucket '{}' changed during sync, the next pass will continue",
                bucket_from.id
            ));
        }
        drop_border(&mut page, &planned.border);
        skip_known(&mut page);
        write_page(page)?;
    }
    if let Some(mut page) = newest_page {
        skip_known(&mut page);
        write_page(page)?;
    }

    let eventcount_to_new = ds_to.get_event_count(bucket_to.id.as_str())?;
    let new_events_count = eventcount_to_new - eventcount_to_old;
    // Owner-originated deletions reconciled above are an expected shrink. The
    // invariant this guards is that the *incremental copy* never loses events
    // (#682); a shrink larger than the reconcile reported still fails.
    if new_events_count + (reconciled_deletions as i64) < 0 {
        return Err(format!(
            "Event count of bucket '{}' shrank during sync ({eventcount_to_old} -> {eventcount_to_new}, {reconciled_deletions} reconciled deletion(s))",
            bucket_to.id
        ));
    }
    if new_events_count != 0 || reconciled_deletions > 0 {
        info!(
            "  = Synced {new_events_count:+} events (net change; {reconciled_deletions} reconciled deletion(s))"
        );
    } else {
        info!("  ✓ Already up to date!");
        // Resume-from-newest is one-way: events older than dest's newest are never
        // fetched. If a short recent slice was imported first, a later pull of the
        // complete history reports "up to date" while dest is missing most of it.
        // Warn loudly so that case is diagnosable (ActivityWatch/aw-server-rust#683).
        if resume_sync_at.is_some() {
            let src_count = ds_from.get_event_count(bucket_from.id.as_str())?;
            if src_count > eventcount_to_new {
                warn!(
                    "  ! Source bucket '{}' has {src_count} events but destination '{}' has {eventcount_to_new} after a resume-from-newest pull. Older history in the source was not imported. Delete the destination bucket and re-pull to recover.",
                    bucket_from.id, bucket_to.id
                );
            }
        }
    }

    Ok(BucketReport {
        bucket_id: bucket_to.id,
        events_new: new_events_count,
        events_removed: rows_removed as i64,
        resumed_at: resume_sync_at,
    })
}

fn log_buckets(ds: &dyn AccessMethod) -> Result<(), String> {
    // Logs all buckets and some metadata for a given datastore
    let buckets = ds.get_buckets()?;
    info!("Buckets in {:?}:", ds);
    for bucket in buckets.values() {
        info!(" - {}", bucket.id.as_str());
        info!(
            "   eventcount: {:?}",
            ds.get_event_count(bucket.id.as_str())?
        );
    }
    Ok(())
}

#[cfg(test)]
mod pull_only_staging_tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "aw-sync-pull-only-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn pull_does_not_create_local_staging_db() {
        let dir = temp_dir();
        let staged = maybe_setup_local_remote(&dir, "device-local", SyncMode::Pull).unwrap();
        assert!(staged.is_none());
        assert!(
            !dir.join("device-local").exists(),
            "pull-only must not create {{peer}}/{{our_device_id}}/"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pull_creates_missing_sync_root_without_local_staging() {
        let dir = temp_dir();
        fs::remove_dir_all(&dir).unwrap();
        assert!(!dir.exists());
        let staged = maybe_setup_local_remote(&dir, "device-local", SyncMode::Pull).unwrap();
        assert!(staged.is_none());
        assert!(
            dir.is_dir(),
            "pull-only must create the sync root so discovery does not NotFound"
        );
        assert!(
            !dir.join("device-local").exists(),
            "pull-only must not create {{peer}}/{{our_device_id}}/"
        );
        let remotes = crate::util::find_remotes_nonlocal(&dir, "device-local", None).unwrap();
        assert!(remotes.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_creates_local_staging_dir() {
        let dir = temp_dir();
        let staged = maybe_setup_local_remote(&dir, "device-local", SyncMode::Push).unwrap();
        assert!(staged.is_some());
        // Datastore::new opens sqlite on a worker thread, so sync.db may not
        // exist yet; the directory is created synchronously and is the leak
        // pull-only used to leave in a peer folder.
        assert!(dir.join("device-local").is_dir());
        if let Some(ds) = staged {
            ds.close();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_staging_uses_sync_db() {
        let dir = temp_dir();
        let device_dir = dir.join("device-local");
        fs::create_dir_all(&device_dir).unwrap();

        let selected = local_staging_db_path(&device_dir).unwrap();

        assert_eq!(selected, device_dir.join("sync.db"));
        assert!(!device_dir.join("test.db").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_staging_db_and_sidecars_are_renamed() {
        let dir = temp_dir();
        let device_dir = dir.join("device-local");
        fs::create_dir_all(&device_dir).unwrap();
        for (name, contents) in [
            ("test.db", b"db".as_slice()),
            ("test.db-wal", b"wal".as_slice()),
            ("test.db-shm", b"shm".as_slice()),
        ] {
            fs::write(device_dir.join(name), contents).unwrap();
        }

        let selected = local_staging_db_path(&device_dir).unwrap();

        assert_eq!(selected, device_dir.join("sync.db"));
        for (name, contents) in [
            ("sync.db", b"db".as_slice()),
            ("sync.db-wal", b"wal".as_slice()),
            ("sync.db-shm", b"shm".as_slice()),
        ] {
            assert_eq!(fs::read(device_dir.join(name)).unwrap(), contents);
        }
        assert!(!device_dir.join("test.db").exists());
        assert!(!device_dir.join("test.db-wal").exists());
        assert!(!device_dir.join("test.db-shm").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn both_staging_names_leaves_both_databases_and_sidecars_untouched() {
        // When both database names are present, two main files coexisting does
        // not prove an interrupted migration (a completed rename removes
        // test.db). Adopting test.db-wal onto sync.db could attach frames
        // written against test.db's page layout; the safe behavior is to select
        // sync.db and leave test.db and all of its sidecars untouched.
        let dir = temp_dir();
        let device_dir = dir.join("device-local");
        fs::create_dir_all(&device_dir).unwrap();
        fs::write(device_dir.join("test.db"), b"legacy").unwrap();
        fs::write(device_dir.join("sync.db"), b"current").unwrap();
        fs::write(device_dir.join("test.db-wal"), b"legacy-wal").unwrap();
        fs::write(device_dir.join("test.db-shm"), b"legacy-shm").unwrap();

        let selected = local_staging_db_path(&device_dir).unwrap();

        assert_eq!(selected, device_dir.join("sync.db"));
        // Everything belonging to the legacy database is left in place.
        assert_eq!(fs::read(device_dir.join("test.db")).unwrap(), b"legacy");
        assert_eq!(fs::read(device_dir.join("sync.db")).unwrap(), b"current");
        assert_eq!(
            fs::read(device_dir.join("test.db-wal")).unwrap(),
            b"legacy-wal"
        );
        assert_eq!(
            fs::read(device_dir.join("test.db-shm")).unwrap(),
            b"legacy-shm"
        );
        assert!(!device_dir.join("sync.db-wal").exists());
        assert!(!device_dir.join("sync.db-shm").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphaned_legacy_sidecar_is_not_adopted_onto_sync_db() {
        // With no test.db present we cannot tell whether test.db-wal belongs to
        // an interrupted rename of sync.db or to a test.db that was deleted.
        // Adopting it could attach frames written against a different page
        // layout, so it must be left untouched and warned about.
        let dir = temp_dir();
        let device_dir = dir.join("device-local");
        fs::create_dir_all(&device_dir).unwrap();
        fs::write(device_dir.join("sync.db"), b"current").unwrap();
        fs::write(device_dir.join("test.db-wal"), b"legacy-wal").unwrap();

        let selected = local_staging_db_path(&device_dir).unwrap();

        assert_eq!(selected, device_dir.join("sync.db"));
        assert_eq!(
            fs::read(device_dir.join("test.db-wal")).unwrap(),
            b"legacy-wal"
        );
        assert!(!device_dir.join("sync.db-wal").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_between_sidecar_move_and_main_rename_completes() {
        // The sidecars are moved before the main database, so a crash in the
        // middle leaves test.db plus sync.db-wal. The next run finishes the
        // rename without touching the already-moved sidecar.
        let dir = temp_dir();
        let device_dir = dir.join("device-local");
        fs::create_dir_all(&device_dir).unwrap();
        fs::write(device_dir.join("test.db"), b"legacy").unwrap();
        fs::write(device_dir.join("sync.db-wal"), b"legacy-wal").unwrap();

        let selected = local_staging_db_path(&device_dir).unwrap();

        assert_eq!(selected, device_dir.join("sync.db"));
        assert_eq!(fs::read(device_dir.join("sync.db")).unwrap(), b"legacy");
        assert_eq!(
            fs::read(device_dir.join("sync.db-wal")).unwrap(),
            b"legacy-wal"
        );
        assert!(!device_dir.join("test.db").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod boundary_dedup_multipage_tests {
    //! Regression coverage for the "Clipping Defeats Boundary Dedup" review
    //! finding on ActivityWatch/aw-server-rust#713.
    //!
    //! When the newest destination event has a *positive* duration,
    //! `resume_sync_at` is set to that event's end. The resumed source query
    //! re-fetches the same event clipped to the query start, i.e. with the
    //! event's original (timestamp, duration) replaced by (resume_sync_at, 0).
    //! In a *single-page* sync this clipped duplicate happens to be absorbed by
    //! `heartbeat()`'s delta=0.0 adjacency merge, masking the bug — so this
    //! test lives here (not in `tests/sync.rs`) to use the `#[cfg(test)]`
    //! `BATCH_SIZE = 5`, forcing a multi-page sync where the tail chunk is
    //! inserted via `insert_events()` instead, which exposes the duplicate
    //! directly if the dedup fingerprint fails to match.
    use super::*;

    #[test]
    fn no_duplicate_on_positive_duration_boundary_across_multiple_pages() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let bucket: Bucket = serde_json::from_value(serde_json::json!({
            "id": "bucket-0",
            "type": "test",
            "hostname": "device-0",
            "client": "test"
        }))
        .unwrap();
        ds_src.create_bucket(&bucket).unwrap();
        let synced_id = "bucket-0-synced-from-device-0";
        let base_ts: DateTime<Utc> = Utc::now();

        // A single event with a positive duration — the only (and therefore
        // boundary) event in the bucket. Its end (base_ts + 182.639s) becomes
        // resume_sync_at.
        let boundary: Event = serde_json::from_value(serde_json::json!({
            "timestamp": base_ts.to_rfc3339(),
            "duration": 182.639,
            "data": {"label": "Testing"}
        }))
        .unwrap();
        ds_src.insert_events("bucket-0", &[boundary]).unwrap();
        ds_src.force_commit().unwrap();

        sync_datastores(&ds_src, &ds_dest, false, None, &SyncSpec::default()).unwrap();
        assert_eq!(
            ds_dest.get_event_count(synced_id, None, None).unwrap(),
            1,
            "first sync must import the positive-duration boundary event"
        );

        // BATCH_SIZE is 5 under #[cfg(test)]; 6 new events after the boundary
        // force a second page, whose tail includes the boundary's clipped
        // re-fetch and is written via insert_events() rather than heartbeat().
        let new_events: Vec<Event> = (0..6)
            .map(|i| {
                let ts = base_ts + Duration::seconds(200 + i * 10);
                serde_json::from_value(serde_json::json!({
                    "timestamp": ts.to_rfc3339(),
                    "duration": 0,
                    "data": {"label": format!("new-{i}")}
                }))
                .unwrap()
            })
            .collect();
        ds_src.insert_events("bucket-0", &new_events).unwrap();
        ds_src.force_commit().unwrap();

        sync_datastores(&ds_src, &ds_dest, false, None, &SyncSpec::default()).unwrap();
        assert_eq!(
            ds_dest.get_event_count(synced_id, None, None).unwrap(),
            7,
            "second sync must import the 6 new events without re-duplicating \
             the positive-duration boundary event across a page boundary"
        );
    }

    #[test]
    fn new_event_sharing_boundary_fingerprint_is_still_synced_across_multiple_pages() {
        // Regression for the "Fingerprint Drops Distinct Events" review finding on
        // ActivityWatch/aw-server-rust#713: the boundary-dedup fingerprint is
        // (end_time, data) only (duration/start are dropped because they aren't
        // clip-invariant), so a genuinely distinct source event that happens to end
        // at the same instant with the same data as an already-synced boundary event
        // must still be counted and synced — the dedup may only skip as many
        // occurrences of a fingerprint as are confirmed present in the destination,
        // not every source event that matches it.
        //
        // Uses the multi-page path (like the sibling test above) so the colliding
        // event is written via insert_events() rather than heartbeat(), whose
        // delta=0.0 adjacency merge would otherwise fold two same-data zero-gap
        // events into one and mask the distinction this test targets.
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let bucket: Bucket = serde_json::from_value(serde_json::json!({
            "id": "bucket-0",
            "type": "test",
            "hostname": "device-0",
            "client": "test"
        }))
        .unwrap();
        ds_src.create_bucket(&bucket).unwrap();
        let synced_id = "bucket-0-synced-from-device-0";
        let base_ts: DateTime<Utc> = Utc::now();
        let boundary_end = base_ts + Duration::milliseconds((182.639 * 1000.0) as i64);

        let boundary: Event = serde_json::from_value(serde_json::json!({
            "timestamp": base_ts.to_rfc3339(),
            "duration": 182.639,
            "data": {"label": "Testing"}
        }))
        .unwrap();
        ds_src.insert_events("bucket-0", &[boundary]).unwrap();
        ds_src.force_commit().unwrap();

        sync_datastores(&ds_src, &ds_dest, false, None, &SyncSpec::default()).unwrap();
        assert_eq!(
            ds_dest.get_event_count(synced_id, None, None).unwrap(),
            1,
            "first sync must import the boundary event"
        );

        // A distinct event that starts later than the boundary but happens to end
        // at exactly the same instant with the exact same data — same fingerprint
        // as the already-synced boundary, but a genuinely different event.
        let collider: Event = serde_json::from_value(serde_json::json!({
            "timestamp": (boundary_end - Duration::seconds(50)).to_rfc3339(),
            "duration": 50.0,
            "data": {"label": "Testing"}
        }))
        .unwrap();
        // Six more events push the sync past BATCH_SIZE=5, forcing the collider
        // (chronologically before them) into a later page, written via
        // insert_events() rather than the single-page heartbeat() path.
        let new_events: Vec<Event> = (0..6)
            .map(|i| {
                let ts = base_ts + Duration::seconds(200 + i * 10);
                serde_json::from_value(serde_json::json!({
                    "timestamp": ts.to_rfc3339(),
                    "duration": 0,
                    "data": {"label": format!("new-{i}")}
                }))
                .unwrap()
            })
            .collect();
        ds_src.insert_events("bucket-0", &[collider]).unwrap();
        ds_src.insert_events("bucket-0", &new_events).unwrap();
        ds_src.force_commit().unwrap();

        sync_datastores(&ds_src, &ds_dest, false, None, &SyncSpec::default()).unwrap();
        assert_eq!(
            ds_dest.get_event_count(synced_id, None, None).unwrap(),
            8,
            "the fingerprint-colliding event must be synced alongside the 6 new \
             events, not dropped as a duplicate of the boundary"
        );

        sync_datastores(&ds_src, &ds_dest, false, None, &SyncSpec::default()).unwrap();
        assert_eq!(
            ds_dest.get_event_count(synced_id, None, None).unwrap(),
            8,
            "third sync must not re-import the boundary or the collider"
        );
    }
}

#[cfg(test)]
mod interrupted_sync_tests {
    //! A pass that stops halfway has to leave a complete beginning of the source's history
    //! behind: the next pass resumes at the newest event it finds in the destination, and so
    //! does a peer that imports a copy of the staging file taken halfway
    //! (ActivityWatch/aw-server-rust#875). BATCH_SIZE is 5 under `#[cfg(test)]`.
    use super::*;
    use std::cell::Cell;

    const EVENTS: i64 = 23; // five pages
    const SYNCED: &str = "bucket-0-synced-from-device-0";

    /// Passes everything on to `ds`, but fails from the write number `fails_at` on, and calls
    /// `before_fetch` with the number of every fetch.
    struct Proxy<'a> {
        ds: &'a Datastore,
        writes: Cell<usize>,
        fails_at: usize,
        fetches: Cell<usize>,
        before_fetch: Box<dyn Fn(usize) + 'a>,
    }

    impl<'a> Proxy<'a> {
        fn new(ds: &'a Datastore) -> Self {
            Proxy {
                ds,
                writes: Cell::new(0),
                fails_at: usize::MAX,
                fetches: Cell::new(0),
                before_fetch: Box::new(|_| ()),
            }
        }
        fn write(&self) -> Result<(), String> {
            if self.writes.get() >= self.fails_at {
                return Err("the destination is gone".to_string());
            }
            self.writes.set(self.writes.get() + 1);
            Ok(())
        }
    }

    impl std::fmt::Debug for Proxy<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Proxy({:?})", self.ds)
        }
    }

    impl AccessMethod for Proxy<'_> {
        fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
            AccessMethod::get_buckets(self.ds)
        }
        fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
            AccessMethod::get_bucket(self.ds, bucket_id)
        }
        fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
            AccessMethod::create_bucket(self.ds, bucket)
        }
        fn get_events(
            &self,
            bucket_id: &str,
            start: Option<DateTime<Utc>>,
            end: Option<DateTime<Utc>>,
            limit: Option<u64>,
        ) -> Result<Vec<Event>, String> {
            (self.before_fetch)(self.fetches.replace(self.fetches.get() + 1));
            AccessMethod::get_events(self.ds, bucket_id, start, end, limit)
        }
        fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
            self.write()?;
            AccessMethod::insert_events(self.ds, bucket_id, events)
        }
        fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
            AccessMethod::get_event_count(self.ds, bucket_id)
        }
        fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
            self.write()?;
            AccessMethod::heartbeat(self.ds, bucket_id, event, duration)
        }
        fn delete_events_by_id(&self, bucket_id: &str, ids: Vec<i64>) -> Result<(), String> {
            AccessMethod::delete_events_by_id(self.ds, bucket_id, ids)
        }
    }

    fn event(at: DateTime<Utc>, seconds: i64, label: &str) -> Event {
        serde_json::from_value(serde_json::json!({
            "timestamp": at.to_rfc3339(), "duration": seconds, "data": {"label": label}
        }))
        .unwrap()
    }

    /// A source with `EVENTS` events of eight seconds, one every ten from the returned time on.
    fn source() -> (Datastore, DateTime<Utc>) {
        let ds = Datastore::new_in_memory(false);
        let bucket: Bucket = serde_json::from_value(serde_json::json!({
            "id": "bucket-0", "type": "test", "hostname": "device-0", "client": "test"
        }))
        .unwrap();
        ds.create_bucket(&bucket).unwrap();
        let first = Utc::now() - Duration::hours(1);
        let events: Vec<Event> = (0..EVENTS)
            .map(|i| event(first + Duration::seconds(i * 10), 8, &format!("e{i}")))
            .collect();
        ds.insert_events("bucket-0", &events).unwrap();
        ds.force_commit().unwrap();
        (ds, first)
    }

    /// Time, duration and label of the events in a bucket, oldest first.
    fn events(ds: &Datastore, bucket_id: &str) -> Vec<(DateTime<Utc>, Duration, String)> {
        let mut events: Vec<_> = ds
            .get_events(bucket_id, None, None, None)
            .unwrap_or_default()
            .iter()
            .map(|e| (e.timestamp, e.duration, e.data["label"].to_string()))
            .collect();
        events.sort();
        events
    }

    fn times(ds: &Datastore, bucket_id: &str) -> Vec<DateTime<Utc>> {
        events(ds, bucket_id).into_iter().map(|e| e.0).collect()
    }

    #[test]
    fn interrupted_sync_leaves_no_gap() {
        let mut partial_passes = 0;
        for fails_at in 0.. {
            let (src, first) = source();
            let all = events(&src, "bucket-0");
            let dest = Datastore::new_in_memory(false);
            let mut proxy = Proxy::new(&dest);
            proxy.fails_at = fails_at;
            let first_pass = sync_datastores(&src, &proxy, false, None, &SyncSpec::default());

            let written = events(&dest, SYNCED);
            assert_eq!(
                written,
                all[..written.len()],
                "stopped at write {fails_at}: what is there must be complete up to its newest event"
            );
            if !written.is_empty() && written.len() < all.len() {
                partial_passes += 1;
            }

            // The source goes on recording, so the next pass splits its pages elsewhere.
            let more: Vec<Event> = (EVENTS..EVENTS + 7)
                .map(|i| event(first + Duration::seconds(i * 10), 8, &format!("e{i}")))
                .collect();
            src.insert_events("bucket-0", &more).unwrap();
            src.force_commit().unwrap();
            sync_datastores(&src, &dest, false, None, &SyncSpec::default()).unwrap();
            assert_eq!(
                events(&dest, SYNCED),
                events(&src, "bucket-0"),
                "stopped at write {fails_at}: the next pass must bring the rest, once and whole"
            );
            if first_pass.is_ok() {
                break;
            }
        }
        assert!(
            partial_passes >= 3,
            "the passes were not interrupted halfway"
        );
    }

    #[test]
    fn a_page_of_events_with_one_timestamp_between_others_is_synced() {
        // The page in the middle is fetched twice, and must not be taken for one that changed in
        // the meantime.
        let ds = Datastore::new_in_memory(false);
        ds.create_bucket(&source().0.get_bucket("bucket-0").unwrap())
            .unwrap();
        let first = Utc::now() - Duration::hours(1);
        let mut events = vec![event(first, 8, "before")];
        for i in 0..BATCH_SIZE as i64 {
            events.push(event(first + Duration::minutes(1), 0, &format!("tied {i}")));
            events.push(event(first + Duration::minutes(2 + i), 8, "after"));
        }
        ds.insert_events("bucket-0", &events).unwrap();
        ds.force_commit().unwrap();

        let dest = Datastore::new_in_memory(false);
        for _ in 0..2 {
            sync_datastores(&ds, &dest, false, None, &SyncSpec::default()).unwrap();
            assert_eq!(times(&dest, SYNCED), times(&ds, "bucket-0"));
        }
    }

    #[test]
    fn a_source_that_changes_during_a_sync_leaves_no_gap_and_no_double() {
        // While the pages are written, an importer adds six older events to the source, more than
        // a page, or somebody deletes one. A page that was planned before then no longer reaches
        // down to the one before it, or it reaches into it.
        const DELETED: i64 = 12;
        for (delete, at) in [false, true]
            .into_iter()
            .flat_map(|delete| (0..12).map(move |at| (delete, at)))
        {
            let (src, first) = source();
            let time = |i: i64| first + Duration::seconds(i * 10);
            let change = || {
                if delete {
                    let id = src
                        .get_events("bucket-0", None, None, None)
                        .unwrap()
                        .iter()
                        .find(|e| e.timestamp == time(DELETED))
                        .and_then(|e| e.id)
                        .unwrap();
                    src.delete_events_by_id("bucket-0", vec![id]).unwrap();
                } else {
                    let imported: Vec<Event> = (0..6)
                        .map(|i| time(12) + Duration::milliseconds(8_500 + i * 100))
                        .map(|at| event(at, 0, "imported"))
                        .collect();
                    src.insert_events("bucket-0", &imported).unwrap();
                }
                src.force_commit().unwrap();
            };
            let dest = Datastore::new_in_memory(false);
            let mut proxy = Proxy::new(&src);
            proxy.before_fetch = Box::new(|n| {
                if n == at {
                    change();
                }
            });
            let how_often = || -> Vec<usize> {
                let got = times(&dest, SYNCED);
                (0..EVENTS)
                    .map(|i| got.iter().filter(|t| **t == time(i)).count())
                    .collect()
            };
            // The pass may end early, but it must not write anything twice: in a longer history
            // than this one, no later pass looks so far back.
            let _ = sync_datastores(&proxy, &dest, false, None, &SyncSpec::default());
            let counts = how_often();
            assert!(
                counts.iter().all(|n| *n <= 1),
                "delete: {delete}, before fetch {at}: {counts:?}"
            );

            // A pass that takes over a deletion reports an error, too.
            for _ in 0..2 {
                let _ = sync_datastores(&src, &dest, false, None, &SyncSpec::default());
            }
            for (i, count) in (0..).zip(how_often()) {
                assert!(
                    count == 1 || (delete && i == DELETED && count == 0),
                    "delete: {delete}, before fetch {at}: event {i} is there {count} times"
                );
            }
        }
    }
}

#[cfg(test)]
mod hostname_sanitize_tests {
    use super::sanitize_hostname;

    #[test]
    fn poco_f8_ultra_matches_android() {
        // The contract Erik asked for on ActivityWatch/aw-server-rust#697:
        // whitespace-only replace would produce "POCO_F8_Ultra" and fork the
        // day aw-android#272 migrates the phone's hostname column.
        assert_eq!(sanitize_hostname("POCO F8 Ultra"), "poco_f8_ultra");
        // Case-only fork: no whitespace, but Android still lowercases.
        assert_eq!(sanitize_hostname("PIXEL8"), "pixel8");
        // Dotted desktop hostname: punctuation becomes `_`.
        assert_eq!(
            sanitize_hostname("erb-m2.localdomain"),
            "erb-m2_localdomain"
        );
    }

    #[test]
    fn android_device_hostname_contract() {
        // Byte-identical to aw-android DeviceHostnameTest.kt.
        assert_eq!(sanitize_hostname("Pixel 8"), "pixel_8");
        assert_eq!(sanitize_hostname("My-Phone_1"), "my-phone_1");
        assert_eq!(sanitize_hostname("  Pixel  8  "), "pixel_8");
        assert_eq!(sanitize_hostname(""), "unknown");
        assert_eq!(sanitize_hostname("   "), "unknown");
        assert_eq!(sanitize_hostname("***"), "unknown");
        // Whitespace + punctuation only: the get_or_create pull-refuse path.
        assert_eq!(sanitize_hostname(" * "), "unknown");
        assert_eq!(sanitize_hostname(" !!! "), "unknown");
        assert_eq!(sanitize_hostname("PIXEL8"), "pixel8");
        assert_eq!(
            sanitize_hostname("erb-m2.localdomain"),
            "erb-m2_localdomain"
        );
    }
}

#[cfg(test)]
mod peer_isolation_tests {
    use super::*;

    use aw_models::Bucket;

    fn bucket(id: &str, hostname: &str) -> Bucket {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "type": "test",
            "hostname": hostname,
            "client": "test"
        }))
        .unwrap()
    }

    fn peer_db(label: &str, hostname: &str, path: PathBuf) -> RemoteDb {
        RemoteDb {
            hostname: hostname.to_string(),
            device_id: label.to_string(),
            path,
            size: 0,
        }
    }

    fn dummy_report() -> SyncReport {
        SyncReport::new(SyncMode::Pull)
    }

    /// A Datastore whose parent dir does not exist: `Datastore::new` still
    /// succeeds (open is lazy on the worker thread), but `sync_datastores`
    /// fails. Unique per call so the test is hermetic.
    fn unreadable_peer(label: &str) -> Datastore {
        let path = std::env::temp_dir().join(format!(
            "aw-sync-missing-{}-{}/peer.db",
            label,
            crate::util::unique_test_suffix(),
        ));
        create_datastore(&path).expect("path is valid UTF-8")
    }

    /// A broken peer listed first must not prevent a healthy sibling from
    /// importing. This is the daemon-path #688 abort: `sync_run` used `?` on
    /// each remote, so the first unreadable db skipped every peer after it.
    #[test]
    fn broken_peer_does_not_skip_healthy_sibling() {
        let healthy = Datastore::new_in_memory(false);
        healthy
            .create_bucket(&bucket("aw-watcher-window", "host-ok"))
            .unwrap();
        let dest = Datastore::new_in_memory(false);
        let broken = unreadable_peer("sibling");

        let db_a = peer_db("dev-a", "host-broken", PathBuf::from("/nonexistent-a.db"));
        let db_b = peer_db("dev-b", "host-ok", PathBuf::from("/nonexistent-b.db"));
        let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> =
            vec![(&db_a, &broken), (&db_b, &healthy)];
        let mut report = dummy_report();
        pull_from_remotes(&remotes, &dest, &SyncSpec::default(), &mut report, false)
            .expect("partial failure must be Ok");

        let dest_buckets = dest.get_buckets().unwrap();
        assert!(
            dest_buckets.contains_key("aw-watcher-window-synced-from-host-ok"),
            "healthy sibling must still import, got: {:?}",
            dest_buckets.keys().collect::<Vec<_>>()
        );
        broken.close();
        healthy.close();
        dest.close();
    }

    #[test]
    fn all_peers_failing_is_still_err() {
        let dest = Datastore::new_in_memory(false);
        let broken_a = unreadable_peer("all-a");
        let broken_b = unreadable_peer("all-b");

        let db_a = peer_db("dev-a", "host-a", PathBuf::from("/nonexistent-a.db"));
        let db_b = peer_db("dev-b", "host-b", PathBuf::from("/nonexistent-b.db"));
        let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> =
            vec![(&db_a, &broken_a), (&db_b, &broken_b)];
        let mut report = dummy_report();
        let err = pull_from_remotes(&remotes, &dest, &SyncSpec::default(), &mut report, false)
            .expect_err("total failure must be Err");
        assert!(
            err.contains("all 2 peers failed"),
            "error should report total failure, got: {err}"
        );
        broken_a.close();
        broken_b.close();
        dest.close();
    }

    #[test]
    fn no_discovered_peers_is_ok() {
        let mut report = dummy_report();
        let opened = open_peer_datastores(&[], &mut report, false).expect("zero peers is a no-op");
        assert!(opened.is_empty());
    }

    #[test]
    fn missing_peer_file_is_open_failure() {
        // Peer open is read-only and fails on a missing file.
        // create_datastore would have succeeded (lazy worker) and hidden this.
        let missing = std::env::temp_dir().join(format!(
            "aw-sync-missing-open-{}/nope.db",
            crate::util::unique_test_suffix(),
        ));
        let db = peer_db("dev-missing", "host-missing", missing);
        let mut report = dummy_report();
        let err =
            open_peer_datastores(&[db], &mut report, false).expect_err("missing file must be Err");
        assert!(
            err.contains("all 1 discovered peers failed to open"),
            "error should report total open failure, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn all_open_failures_is_err() {
        use std::os::unix::ffi::OsStringExt;
        let bad = PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/aw-sync-\xff.db".to_vec(),
        ));
        let db = peer_db("dev-bad", "host-bad", bad);
        let mut report = dummy_report();
        let err = open_peer_datastores(&[db], &mut report, false)
            .expect_err("all open failures must be Err");
        assert!(
            err.contains("all 1 discovered peers failed to open"),
            "error should report total open failure, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn mixed_open_keeps_the_readable_peer() {
        use std::os::unix::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!(
            "aw-sync-open-mix-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&dir).unwrap();
        let good = dir.join("peer.db");
        // open_peer_datastore is read-only: needs a current-version sqlite
        // file with schema. Datastore::new is WAL-lazy, so checkpoint after
        // close or the immutable probe sees a torn image.
        {
            let ds = create_datastore(&good).unwrap();
            ds.create_bucket(&bucket("aw-watcher-window", "host-ok"))
                .unwrap();
            ds.force_commit().unwrap();
            ds.close();
            let conn = rusqlite::Connection::open(&good).unwrap();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        let bad = PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/aw-sync-\xff-mix.db".to_vec(),
        ));
        let db_bad = peer_db("dev-bad", "host-bad", bad);
        let db_good = peer_db("dev-good", "host-ok", good);
        let mut report = dummy_report();
        let opened = open_peer_datastores(&[db_bad, db_good], &mut report, false)
            .expect("partial open failure must be Ok");
        assert_eq!(opened.len(), 1);
        for (_, ds) in opened {
            ds.close();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_skip_plus_open_failure_counts_only_failures() {
        // Incompatible-version skips must not inflate the all-fail count.
        let dir = std::env::temp_dir().join(format!(
            "aw-sync-open-vermix-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.db");
        {
            let conn = rusqlite::Connection::open(&old).unwrap();
            // Hermetic: pick a version guaranteed incompatible for any realistic
            // schema bump, instead of a hardcoded value that goes stale when
            // NEWEST_DB_VERSION reaches it.
            conn.pragma_update(None, "user_version", aw_datastore::NEWEST_DB_VERSION + 1000)
                .unwrap();
        }
        let missing = dir.join("missing.db");
        let db_old = peer_db("dev-old", "host-old", old);
        let db_missing = peer_db("dev-missing", "host-missing", missing);
        let mut report = dummy_report();
        let err = open_peer_datastores(&[db_old, db_missing], &mut report, false)
            .expect_err("hard open failure with no usable peer is Err");
        assert!(
            err.contains("all 1 discovered peers failed to open"),
            "count must be hard failures only, not discovered paths, got: {err}"
        );
        assert!(
            !err.contains("all 2 discovered peers failed to open"),
            "must not count the version-mismatch skip as an open failure, got: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A peer staging db last written by an older aw-sync (user_version 4)
    /// has the same tables as v6; only indexes differ. It must be imported,
    /// not skipped as incompatible (regression from #700).
    #[test]
    fn pull_imports_v4_peer_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let now = chrono::Utc::now();
        let now_ns = now.timestamp_nanos_opt().unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE buckets (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT UNIQUE NOT NULL,
                    type TEXT NOT NULL,
                    client TEXT NOT NULL,
                    hostname TEXT NOT NULL,
                    created TEXT NOT NULL,
                    data_deprecated TEXT DEFAULT '{}',
                    data TEXT NOT NULL DEFAULT '{}'
                );
                CREATE INDEX bucket_id_index ON buckets(id);
                CREATE TABLE events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    bucketrow INTEGER NOT NULL,
                    starttime INTEGER NOT NULL,
                    endtime INTEGER NOT NULL,
                    data TEXT NOT NULL,
                    FOREIGN KEY (bucketrow) REFERENCES buckets(id)
                );
                CREATE INDEX events_bucketrow_index ON events(bucketrow);
                CREATE INDEX events_starttime_index ON events(starttime);
                CREATE INDEX events_endtime_index ON events(endtime);
                CREATE TABLE key_value (
                    key TEXT PRIMARY KEY,
                    value TEXT,
                    last_modified NUMBER NOT NULL
                );
                PRAGMA user_version = 4;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO buckets (name, type, client, hostname, created)
                 VALUES ('aw-watcher-window_host-v4', 'currentwindow', 'aw-watcher-window',
                         'host-v4', ?1)",
                [now.to_rfc3339()],
            )
            .unwrap();
            for i in 1..=3i64 {
                let start = now_ns - i * 3_600_000_000_000;
                conn.execute(
                    "INSERT INTO events (bucketrow, starttime, endtime, data)
                     VALUES (1, ?1, ?2, '{\"app\": \"x\"}')",
                    [start, start + 60_000_000_000],
                )
                .unwrap();
            }
        }

        let db = peer_db("dev-v4", "host-v4", path);
        let mut report = dummy_report();
        let opened = open_peer_datastores(&[db], &mut report, true).expect("v4 peer must open");
        assert_eq!(opened.len(), 1, "v4 peer must not be skipped: {report:?}");

        let dest = Datastore::new_in_memory(false);
        let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> = opened
            .iter()
            .map(|(db, ds)| (db, ds as &dyn AccessMethod))
            .collect();
        pull_from_remotes(&remotes, &dest, &SyncSpec::default(), &mut report, false)
            .expect("pull from v4 peer must succeed");
        let events = dest
            .get_events(
                "aw-watcher-window_host-v4-synced-from-host-v4",
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(events.len(), 3);
        for (_, ds) in opened {
            ds.close();
        }
        dest.close();
    }

    #[test]
    fn broken_peer_records_as_failed_when_record_peers() {
        let dir = std::env::temp_dir().join(format!(
            "aw-sync-failed-rec-{}",
            crate::util::unique_test_suffix(),
        ));
        let db = peer_db("dev-failed", "host-failed", dir.join("nope.db"));
        let mut report = dummy_report();
        let _err =
            open_peer_datastores(&[db], &mut report, true).expect_err("missing file must be Err");
        assert_eq!(report.peers.len(), 1, "one peer entry expected");
        let peer = &report.peers[0];
        assert_eq!(peer.device_id, "dev-failed");
        assert!(
            matches!(peer.outcome, crate::report::PeerOutcome::Failed { .. }),
            "broken peer must record as Failed, got: {:?}",
            peer.outcome
        );
    }

    #[test]
    fn version_incompatible_peer_records_as_skipped_when_record_peers() {
        let dir = std::env::temp_dir().join(format!(
            "aw-sync-version-skip-rec-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.db");
        {
            let conn = rusqlite::Connection::open(&old).unwrap();
            conn.pragma_update(None, "user_version", aw_datastore::NEWEST_DB_VERSION + 1000)
                .unwrap();
        }
        let db = peer_db("dev-old", "host-old", old.clone());
        let mut report = dummy_report();
        open_peer_datastores(&[db], &mut report, true)
            .expect("version-skip only must be Ok (no hard failures)");
        assert_eq!(report.peers.len(), 1, "one peer entry expected");
        let peer = &report.peers[0];
        assert_eq!(peer.device_id, "dev-old");
        assert!(
            matches!(peer.outcome, crate::report::PeerOutcome::Skipped { .. }),
            "version-incompatible peer must record as Skipped, got: {:?}",
            peer.outcome
        );
        if let crate::report::PeerOutcome::Skipped { reason } = &peer.outcome {
            assert!(!reason.is_empty(), "skipped reason must not be empty");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Regression guard for ActivityWatch/aw-server-rust#709.
///
/// The daemon's peer discovery (sync_run with no path_db) must select 3-level
/// Android peers (`{hostname}/{device_id}/*.db`) in addition to legacy 2-level
/// ones.  Before the fix it used only the 2-level walker and reported
/// "Found 0 remote db files" for any Android peer.
#[cfg(test)]
mod daemon_peer_discovery_tests {
    use super::*;

    /// Uses `tempfile::tempdir()` for a directory name unique per call, not
    /// per-process: the three tests here run on parallel threads within the
    /// same process, so a pid+timestamp name (as used elsewhere in this file)
    /// can collide and make them share one directory (flaky, reproduced
    /// locally by Erik — ActivityWatch/aw-server-rust#710).
    /// `keep()` detaches the `TempDir` guard so the directory survives past
    /// this function, matching the manual `fs::remove_dir_all` cleanup each
    /// test already does.
    fn temp_dir() -> PathBuf {
        tempfile::tempdir().unwrap().keep()
    }

    fn touch(path: &PathBuf) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"").unwrap();
    }

    fn write_sized(path: &PathBuf, size: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![0u8; size]).unwrap();
    }

    // Thin wrapper so tests exercise the actual production discovery path,
    // not a copy that can silently diverge.
    fn discover(sync_root: &Path, own_device_id: &str) -> crate::util::RemoteSelection {
        super::discover_peers(sync_root, own_device_id).unwrap()
    }

    /// Simulates the daemon peer-discovery path (path_db = None) against a
    /// sync root that contains only a 3-level Android peer.
    #[test]
    fn daemon_discovers_three_level_android_peer() {
        let sync_root = temp_dir();
        // Android 3-level layout: {hostname}/{device_id}/sync.db
        touch(
            &sync_root
                .join("poco_f8_ultra")
                .join("41662faa-1234-5678-9abc-def012345678")
                .join("sync.db"),
        );

        let selection = discover(&sync_root, "local-device-id");

        assert_eq!(
            selection.selected.len(),
            1,
            "daemon must discover the Android 3-level peer; got: {:?}",
            selection.selected
        );
        assert_eq!(selection.selected[0].hostname, "poco_f8_ultra");
        assert_eq!(
            selection.selected[0].device_id,
            "41662faa-1234-5678-9abc-def012345678"
        );

        let _ = fs::remove_dir_all(&sync_root);
    }

    /// Verify the 2-level walker still finds legacy desktop peers so the
    /// union does not regress backward compatibility.
    #[test]
    fn daemon_discovers_two_level_legacy_peer() {
        let sync_root = temp_dir();
        touch(&sync_root.join("legacy-desktop-device").join("test.db"));

        let selection = discover(&sync_root, "local-device-id");

        assert_eq!(
            selection.selected.len(),
            1,
            "daemon must still discover the 2-level legacy peer; got: {:?}",
            selection.selected
        );
        assert_eq!(selection.selected[0].device_id, "legacy-desktop-device");

        let _ = fs::remove_dir_all(&sync_root);
    }

    /// Both a 3-level Android peer and a 2-level legacy peer must both be
    /// selected (different device IDs — no deduplication needed).
    #[test]
    fn daemon_discovers_mixed_layout_peers() {
        let sync_root = temp_dir();
        // 3-level Android peer
        touch(
            &sync_root
                .join("poco_f8_ultra")
                .join("android-dev-id")
                .join("sync.db"),
        );
        // 2-level legacy desktop peer
        touch(&sync_root.join("desktop-dev-id").join("test.db"));

        let selection = discover(&sync_root, "local-device-id");

        assert_eq!(
            selection.selected.len(),
            2,
            "daemon must discover both Android and legacy peers; got: {:?}",
            selection.selected
        );

        let _ = fs::remove_dir_all(&sync_root);
    }

    /// When the same device_id appears in both the 3-level (Android) and the
    /// 2-level (legacy) layout — e.g. a desktop that was migrated from an old
    /// sync directory — `discover_peers` must return exactly one entry for that
    /// device, keeping the larger file.
    ///
    /// The two fixtures use deliberately different sizes, with the *smaller*
    /// file's path sorting first alphabetically ("new-hostname/..." <
    /// "shared-device-id/..."). That makes the assertion exercise the
    /// largest-file tie-break in `select_remote_dbs_detailed` specifically —
    /// with two identically-sized fixtures the path-ordering tie-break alone
    /// would pick the same winner, so that variant would still pass even if
    /// the size comparison were silently dropped.
    #[test]
    fn daemon_deduplicates_same_device_in_both_layouts() {
        let sync_root = temp_dir();
        let device_id = "shared-device-id";

        // 3-level entry for the same device (e.g. after a hostname rename) —
        // smaller file; must lose despite its path sorting first.
        write_sized(
            &sync_root
                .join("new-hostname")
                .join(device_id)
                .join("sync.db"),
            8,
        );
        // 2-level legacy entry for the same device_id — the larger file,
        // must be the one selected.
        let legacy_path = sync_root.join(device_id).join("test.db");
        write_sized(&legacy_path, 64);

        let selection = discover(&sync_root, "local-device-id");

        assert_eq!(
            selection.selected.len(),
            1,
            "duplicate device_id across layouts must be collapsed to one; got selected: {:?}, skipped: {:?}",
            selection.selected,
            selection.skipped,
        );
        assert_eq!(
            selection.selected[0].device_id, device_id,
            "the surviving entry must be for the shared device_id"
        );
        assert_eq!(
            selection.selected[0].path, legacy_path,
            "the larger (legacy 2-level) file must survive, not the smaller 3-level one"
        );
        assert_eq!(
            selection.skipped.len(),
            1,
            "the other layout entry must be reported as skipped"
        );

        let _ = fs::remove_dir_all(&sync_root);
    }

    /// A leftover own-device root db (`{root}/{own_device_id}/test.db` — the
    /// #682 artefact every desktop that ran the old daemon still has, sometimes
    /// over 1 GB) must be excluded from discovery.  The 3-level peer alongside
    /// it must still be selected, and the own db must appear in neither
    /// `selected` nor `skipped`.
    #[test]
    fn daemon_excludes_own_device_root_db_alongside_three_level_peer() {
        let sync_root = temp_dir();
        let own_id = "aaaa-0000-own-device-id";

        // Old daemon's own staging db at the 2-level root path: {own_id}/test.db
        touch(&sync_root.join(own_id).join("test.db"));

        // A genuine 3-level Android peer that must survive discovery
        touch(
            &sync_root
                .join("poco_f8_ultra")
                .join("bbbb-1111-android-peer")
                .join("sync.db"),
        );

        let selection = discover(&sync_root, own_id);

        assert_eq!(
            selection.selected.len(),
            1,
            "own-device root db must not be selected; only the 3-level peer must be; got: {:?}",
            selection.selected
        );
        assert_eq!(selection.selected[0].device_id, "bbbb-1111-android-peer");

        let own_in_skipped = selection.skipped.iter().any(|s| s.db.device_id == own_id);
        assert!(
            !own_in_skipped,
            "own-device root db must not appear in skipped list either"
        );

        let _ = fs::remove_dir_all(&sync_root);
    }
}
