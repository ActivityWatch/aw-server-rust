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

use aw_datastore::{Datastore, DatastoreError, PrivacyFilterEngine};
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
        }
    }
}

/// Stable tag identifying a sync root, so one root's cursors cannot be read as
/// another's (ActivityWatch/aw-server-rust#789).
///
/// FNV-1a rather than `DefaultHasher`: std makes no stability promise for the
/// latter across releases, and an unstable tag would silently reset every
/// user's cursors. It also avoids a new dependency — `sha2` is only pulled in
/// by the optional `sync-v2` feature.
fn sync_root_tag(sync_root: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sync_root.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// aw-sync's local state dir, next to `last-sync-report.json`.
///
/// Override with `AW_SYNC_CURSORS_DIR` (absolute path) for relocation.
fn cursor_store_dir() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("AW_SYNC_CURSORS_DIR") {
        if !p.is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    // Read-only resolution: aw-sync follows whichever dir the server uses, and
    // must not migrate it (same contract as `report::last_report_path`).
    aw_server::dirs::data_dir_path()
        .map(|dir| dir.join("aw-sync"))
        .map_err(|_| "Could not get data dir".to_string())
}

/// Path of the pull-cursor store for `sync_root`, inside `dir`.
fn cursor_store_path_in(dir: &Path, sync_root: &Path) -> PathBuf {
    dir.join(format!("cursors-{}.db", sync_root_tag(sync_root)))
}

/// Path of the pull-cursor store for `sync_root` in aw-sync's local state dir.
///
/// The store must not live in the sync root: that directory is shared state
/// (Dropbox/Syncthing/NFS/USB), so a live sqlite file there gets replicated to
/// every peer, invites cloud-sync conflict on a file nobody else reads, and
/// breaks the "each device only writes files it owns" invariant
/// (ActivityWatch/aw-server-rust#682). Root-scoping keeps two configured sync
/// roots from sharing one peer's progress; `cursor_key` already carries the
/// source device id, so no per-device subdirectory is needed
/// (ActivityWatch/aw-server-rust#789).
fn cursor_store_path(sync_root: &Path) -> Result<PathBuf, String> {
    // Both daemon and one-shot pulls must use the same local checkpoints,
    // even if one uses a relative path, a trailing slash or a symlink.
    let root = sync_root
        .canonicalize()
        .map_err(|e| format!("Cannot resolve sync root '{}': {e}", sync_root.display()))?;
    Ok(cursor_store_path_in(&cursor_store_dir()?, &root))
}

/// Checkpoints describe writes to one destination, not just reads from a root.
/// Include the server endpoint and reported device id: named/testing servers
/// may share a local data directory (and even a device id), but not history.
fn cursor_store_path_for_destination(
    sync_root: &Path,
    client: &AwClient,
    device_id: &str,
) -> Result<PathBuf, String> {
    let root_path = cursor_store_path(sync_root)?;
    // JSON encodes the pair unambiguously, including user-controlled ids.
    let destination =
        serde_json::to_string(&(client.baseurl.as_str(), device_id)).map_err(|e| e.to_string())?;
    let tag = sync_root_tag(Path::new(&destination));
    let root_stem = root_path.file_stem().unwrap().to_string_lossy();
    Ok(root_path.with_file_name(format!("{root_stem}-{tag}.db")))
}

/// Open (or create) the pull-cursor datastore at `path`.
fn open_or_create_cursor_ds(path: &Path) -> Result<Datastore, String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create cursor dir {}: {e}", dir.display()))?;
    }
    let ds = create_datastore(path)?;
    // Datastore opens SQLite lazily on its worker. Probe it before handing the
    // store to sync, so a dead worker takes the advertised timestamp fallback.
    if let Err(e) = ds.force_commit() {
        ds.close();
        return Err(format!(
            "Failed to open cursor datastore {}: {e:?}",
            path.display()
        ));
    }
    Ok(ds)
}

/// Rowids belong to the selected SQLite file, not just its advertised device.
/// Both daemon and CLI pulls enter through `pull_from_remotes`, so canonical
/// aliases of the same selected file share progress. Old device-only keys are
/// intentionally not migrated: their file of origin is unknown, so replay.
fn source_cursor_identity(db: &RemoteDb) -> Result<String, String> {
    let path = db.path.canonicalize().map_err(|e| {
        format!(
            "Could not identify source database {}: {e}",
            db.path.display()
        )
    })?;
    serde_json::to_string(&("source-file-v1", &db.device_id, utf8_db_path(&path)?))
        .map_err(|e| e.to_string())
}

/// Key identifying the last-synced source rowid for a source identity/bucket pair.
///
/// Components are joined with U+001F (ASCII unit separator). Any U+001F within
/// a component is percent-encoded as `%1F` so the separator remains unambiguous
/// even for user-controlled device and bucket IDs that may contain control chars.
fn cursor_key(src_device_id: &str, bucket_id: &str) -> String {
    // Escape `%` before `\u{1f}` so that a literal `%1F` in an input string
    // cannot collide with an escaped unit-separator: "A%1F" → "A%251F" while
    // "A\u{1f}" → "A%1F", keeping the two distinct.
    let enc = |s: &str| s.replace('%', "%25").replace('\u{1f}', "%1F");
    format!("sync.cursor.{}\u{1f}{}", enc(src_device_id), enc(bucket_id))
}

/// Keep both sides in a single committed value. The count detects a destination
/// restored to a smaller backup while this local cursor file stayed current.
/// It cannot detect replacement with a different history of equal or greater size.
#[derive(serde::Serialize, serde::Deserialize)]
struct RowidCursor {
    source_rowid: i64,
    destination_count: i64,
}

fn load_rowid_cursor(cds: &Datastore, ck: &str) -> Result<Option<RowidCursor>, String> {
    match cds.get_key_value(ck) {
        Err(DatastoreError::NoSuchKey(_)) => Ok(None),
        Err(e) => Err(format!("Failed to read sync cursor: {e:?}")),
        // Older integer-only cursors have no destination checkpoint. Replay
        // once with dedup rather than trusting a possibly stale high watermark.
        Ok(value) => Ok(Some(serde_json::from_str(&value).unwrap_or_else(|_| {
            warn!("Sync cursor lacks a destination checkpoint; replaying from the beginning");
            RowidCursor {
                source_rowid: 0,
                destination_count: 0,
            }
        }))),
    }
}

/// Persist the rowid cursor only after destination writes are durable.
///
/// Sync writes request commit-before-ack. Keep the final flush as a
/// barrier: recording progress before durability could skip a lost page.
fn persist_rowid_cursor(
    ds_to: &dyn AccessMethod,
    cds: &Datastore,
    ck: &str,
    max_rowid: i64,
    destination_count: i64,
    bucket_id: &str,
) -> Result<(), String> {
    ds_to.flush().map_err(|e| {
        format!("Failed to flush destination before persisting sync cursor for '{bucket_id}': {e}")
    })?;
    let cursor = RowidCursor {
        source_rowid: max_rowid,
        destination_count,
    };
    let value = serde_json::to_string(&cursor).map_err(|e| e.to_string())?;
    cds.set_key_value_and_commit(ck, &value)
        .map_err(|e| format!("Failed to commit sync cursor for '{bucket_id}': {e:?}"))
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
///
/// Pull cursors are stored locally and keyed by `sync_spec.path`, the sync root.
/// Callers whose `path` is a host subfolder use [`sync_run_with_cursor_root`].
pub fn sync_run(
    client: &AwClient,
    sync_spec: &SyncSpec,
    mode: SyncMode,
) -> Result<SyncReport, Box<dyn Error>> {
    sync_run_with_cursor_root(client, sync_spec, mode, sync_spec.path.as_path())
}

/// [`sync_run`] with an explicit sync root used to identify the pull-cursor
/// store.
///
/// Every pull of a given peer must resolve the same cursor store, whatever
/// `sync_spec.path` points at; otherwise one pull mode replays rows another
/// mode already copied. Pass the sync **root**: the store path is derived from
/// it (see [`cursor_store_path`]), so passing a peer host folder would split
/// one root's cursors across files.
pub(crate) fn sync_run_with_cursor_root(
    client: &AwClient,
    sync_spec: &SyncSpec,
    mode: SyncMode,
    cursor_root: &Path,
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
    let ds_localremote = match maybe_setup_local_remote(sync_spec.path.as_path(), device_id, mode) {
        Ok(ds) => ds,
        Err(e) => {
            // Without this, `aw-sync status` keeps showing the last good pass.
            let e = sync_dir_error(sync_spec.path.as_path(), e.as_ref());
            report.capture_warnings([e.clone()]);
            report.finish();
            crate::report::persist_last_report_warn(&report);
            return Err(e.into());
        }
    };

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
    let pulling = mode == SyncMode::Pull || mode == SyncMode::Both;
    let mut ds_remotes = Vec::new();
    let mut open_err: Option<String> = None;
    if pulling {
        match open_peer_datastores(&selection.selected, &mut report, true) {
            Ok(opened) => ds_remotes = opened,
            Err(e) => open_err = Some(e),
        }
    }

    if !ds_remotes.is_empty() {
        info!(
            "Found {} remote datastores: {:?}",
            ds_remotes.len(),
            ds_remotes.iter().map(|(_, ds)| ds).collect::<Vec<_>>()
        );
    }

    // Open the local cursor store so aw-sync can resume from the last-seen
    // source rowid rather than the destination's newest timestamp — fixing
    // late-arriving backfill blindness (#696). It lives in aw-sync's own
    // state dir, scoped to root and destination, never in the (shared)
    // sync root (#789).
    // Non-fatal: an unavailable cursor store or legacy destination takes
    // the timestamp path. Real flush errors still fail closed.
    let cursor_ds = if pulling {
        cursor_store_path_for_destination(cursor_root, client, device_id)
            .and_then(|path| open_or_create_cursor_ds(&path))
            .map_err(|e| {
                warn!("Could not open cursor datastore: {e}; falling back to timestamp-based sync");
            })
            .ok()
    } else {
        None
    };
    let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> = ds_remotes
        .iter()
        .map(|(db, ds)| (db, ds as &dyn AccessMethod))
        .collect();
    let peers = pulling.then_some(match open_err {
        Some(e) => Err(e),
        None => Ok(remotes.as_slice()),
    });
    let staging = ds_localremote.as_ref().map(|ds| ds as &dyn AccessMethod);
    let pass_result = pull_then_push(
        peers,
        client,
        staging,
        device_id,
        sync_spec,
        &mut report,
        cursor_ds.as_ref(),
    );
    // Close the cursor datastore on both paths: a long-lived daemon must
    // not leak the connection across failed passes.
    if let Some(cds) = cursor_ds {
        cds.close();
    }
    if let Err(e) = pass_result {
        report.finish();
        crate::report::persist_last_report_warn(&report);
        close_opened_datastores(&ds_remotes, &ds_localremote);
        return Err(e.into());
    }

    if let Some(ds_local) = &ds_localremote {
        let written = sync_spec.path.join(device_id);
        let own = OwnIdentity::new(&info.hostname, device_id);
        report.capture_warnings(shared_folder_warning(client, ds_local, &own, &written));
        report.capture_warnings(other_folder_warnings(
            client,
            &sync_spec.path,
            &written,
            &own,
        ));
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

/// Peers opened for a pull, or why none could be opened.
type OpenedPeers<'a> = Result<&'a [(&'a RemoteDb, &'a dyn AccessMethod)], String>;

/// One pass's pull phase, then its push phase.
///
/// `peers` is `None` when the pass does not pull, and `Err` when every
/// discovered peer failed to open. `staging` is `None` when it does not push.
///
/// A failed pull is about other devices' data and must not stop this device
/// publishing its own: when one bad peer breaks every device's pull, an early
/// return meant none of them pushed, so the outage spread to the whole sync
/// group (ActivityWatch/aw-server-rust#875, item 8). The push therefore always
/// runs. A pull failure is recorded and returned after it; when the push fails
/// too, both errors are returned.
fn pull_then_push(
    peers: Option<OpenedPeers<'_>>,
    local: &dyn AccessMethod,
    staging: Option<&dyn AccessMethod>,
    device_id: &str,
    sync_spec: &SyncSpec,
    report: &mut SyncReport,
    cursor_ds: Option<&Datastore>,
) -> Result<(), String> {
    let mut pull_err = None;
    if let Some(peers) = peers {
        info!("Pulling...");
        let pulled = peers.and_then(|remotes| {
            pull_from_remotes(remotes, local, sync_spec, report, true, cursor_ds)
        });
        if let Err(e) = pulled {
            if staging.is_some() {
                warn!("Pull failed, still pushing local data: {e}");
            } else {
                warn!("Pull failed: {e}");
            }
            report.record_pull_phase_failure(&e);
            pull_err = Some(e);
        }
    }

    if let Some(staging) = staging {
        info!("Pushing...");
        match sync_datastores(local, staging, true, Some(device_id), sync_spec) {
            Ok(buckets) => {
                report.record_bucket_failures("push", &buckets);
                report.pushed = buckets;
            }
            Err(e) => {
                report.record_push_failure(&e);
                return Err(match pull_err {
                    Some(p) => format!("pull failed: {p}; push failed: {e}"),
                    None => e,
                });
            }
        }
    }

    match pull_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Who this computer is, for telling its data from that of a clone.
pub(crate) struct OwnIdentity<'a> {
    hostname: &'a str,
    device_id: &'a str,
    now: DateTime<Utc>,
}

impl<'a> OwnIdentity<'a> {
    pub(crate) fn new(hostname: &'a str, device_id: &'a str) -> Self {
        OwnIdentity {
            hostname,
            device_id,
            now: Utc::now(),
        }
    }
}

/// Warn when a database under this computer's device ID holds data it did not
/// write.
///
/// Two computers with one device ID (a cloned disk, a copied data directory)
/// each take the other's database for their own, so neither imports the other.
fn shared_folder_warning(
    local: &dyn AccessMethod,
    db: &dyn AccessMethod,
    own: &OwnIdentity,
    folder: &Path,
) -> Option<String> {
    match buckets_written_by_others(local, db, own) {
        Ok(others) if others.is_empty() => None,
        Ok(others) => Some(format!(
            "{} holds data that this computer does not have ({}). If another \
             computer syncs here, the two share a device ID (a cloned disk or a \
             copied data directory) and never import each other. On one of them, \
             delete the device_id file in aw-server-rust's data directory and \
             restart ActivityWatch. Then delete every folder named {} in the sync \
             folder; the next sync on each computer rebuilds its own.",
            folder.display(),
            others.join(", "),
            own.device_id,
        )),
        Err(e) => {
            warn!("Could not check whether another computer writes to the sync folder: {e}");
            None
        }
    }
}

/// [`shared_folder_warning`] for the other folders with this device ID.
///
/// `aw-sync sync` writes `{sync_root}/{hostname}/{device_id}/`, the daemon
/// `{sync_root}/{device_id}/`, so clones need not share a folder. Neither does
/// one computer that was renamed or uses both commands; its other folders hold
/// nothing that its server lacks.
pub(crate) fn other_folder_warnings(
    local: &dyn AccessMethod,
    sync_root: &Path,
    written: &Path,
    own: &OwnIdentity,
) -> Vec<String> {
    let mut folders: Vec<PathBuf> = match list_remote_dbs(sync_root) {
        Ok(dbs) => dbs
            .into_iter()
            .filter(|db| db.device_id == own.device_id)
            .filter_map(|db| db.path.parent().map(Path::to_path_buf))
            .collect(),
        Err(e) => {
            warn!("Could not look for other folders with this device ID: {e}");
            return Vec::new();
        }
    };
    folders.push(sync_root.join(own.device_id));
    folders.sort_unstable();
    folders.dedup();

    let mut warnings = Vec::new();
    for folder in folders.iter().filter(|folder| *folder != written) {
        let Some(path) = ["sync.db", "test.db"]
            .iter()
            .map(|name| folder.join(name))
            .find(|path| path.is_file())
        else {
            continue;
        };
        match open_peer_datastore(&path) {
            Ok(OpenedPeer::Ready(db)) => {
                warnings.extend(shared_folder_warning(local, &db, own, folder));
                db.close();
            }
            Ok(OpenedPeer::Incompatible(_)) => {}
            Err(e) => warn!("Could not check {}: {e}", path.display()),
        }
    }
    warnings
}

fn buckets_written_by_others(
    local: &dyn AccessMethod,
    db: &dyn AccessMethod,
    own: &OwnIdentity,
) -> Result<Vec<String>, String> {
    // Ends, not starts: a `--start-date` push clips the start forward.
    let newest_end = |ds: &dyn AccessMethod, id: &str| {
        ds.get_events(id, None, None, Some(1))
            .map(|events| events.first().map(|e| e.timestamp + e.duration))
    };
    let staged = db.get_buckets()?;
    let local_buckets = local.get_buckets()?;
    let mut others = Vec::new();
    for bucket in staged.values().filter(|b| !is_synced_bucket(b)) {
        // The database is read first: the server only moves ahead meanwhile.
        let Some(staged_end) = newest_end(db, &bucket.id)? else {
            continue;
        };
        let foreign = if local_buckets.contains_key(&bucket.id) {
            // A single writer only copies what it has, so it never ends later
            // than the server. The margin absorbs durations rounded in JSON.
            !newest_end(local, &bucket.id)?
                .is_some_and(|end| staged_end <= end + Duration::seconds(1))
        } else {
            recorded_beside_this_computer(bucket, staged_end, &local_buckets, own)
        };
        if foreign {
            others.push(bucket.id.clone());
        }
    }
    others.sort_unstable();
    Ok(others)
}

/// Whether a bucket that the server lacks was recorded by another computer.
///
/// It may also be this computer's own: a deleted bucket stays in the database
/// for good, under an older host name if the computer was renamed. But a
/// computer records its windows and AFK status under one name at a time, so
/// another name that was still in use after this one appeared is another
/// computer. Only the last day counts, so that no warning stays forever.
fn recorded_beside_this_computer(
    bucket: &Bucket,
    end: DateTime<Utc>,
    local_buckets: &HashMap<String, Bucket>,
    own: &OwnIdentity,
) -> bool {
    // Pushed buckets carry a sanitized host name, or the device ID when the
    // source had none.
    let own_names = [own.hostname, own.device_id, "unknown"].map(sanitize_hostname);
    matches!(bucket._type.as_str(), "currentwindow" | "afkstatus")
        && !own_names.contains(&sanitize_hostname(&bucket.hostname))
        && end > own.now - Duration::days(1)
        && local_buckets.values().any(|b| {
            b._type == bucket._type
                && b.hostname == own.hostname
                && !is_synced_bucket(b)
                && b.created.is_some_and(|created| created < end)
        })
}

#[cfg(test)]
mod shared_folder_tests {
    use super::*;
    use aw_models::BucketMetadata;

    fn at(hour: u32) -> DateTime<Utc> {
        format!("2026-01-01T{hour:02}:00:00Z").parse().unwrap()
    }

    /// A server with one window bucket, holding an event at each given hour.
    fn computer(host: &str, hours: &[u32]) -> Datastore {
        let ds = Datastore::new_in_memory(false);
        ds.create_bucket(&Bucket {
            bid: None,
            id: format!("aw-watcher-window_{host}"),
            _type: "currentwindow".to_string(),
            client: "aw-watcher-window".to_string(),
            hostname: host.to_string(),
            created: hours.first().map(|hour| at(*hour)),
            data: serde_json::Map::new(),
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        })
        .unwrap();
        for hour in hours {
            record(&ds, host, *hour);
        }
        ds
    }

    fn record(ds: &Datastore, host: &str, hour: u32) {
        let event: Event = serde_json::from_value(serde_json::json!({
            "timestamp": at(hour),
            "duration": 60.0,
            "data": {"hour": hour},
        }))
        .unwrap();
        AccessMethod::insert_events(ds, &format!("aw-watcher-window_{host}"), vec![event]).unwrap();
    }

    fn push(from: &Datastore, staging: &Datastore) {
        sync_datastores(from, staging, true, Some("device"), &SyncSpec::default()).unwrap();
    }

    fn own(hostname: &str) -> OwnIdentity<'_> {
        OwnIdentity {
            hostname,
            device_id: "device",
            now: at(12),
        }
    }

    fn warning(local: &Datastore, staging: &Datastore, host: &str) -> Option<String> {
        shared_folder_warning(local, staging, &own(host), Path::new("sync/device"))
    }

    #[test]
    fn warns_when_a_copy_with_the_same_name_writes_into_the_folder() {
        let original = computer("fedora", &[9]);
        let copy = computer("fedora", &[9, 11]);
        let staging = Datastore::new_in_memory(false);
        push(&original, &staging);
        assert_eq!(warning(&original, &staging, "fedora"), None);

        push(&copy, &staging);
        let warned = warning(&original, &staging, "fedora").unwrap();
        assert!(warned.contains("aw-watcher-window_fedora"), "{warned}");
    }

    #[test]
    fn one_computer_alone_is_not_warned() {
        let alone = computer("laptop", &[9]);
        // A push from half-way into the event clips its start in staging.
        let staging = Datastore::new_in_memory(false);
        let spec = SyncSpec {
            start: Some("2026-01-01T09:00:30Z".parse().unwrap()),
            ..SyncSpec::default()
        };
        sync_datastores(&alone, &staging, true, Some("device"), &spec).unwrap();
        assert_eq!(warning(&alone, &staging, "laptop"), None);
        // The server moves ahead of staging between pushes.
        record(&alone, "laptop", 10);
        assert_eq!(warning(&alone, &staging, "laptop"), None);
    }

    #[test]
    fn warns_when_a_renamed_copy_writes_into_the_folder() {
        let (laptop, desktop) = (computer("laptop", &[9]), computer("desktop", &[10]));
        let staging = Datastore::new_in_memory(false);
        push(&laptop, &staging);
        push(&desktop, &staging);
        let warned = warning(&laptop, &staging, "laptop").unwrap();
        assert!(warned.contains("(aw-watcher-window_desktop)"), "{warned}");

        // Not for good: the other computer may be gone.
        let mut later = own("laptop");
        later.now = at(12) + Duration::days(1);
        assert_eq!(
            shared_folder_warning(&laptop, &staging, &later, Path::new("sync/device")),
            None
        );
    }

    #[test]
    fn a_bucket_deleted_on_the_server_does_not_warn() {
        // Renamed at 10, then the bucket with the old name was deleted.
        let staging = Datastore::new_in_memory(false);
        push(&computer("old-name", &[9]), &staging);
        let renamed = computer("new-name", &[10]);
        assert_eq!(warning(&renamed, &staging, "new-name"), None);
    }

    /// Push `from` into `{folder}/device/sync.db`.
    fn push_to(from: &Datastore, folder: &Path) {
        let path = folder.join("device");
        fs::create_dir_all(&path).unwrap();
        let staging = create_datastore(&path.join("sync.db")).unwrap();
        push(from, &staging);
        staging.close();
    }

    #[test]
    fn warns_about_a_copy_in_another_host_folder() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (laptop, desktop) = (computer("laptop", &[9]), computer("desktop", &[10]));
        push_to(&laptop, &root.join("laptop"));
        push_to(&desktop, &root.join("desktop"));

        let written = root.join("laptop").join("device");
        let warned = other_folder_warnings(&laptop, root, &written, &own("laptop"));
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("aw-watcher-window_desktop"));
        assert!(warned[0].contains(&*root.join("desktop").join("device").to_string_lossy()));
    }

    #[test]
    fn other_folders_of_a_renamed_computer_do_not_warn() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let renamed = computer("old-name", &[9]);
        push_to(&renamed, &root.join("old-name"));
        // The daemon writes without a host folder.
        push_to(&renamed, root);
        record(&renamed, "old-name", 10);

        let written = root.join("new-name").join("device");
        let warned = other_folder_warnings(&renamed, root, &written, &own("new-name"));
        assert!(warned.is_empty(), "{warned:?}");
    }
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

/// Says which folder could not be used, and why if it is a link to nowhere: for
/// that, `create_dir_all` only reports "File exists".
fn sync_dir_error(path: &Path, err: &dyn Error) -> String {
    // A push gets `<sync folder>/<hostname>`, so the link may be further up.
    let broken = path
        .ancestors()
        .filter(|p| !p.exists())
        .find_map(|p| fs::read_link(p).ok().map(|target| (p, target)));
    match broken {
        Some((link, target)) => {
            let subject = if link == path {
                "it".to_string()
            } else {
                link.display().to_string()
            };
            format!(
                "can't use the sync folder {}: {subject} is a link to {}, which doesn't exist",
                path.display(),
                target.display()
            )
        }
        None => format!("can't use the sync folder {}: {err}", path.display()),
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
    cursor_ds: Option<&Datastore>,
) -> Result<(), String> {
    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut last_err: Option<String> = None;
    for (db, ds_from) in remotes {
        attempted += 1;
        let identity = cursor_ds.map(|_| source_cursor_identity(db)).transpose();
        let result = identity.and_then(|identity| {
            sync_buckets(
                *ds_from,
                dest,
                false,
                None,
                Some(&db.device_id),
                sync_spec,
                cursor_ds,
                identity.as_deref(),
            )
        });
        match result {
            Ok(buckets) => {
                succeeded += 1;
                if record_peers {
                    report.record_bucket_failures(&db.hostname, &buckets);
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
    origin_did: Option<&str>,
) -> Result<Bucket, String> {
    // A found bucket belongs to another device if it is stamped with a different origin
    // device ID. Then this device gets a bucket of its own (see the end of this function).
    let mut taken = false;
    let mut reusable = |bucket: Bucket| -> Option<Bucket> {
        if is_other_device(&bucket, origin_did) {
            taken = true;
            None
        } else {
            Some(bucket)
        }
    };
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
        Ok(bucket) => {
            if let Some(bucket) = reusable(bucket) {
                return Ok(bucket);
            }
        }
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
            Ok(bucket) => {
                if let Some(bucket) = reusable(bucket) {
                    return Ok(bucket);
                }
            }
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
            .filter(|b| {
                let other = is_other_device(b, origin_did);
                taken |= other;
                !other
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

    // Another device already has the destination bucket: its name sanitizes to the same string
    // (`Galaxy Маши` and `Galaxy Пети` are both `galaxy`, ActivityWatch/aw-server-rust#875 item
    // 17). Give this device a bucket of its own, named after its device ID, instead of merging
    // the two histories. Later passes find it by that name.
    let final_id = match (taken, origin_did) {
        (true, Some(did)) => {
            let own_id = format!("{sanitized_id}-{}", did_suffix(did));
            match ds_to.get_bucket(own_id.as_str()) {
                Ok(bucket) if !is_other_device(&bucket, origin_did) => return Ok(bucket),
                Ok(_) => {
                    return Err(format!(
                        "Cannot resolve destination for '{}': '{own_id}' belongs to another \
                         device",
                        bucket_from.id
                    ))
                }
                Err(DatastoreError::NoSuchBucket(_)) => {}
                Err(e) => return Err(format!("Failed to get bucket '{own_id}': {e:?}")),
            }
            info!(
                "   + '{sanitized_id}' belongs to another device, syncing '{}' into '{own_id}'",
                bucket_from.id
            );
            own_id
        }
        _ => sanitized_id,
    };
    let final_hostname = sanitized_hostname;

    let mut bucket_new = bucket_from.clone();
    bucket_new.id = final_id.clone();
    bucket_new.hostname = final_hostname;
    // Only stamp $aw.sync.origin on pull/import.  The derived origin already handles
    // the legacy case: hostname is used when the source bucket has no metadata field.
    if let Some(origin) = sync_origin {
        bucket_new
            .data
            .insert("$aw.sync.origin".to_string(), serde_json::json!(origin));
        match origin_did {
            Some(did) => bucket_new
                .data
                .insert(ORIGIN_DEVICE_ID_KEY.to_string(), serde_json::json!(did)),
            // Never carry another device's stamp over from the source bucket.
            None => bucket_new.data.remove(ORIGIN_DEVICE_ID_KEY),
        };
    } else {
        // Push path: strip any stale $aw.sync.origin that bucket_from may carry
        // (e.g. if it was previously imported by a pull).  Staging copies must
        // never look like synced-from-remote buckets.
        bucket_new.data.remove("$aw.sync.origin");
        bucket_new.data.remove(ORIGIN_DEVICE_ID_KEY);
    }
    ds_to
        .create_bucket(&bucket_new)
        .map_err(|e| format!("Failed to create bucket '{final_id}': {e:?}"))?;
    ds_to
        .get_bucket(final_id.as_str())
        .map_err(|e| format!("Failed to read back bucket '{final_id}': {e:?}"))
}

/// Bucket metadata naming the device a pulled bucket was synced from. It tells apart devices whose
/// hostnames sanitize to the same string, which `$aw.sync.origin` cannot.
const ORIGIN_DEVICE_ID_KEY: &str = "$aw.sync.origin_device_id";

/// Whether `bucket` was pulled from a device other than `origin_did`. A bucket without the stamp
/// (created before it existed, or by `sync_datastores` without a device ID) belongs to nobody in
/// particular and is reused as before.
fn is_other_device(bucket: &Bucket, origin_did: Option<&str>) -> bool {
    match (origin_did, bucket.data.get(ORIGIN_DEVICE_ID_KEY)) {
        (Some(did), Some(stamped)) => stamped.as_str() != Some(did),
        _ => false,
    }
}

/// The part of a device ID used to name its own bucket on a collision: the first 8 characters
/// that are legal in a bucket ID.
fn did_suffix(did: &str) -> String {
    let suffix: String = did
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if suffix.is_empty() {
        "device".to_string()
    } else {
        suffix.to_lowercase()
    }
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
    // Delegate to the cursor-aware variant with no cursor state so the external
    // API is unchanged.  All bucket-selection, hostname-fix, error-reporting and
    // logging logic lives in one place; changes no longer need to be made twice.
    sync_datastores_with_cursor(ds_from, ds_to, is_push, src_did, sync_spec, None, None)
}

/// Pulls the buckets of the peer with device ID `peer_did` into `ds_to`.
///
/// Like `sync_datastores` on pull, but the destination buckets are stamped with `peer_did`, so
/// two devices whose names sanitize to the same string get a bucket each instead of one shared
/// bucket (ActivityWatch/aw-server-rust#875 item 17).
// The aw-sync binary compiles this module itself and pulls through `sync_buckets`; the
// function is the library's public entry point.
#[allow(dead_code)]
pub fn sync_from_peer(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    peer_did: &str,
    sync_spec: &SyncSpec,
) -> Result<Vec<BucketReport>, String> {
    sync_buckets(
        ds_from,
        ds_to,
        false,
        None,
        Some(peer_did),
        sync_spec,
        None,
        None,
    )
}

/// Core bucket-sync loop used by both `sync_datastores` (no cursor state) and
/// cursor-aware internal callers.  When `cursor_ds` and `src_device_id` are both
/// provided and the source supports rowid queries, each bucket's sync resumes
/// from the persisted per-source rowid cursor instead of the destination's newest
/// timestamp.
fn sync_datastores_with_cursor(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    is_push: bool,
    src_did: Option<&str>,
    sync_spec: &SyncSpec,
    cursor_ds: Option<&Datastore>,
    src_device_id: Option<&str>,
) -> Result<Vec<BucketReport>, String> {
    sync_buckets(
        ds_from,
        ds_to,
        is_push,
        src_did,
        None,
        sync_spec,
        cursor_ds,
        src_device_id,
    )
}

/// `sync_datastores_with_cursor` plus `origin_did`: the device ID that stamps pulled buckets, so
/// devices whose names sanitize alike keep separate buckets (see `sync_from_peer`).
#[allow(clippy::too_many_arguments)]
fn sync_buckets(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    is_push: bool,
    src_did: Option<&str>,
    origin_did: Option<&str>,
    sync_spec: &SyncSpec,
    cursor_ds: Option<&Datastore>,
    src_device_id: Option<&str>,
) -> Result<Vec<BucketReport>, String> {
    info!("Syncing {:?} to {:?} (cursor path)", ds_from, ds_to);
    // Probe before any bucket writes. Only an absent route downgrades to the
    // legacy path; auth, network and server failures remain errors. Never
    // persist rowid progress on a destination without a durability barrier.
    let cursor_ds = if cursor_ds.is_some() && !ds_to.supports_durable_cursors()? {
        warn!("Destination has no flush endpoint; using timestamp-based sync without durable rowid cursors");
        None
    } else {
        cursor_ds
    };
    let mut buckets_from: Vec<Bucket> = ds_from
        .get_buckets()
        .map_err(|e| format!("Failed to list buckets in {ds_from:?}: {e}"))?
        .iter_mut()
        .filter(|tup| {
            if is_synced_bucket(tup.1) {
                debug!(" - Skipping already-synced bucket '{}'", tup.1.id);
                false
            } else {
                true
            }
        })
        .filter(|tup| {
            let bucket = &tup.1;
            if let Some(buckets) = &sync_spec.buckets {
                if buckets.iter().any(|b_id| b_id == "*") || buckets.is_empty() {
                    true
                } else {
                    buckets.iter().any(|b_id| b_id == &bucket.id)
                }
            } else {
                true
            }
        })
        .map(|tup| {
            // TODO: Refuse to sync buckets without hostname/device ID set, or if set to 'unknown'
            // On push, a name that only sanitizes to "unknown" (no ASCII letter or digit) is as
            // unusable to a peer as a literal one, so it gets the device ID too.
            if tup.1.hostname == "unknown"
                || (is_push && sanitize_hostname(&tup.1.hostname) == "unknown")
            {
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

    if let Some(buckets) = &sync_spec.buckets {
        for b_id in buckets {
            if !buckets_from.iter().any(|b| b.id == *b_id) {
                error!(" ! Bucket \"{}\" not found in source datastore", b_id);
            }
        }
    }

    buckets_from.sort_by_key(|b| b.metadata.end);

    let mut buckets = Vec::with_capacity(buckets_from.len());
    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut last_err: Option<String> = None;
    for bucket_from in buckets_from {
        attempted += 1;
        let bucket_id = bucket_from.id.clone();
        let bucket_to = match get_or_create_sync_bucket(&bucket_from, ds_to, is_push, origin_did) {
            Ok(b) => b,
            Err(e) => {
                warn!(" ! Skipping bucket '{}': {}", bucket_id, e);
                buckets.push(BucketReport::failed(bucket_id, e.clone()));
                last_err = Some(e);
                continue;
            }
        };
        // Successes report the destination bucket ID; a failure here reports
        // the same ID so consumers can match it against earlier passes.
        let dest_id = bucket_to.id.clone();
        match sync_one(
            ds_from,
            ds_to,
            bucket_from,
            bucket_to,
            sync_spec,
            cursor_ds,
            src_device_id,
        ) {
            Ok(synced) => {
                succeeded += 1;
                buckets.push(synced);
            }
            Err(e) => {
                warn!(
                    " ! Skipping sync for bucket '{bucket_id}': {e}. \
                     Destination may already contain a partial write; next pass resumes from dest newest"
                );
                buckets.push(BucketReport::failed(dest_id, e.clone()));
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

/// Compare in the destination's representation, but always insert the
/// original. Running chained rules twice can turn a redaction into a drop.
/// Retain only changed rows, scoped to one page or reconciliation window.
#[derive(Default)]
struct Originals(HashMap<i64, Event>);

impl Originals {
    fn project(
        &mut self,
        filter: Option<&PrivacyFilterEngine>,
        bucket: &str,
        events: Vec<Event>,
    ) -> Result<Vec<Event>, String> {
        let Some(filter) = filter else {
            return Ok(events);
        };
        let mut visible = Vec::with_capacity(events.len());
        for raw in events {
            if let Some(stored) = filter.filter_event(bucket, raw.clone()) {
                if stored.data != raw.data {
                    let id = raw
                        .id
                        .ok_or("Cannot reconcile a redacted row without a source id")?;
                    self.0.insert(id, raw);
                }
                visible.push(stored);
            }
        }
        Ok(visible)
    }

    fn for_insert(&self, event: Event) -> Event {
        let mut raw = event
            .id
            .and_then(|id| self.0.get(&id))
            .cloned()
            .unwrap_or(event);
        raw.id = None;
        raw
    }
}

/// Legacy multi-page pulls could store one extended heartbeat as adjacent
/// fragments. When replacing the head, also retire the tail, but only for
/// an exact, unambiguous chain up to the new end. Never delete an independent
/// row still present on the source. Probe joins, not the whole (possibly
/// multi-day) interval, and verify stored identities before using row IDs.
fn legacy_tail_ids(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: &Bucket,
    bucket_to: &Bucket,
    filter: Option<&PrivacyFilterEngine>,
    head: &Event,
    full: &Event,
) -> Result<Vec<i64>, String> {
    let end = full.timestamp + full.duration;
    let mut at = head.timestamp + head.duration;
    let mut ids = Vec::new();
    while at < end {
        let near = ds_to.get_events_unclipped(&bucket_to.id, Some(at), Some(at), None)?;
        let mut candidates = near.iter().filter(|e| {
            e.timestamp == at
                && e.duration > Duration::zero()
                && at + e.duration <= end
                && e.data == full.data
        });
        let Some(tail) = candidates.next() else {
            return Ok(Vec::new());
        };
        let Some(id) = tail.id else {
            return Ok(Vec::new());
        };
        if candidates.next().is_some()
            || ds_to.get_stored_event(&bucket_to.id, id)?.as_ref() != Some(tail)
        {
            return Ok(Vec::new());
        }
        let source = ds_from.get_events_unclipped(&bucket_from.id, Some(at), Some(at), None)?;
        let source = match filter {
            Some(engine) => engine.filter_events(&bucket_to.id, source),
            None => source,
        };
        if source
            .iter()
            .any(|e| e.timestamp == at && e.data == tail.data)
        {
            return Ok(Vec::new());
        }
        ids.push(id);
        at += tail.duration;
    }
    Ok(ids)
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
///
/// Returns the source ids of every in-window event that is now present on
/// dest (already matching, or just inserted as a replacement). The rowid
/// cursor path skips these: an edit is a new source row with a rowid above the
/// cursor, so without the skip it would be inserted a second time.
/// The second result is the net change to the destination count, used by
/// intermediate page checkpoints before the final count is available.
fn reconcile_updated_events(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: &Bucket,
    bucket_to: &Bucket,
    resume_sync_at: Option<DateTime<Utc>>,
    use_unclipped_source: bool,
    filter: Option<&PrivacyFilterEngine>,
) -> Result<(HashSet<i64>, i64), String> {
    let mut count_delta = 0;
    let mut on_dest: HashSet<i64> = HashSet::new();
    let Some(resume) = resume_sync_at else {
        return Ok((on_dest, count_delta));
    };
    let lookback_start = resume - EDIT_RECONCILE_LOOKBACK;

    // Bound both fetches to the lookback window ending at `resume`.
    // end=None would load every newer source event when dest is far behind,
    // exhausting Android RAM and bypassing the paginated incremental copy.
    //
    // Source is fetched UNCLIPPED when the rowid cursor path will be active
    // (`use_unclipped_source = true`). Unclipped preserves the true end_time of
    // a duration-only edit. Refresh uniquely identified in-place heartbeat
    // updates here: their rowids do not advance, so the rowid path cannot see
    // them. Newly inserted replacements are also reconciled before pagination.
    //
    // When the rowid cursor is NOT active (push path, timestamp-fallback path),
    // `use_unclipped_source = false`: source is fetched CLIPPED. With clipped
    // source, a duration-only edit has the same identity as the dest copy, so
    // the timestamp-based heartbeat path naturally extends the destination
    // duration. More importantly, an edit that changes BOTH duration AND data
    // produces a source event whose clipped identity matches the dest copy —
    // the data mismatch triggers the replacement insert + stale delete here,
    // and the tail portion (from resume onward) is picked up by the incremental
    // timestamp path. Without clipping, the identity mismatch would leave the
    // stale dest row in place and the heartbeat would insert only the tail,
    // keeping the old data in the head portion (ActivityWatch/aw-server-rust#789).
    //
    // Dest is fetched with clipping (get_events): dest-latest ends exactly at
    // `resume`, so that clip is a no-op on its identity.
    //
    // Do not also cap by count — a newest-first cap silently skips older
    // in-window edits.
    //
    // Datastore errors return rather than unwrap: a panic here aborts the
    // whole pass (and on Android, the JNI frame). The per-bucket skip in
    // ActivityWatch/aw-server-rust#697 then drops this bucket, not the daemon.
    let source_events = if use_unclipped_source {
        ds_from.get_events_unclipped(
            bucket_from.id.as_str(),
            Some(lookback_start),
            Some(resume),
            None,
        )?
    } else {
        ds_from.get_events(
            bucket_from.id.as_str(),
            Some(lookback_start),
            Some(resume),
            None,
        )?
    };
    let mut originals = Originals::default();
    let source_events = originals.project(filter, &bucket_to.id, source_events)?;
    // Unclipped dest matches unclipped source for in-place heartbeat
    // refresh: a long AFK/window event that started before lookback_start
    // still has its original timestamp. Clipping would shift dest to
    // lookback_start and miss the duration update.
    let mut dest_events = if use_unclipped_source {
        ds_to.get_events_unclipped(
            bucket_to.id.as_str(),
            Some(lookback_start),
            Some(resume),
            None,
        )?
    } else {
        ds_to.get_events(
            bucket_to.id.as_str(),
            Some(lookback_start),
            Some(resume),
            None,
        )?
    };

    if use_unclipped_source {
        let mut existing: HashSet<_> = dest_events
            .iter()
            .map(|e| (e.timestamp, e.duration, e.data.clone()))
            .collect();
        let mut retired = HashSet::new();
        let mut source_groups: HashMap<SourceFingerprint, Vec<&Event>> = HashMap::new();
        for src in &source_events {
            source_groups
                .entry((src.timestamp, src.data.clone()))
                .or_default()
                .push(src);
        }
        let mut dest_groups: HashMap<SourceFingerprint, Vec<usize>> = HashMap::new();
        for (index, dst) in dest_events.iter().enumerate() {
            dest_groups
                .entry((dst.timestamp, dst.data.clone()))
                .or_default()
                .push(index);
        }
        // Heartbeats keep their rowids. Match unchanged siblings first; only
        // one remaining source row can identify a duration edit unambiguously.
        // Index both sides once instead of rescanning the entire window per row.
        for (key, srcs) in source_groups {
            let mut remaining = HashMap::new();
            for src in &srcs {
                *remaining.entry(src.duration).or_insert(0usize) += 1;
            }
            let mut unmatched = Vec::new();
            for &index in dest_groups.get(&key).into_iter().flatten() {
                let count = remaining.entry(dest_events[index].duration).or_default();
                if *count > 0 {
                    *count -= 1;
                } else {
                    unmatched.push(index);
                }
            }
            let mut missing = Vec::new();
            for src in &srcs {
                let count = remaining.get_mut(&src.duration).unwrap();
                if *count > 0 {
                    *count -= 1;
                    missing.push(src);
                }
            }
            let src = if srcs.len() == 1 {
                srcs[0]
            } else if missing.len() == 1 {
                *missing[0]
            } else {
                continue;
            };

            let mut replacement_needed = !missing.is_empty();
            // Overlap the lookback window. A ten-day AFK event starts before
            // lookback_start; skipping on start time leaves heartbeat
            // extensions stale forever because the rowid path never re-fetches
            // the same id.
            // A zero-duration destination heartbeat starts exactly at
            // resume. Extending it in place does not advance its rowid.
            if src.timestamp > resume || src.timestamp + src.duration <= lookback_start {
                continue;
            }
            for index in unmatched {
                let dst = &mut dest_events[index];
                if dst.duration != src.duration {
                    let Some(id) = dst.id else { continue };
                    if retired.contains(&id) {
                        continue;
                    }
                    let stored = ds_to.get_stored_event(bucket_to.id.as_str(), id)?;
                    if !stored.is_some_and(|e| {
                        e.timestamp == dst.timestamp
                            && e.duration == dst.duration
                            && e.data == dst.data
                    }) {
                        continue;
                    }
                    let fingerprint = (src.timestamp, src.duration, src.data.clone());
                    if replacement_needed || !existing.contains(&fingerprint) {
                        let replacement = originals.for_insert(src.clone());
                        ds_to.insert_events(bucket_to.id.as_str(), vec![replacement])?;
                        count_delta += 1;
                        existing.insert(fingerprint);
                        replacement_needed = false;
                    }
                    let mut remove = if dst.timestamp + dst.duration < resume {
                        legacy_tail_ids(ds_from, ds_to, bucket_from, bucket_to, filter, dst, src)?
                    } else {
                        Vec::new()
                    };
                    retired.extend(remove.iter().copied());
                    remove.push(id);
                    count_delta -= remove.len() as i64;
                    ds_to.delete_events_by_id(bucket_to.id.as_str(), remove)?;
                    dst.duration = src.duration;
                }
            }
        }
        dest_events.retain(|e| !e.id.is_some_and(|id| retired.contains(&id)));
    }

    let mut dest_by_identity: HashMap<(DateTime<Utc>, i64), Vec<Event>> = HashMap::new();
    for event in dest_events {
        if event.timestamp >= lookback_start && event.timestamp < resume {
            dest_by_identity
                .entry(event_identity(&event))
                .or_default()
                .push(event);
        }
    }

    let mut src_by_identity: HashMap<(DateTime<Utc>, i64), Vec<Event>> = HashMap::new();
    // (timestamp, data) set across ALL source events in the window.  Used below
    // to protect dest events that are clipped copies of a longer source event:
    // if the source still has an event with the same (timestamp, data) (any
    // duration), the dest copy is not stale — only its end_time differs.
    let mut source_ts_data: HashSet<(DateTime<Utc>, serde_json::Map<String, serde_json::Value>)> =
        HashSet::new();
    for src in source_events {
        // Skip events that start at/after the dest cursor; the incremental
        // copy owns those. Do not use end>resume: the dest-latest event starts
        // before resume and must still be title-reconciled.
        if src.timestamp < lookback_start || src.timestamp >= resume {
            continue;
        }
        source_ts_data.insert((src.timestamp, src.data.clone()));
        src_by_identity
            .entry(event_identity(&src))
            .or_default()
            .push(src);
    }

    for (identity, srcs) in src_by_identity {
        let mut dsts = match dest_by_identity.remove(&identity) {
            Some(dsts) if !dsts.is_empty() => dsts,
            _ => continue,
        };
        // Every source row in a group that exists on dest ends up on dest:
        // either it already matches or it is inserted below.
        on_dest.extend(srcs.iter().filter_map(|src| src.id));
        let mut to_insert = Vec::new();
        let mut matched = Vec::new();
        for src in srcs {
            if let Some(idx) = dsts.iter().position(|dst| dst.data == src.data) {
                // Still present on dest — keep it, including same-identity
                // siblings a later source row must not treat as stale.
                let keep = dsts.remove(idx);
                if !dsts.is_empty() {
                    matched.push(keep);
                }
            } else {
                to_insert.push(src);
            }
        }
        let ts = identity.0;
        let mut stale = Vec::new();
        for dst in dsts {
            let Some(id) = dst.id else { continue };
            if !source_ts_data.contains(&(ts, dst.data.clone())) {
                stale.push(id);
                continue;
            }
            // Same start and data may be a clipped copy of a longer event.
            // Only remove a surplus copy when both stored rows really match
            // the full identity. Range results alone can look identical.
            let Some(kept_id) = matched
                .iter()
                .find(|e| e.data == dst.data)
                .and_then(|e| e.id)
            else {
                continue;
            };
            let exact = |event_id| -> Result<bool, String> {
                Ok(ds_to
                    .get_stored_event(&bucket_to.id, event_id)?
                    .is_some_and(|e| event_identity(&e) == identity && e.data == dst.data))
            };
            if id != kept_id && exact(kept_id)? && exact(id)? {
                stale.push(id);
            }
        }
        if stale.is_empty() && to_insert.is_empty() {
            continue;
        }
        // Insert before delete so a crash cannot drop the row. A later pass
        // sees matching data, skips insert, and still removes remaining stale ids.
        if !to_insert.is_empty() {
            let replacements: Vec<Event> = to_insert
                .into_iter()
                .map(|src| originals.for_insert(src))
                .collect();
            count_delta += replacements.len() as i64;
            ds_to.insert_events(bucket_to.id.as_str(), replacements)?;
        }
        if !stale.is_empty() {
            count_delta -= stale.len() as i64;
            ds_to.delete_events_by_id(bucket_to.id.as_str(), stale)?;
        }
        info!("   ~ Reconciled edited event at {:?}", ts);
    }
    Ok((on_dest, count_delta))
}

/// (start, data) fingerprint of a source event, used to decide whether a
/// destination row is still represented in the source at its timestamp.
///
/// end_time is deliberately excluded: a destination copy may carry an end_time
/// that was clipped by a previous timestamp-path sync, while the source still
/// holds the same event with its true (longer) end_time.  Comparing on end_time
/// would falsely mark the dest row as stale and delete it even though the source
/// still has an event with the same start and data.
///
/// Duration-only edits (same timestamp+data, new duration) are detected separately
/// via the chunk: if the chunk contains an event with the same (timestamp, data) as
/// a dest row but a different end_time, the dest copy is a replacement target.
/// See the stale-row loop below.
type SourceFingerprint = (
    chrono::DateTime<chrono::Utc>,
    serde_json::Map<String, serde_json::Value>,
);
/// Replay-dedup key for the rowid cursor path: a replayed source row is
/// byte-identical to its destination copy, so the full stored interval plus
/// data identifies it without dropping distinct events that share only the
/// end time and data.
type ReplayFingerprint = (
    DateTime<Utc>,
    DateTime<Utc>,
    serde_json::Map<String, serde_json::Value>,
);

fn consume_copy(counts: &mut HashMap<ReplayFingerprint, usize>, key: &ReplayFingerprint) -> bool {
    if let Some(n) = counts.get_mut(key).filter(|n| **n > 0) {
        *n -= 1;
        return true;
    }
    false
}

/// Rowid pages follow insertion order: one backfill can be months away
/// from the rest of the page. Batch nearby starts, never the gap between
/// distant groups. Each start belongs to exactly one inclusive window.
fn rowid_probe_windows(starts: &HashSet<DateTime<Utc>>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut sorted: Vec<_> = starts.iter().copied().collect();
    sorted.sort_unstable();
    let mut windows = Vec::new();
    let mut remaining = sorted.as_slice();
    while let Some(&first) = remaining.first() {
        let n = remaining.partition_point(|&ts| ts - first <= Duration::hours(1));
        windows.push((first, remaining[n - 1]));
        remaining = &remaining[n..];
    }
    windows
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
    cursor_ds: Option<&Datastore>,
    src_device_id: Option<&str>,
) -> Result<BucketReport, String> {
    let eventcount_to_old = ds_to.get_event_count(bucket_to.id.as_str())?;
    info!(" ⟳  Syncing bucket '{}'", bucket_to.id);

    // Sync events
    // FIXME: This should use bucket_to.metadata.end, but it doesn't because it doesn't work
    // for empty buckets (Should be None, is Some(unknown_time))
    // let resume_sync_at = bucket_to.metadata.end;
    let most_recent_events = ds_to.get_events(bucket_to.id.as_str(), None, None, Some(1))?;
    // If the destination bucket already has events, resume from where it left off.
    // Otherwise (first sync of this bucket), fall back to sync_spec.start, if specified.
    let newest_timestamp = most_recent_events.first().map(|e| e.timestamp);
    let resume_sync_at = most_recent_events
        .first()
        .map(|e| e.timestamp + e.duration)
        .or(sync_spec.start);

    if let Some(resume_time) = resume_sync_at {
        info!("   + Resuming at {:?}", resume_time);
    } else {
        info!("   + Starting from beginning");
    }

    // A nonempty destination without a checkpoint may predate the cursor.
    // Its newest timestamp proves nothing about older backfills. Replay from
    // zero with the same bounded pages and multiplicity checks as a retry.
    let source_max = if cursor_ds.is_some() && src_device_id.is_some() {
        ds_from.get_max_event_rowid(&bucket_from.id).transpose()?
    } else {
        None
    };
    let cursor_ctx = if let (Some(ck_did), Some(cds), Some(max_rowid)) =
        (src_device_id, cursor_ds, source_max)
    {
        let base_key = cursor_key(ck_did, &bucket_from.id);
        // A checkpoint for a restricted range cannot certify older history.
        // Encode the pair rather than concatenating an unescaped suffix onto
        // a user-controlled bucket id. Unrestricted keys remain compatible.
        let ck = match sync_spec.start {
            Some(start) => serde_json::to_string(&(base_key, start)).map_err(|e| e.to_string())?,
            None => base_key,
        };
        let cursor = load_rowid_cursor(cds, &ck)?;
        let mut stored_rowid = 0;
        if let Some(saved) = cursor {
            if saved.source_rowid > max_rowid
                || saved.destination_count > eventcount_to_old
                || (eventcount_to_old == 0 && saved.source_rowid > 0)
            {
                warn!(
                    "Source or destination for '{}' moved backwards; replaying from the beginning",
                    bucket_from.id
                );
                // Make the reset sticky before the first write. A crash during
                // replay can otherwise leave enough rows to mask the rollback.
                persist_rowid_cursor(ds_to, cds, &ck, 0, eventcount_to_old, &bucket_from.id)?;
            } else {
                stored_rowid = saved.source_rowid;
            }
        } else if eventcount_to_old == 0 && max_rowid > 0 {
            // Explicitly mark the start of a fresh import before writing.
            persist_rowid_cursor(ds_to, cds, &ck, 0, 0, &bucket_from.id)?;
        }
        Some((cds, ck, stored_rowid))
    } else {
        None
    };

    let use_unclipped_source = cursor_ctx.is_some();
    let filter = if use_unclipped_source {
        ds_to.pull_privacy_filter()?
    } else {
        None
    };
    let filter = filter.as_ref();
    let (reconciled, count_delta) = reconcile_updated_events(
        ds_from,
        ds_to,
        &bucket_from,
        &bucket_to,
        resume_sync_at,
        use_unclipped_source,
        filter,
    )?;

    // ── Rowid cursor fast path ──────────────────────────────────────────────
    // When the source is a file-based Datastore and a cursor_ds is provided,
    // resume from the last persisted source rowid instead of the destination's
    // newest timestamp.  This catches late-arriving events (backfills, retroactive
    // edits) that have old timestamps but newer rowids, which the
    // destination-as-marker path permanently misses (#696).
    //
    // HTTP sources and destinations without durable cursors still use timestamps.
    // A rowid range can span newer rows belonging to other buckets. Avoid
    // scanning that suffix on every pull of a quiet bucket, or after the last page.
    let read_page = |since| {
        if source_max == Some(since) {
            Some(Ok((Vec::new(), since)))
        } else {
            ds_from.get_events_since_rowid(&bucket_from.id, since, Some(BATCH_SIZE as u64))
        }
    };
    if let Some((cds, ck, stored_rowid)) = cursor_ctx {
        if let Some(first_result) = read_page(stored_rowid) {
            // Track writes for intermediate checkpoints without counting the
            // entire destination per page. Use its actual final count below.
            let mut destination_count = eventcount_to_old + count_delta;
            let (first_batch, first_scanned) = first_result.map_err(|e| {
                format!(
                    "get_events_since_rowid failed for '{}': {e}",
                    bucket_from.id
                )
            })?;
            let mut current_batch = first_batch;
            // max_rowid tracks the highest rowid scanned (including corrupt rows)
            // so the cursor always advances past damaged rows and never stalls.
            let mut max_rowid = first_scanned;
            let mut events_sent = 0usize;
            let mut previous_scanned = stored_rowid;
            loop {
                if max_rowid <= previous_scanned {
                    break;
                }
                // A short parsed page can still be a full scanned page containing
                // corrupt rows. Keep fetching while the scanned cursor advances;
                // one empty query is cheaper than silently delaying valid rows.
                let page_start = previous_scanned;
                previous_scanned = max_rowid;
                // P4: Honour sync_spec.start: skip events that end before the
                // requested start date.  Overlap semantics match the timestamp
                // path, so an event crossing the start boundary is kept.  The
                // cursor still advances past skipped rows (max_rowid already set
                // above) so they are not re-fetched on subsequent passes.
                // Reconciled rows still need stale-copy probes at their starts;
                // only their insertion is skipped below.
                let chunk: Vec<Event> = current_batch
                    .into_iter()
                    .filter(|e| {
                        sync_spec
                            .start
                            .is_none_or(|start| e.timestamp + e.duration >= start)
                    })
                    .collect();
                // A dropped replacement still invalidates its old destination
                // copy. Keep its timestamp for stale-row probes even though
                // the row itself must never be inserted or used for replay dedup.
                let ts_set: HashSet<DateTime<Utc>> = chunk.iter().map(|e| e.timestamp).collect();
                let chunk = chunk
                    .into_iter()
                    .filter(|e| e.id.is_none_or(|id| !reconciled.contains(&id)))
                    .collect();
                let mut originals = Originals::default();
                let chunk = originals.project(filter, &bucket_to.id, chunk)?;
                // Edits are delete+insert in the source: the replacement row
                // usually keeps the original timestamp. reconcile_updated_events
                // only sees the EDIT_RECONCILE_LOOKBACK window and matches on
                // (timestamp, duration) identity, so a stale dest row survives
                // its replacement when the edited event is older than the
                // lookback window, or when the edit changed the duration (the
                // new row's identity no longer matches the dest row). Probe dest
                // for rows starting at a chunk timestamp holding different data
                // and delete only verified stale copies after inserting the replacement.
                // Replay dedup: a crash between insert_events and the cursor
                // persist replays this page on the next pull. A destination
                // occurrence can suppress only one incoming copy, and only
                // if it isn't already accounted for by an earlier page.
                let mut replay_copies: HashMap<ReplayFingerprint, usize> = HashMap::new();
                let mut stale: Vec<i64> = Vec::new();
                if !ts_set.is_empty() {
                    let chunk_ts_data: HashSet<_> = chunk
                        .iter()
                        .map(|e| (e.timestamp, e.data.clone()))
                        .collect();
                    let chunk_fps: HashSet<ReplayFingerprint> = chunk
                        .iter()
                        .map(|e| (e.timestamp, e.timestamp + e.duration, e.data.clone()))
                        .collect();
                    for (min, max) in rowid_probe_windows(&ts_set) {
                        // Pad both edges. A peer ignoring unclipped=true can
                        // otherwise shift an overlapping event onto min.
                        let start = min - Duration::seconds(1);
                        let end = max + Duration::seconds(1);
                        let near = ds_to.get_events_unclipped(
                            bucket_to.id.as_str(),
                            Some(start),
                            Some(end),
                            None,
                        )?;
                        // Reconcile against the SOURCE, not against the chunk:
                        // "some chunk event at this timestamp differs" cannot
                        // distinguish an edit (old row deleted from source,
                        // replacement inserted) from legitimate distinct events
                        // sharing a timestamp (deleting the dest copy would be
                        // data loss). A dest row is stale only if the source
                        // currently has NO event with the same (end_time, data)
                        // at that timestamp. Source rows below the cursor are
                        // still returned by this window query, so untouched
                        // coexisting events are never deleted.
                        let source_near = ds_from.get_events_unclipped(
                            bucket_from.id.as_str(),
                            Some(start),
                            Some(end),
                            None,
                        )?;
                        // Keep every live fingerprint for duration checks, but
                        // count only copies already covered by the cursor.
                        let mut source_prefix: HashMap<ReplayFingerprint, usize> = HashMap::new();
                        let mut source_fps: HashSet<SourceFingerprint> = HashSet::new();
                        let source_near = match filter {
                            Some(engine) => engine.filter_events(&bucket_to.id, source_near),
                            None => source_near,
                        };
                        for e in source_near {
                            if !ts_set.contains(&e.timestamp) {
                                continue;
                            }
                            let fp = (e.timestamp, e.timestamp + e.duration, e.data.clone());
                            let n = source_prefix.entry(fp).or_default();
                            if e.id.is_some_and(|id| id <= page_start) {
                                *n += 1;
                            }
                            source_fps.insert((e.timestamp, e.data));
                        }
                        // Duration-only replacement detection: if the chunk has an
                        // event at (timestamp, data) but a different end_time than a
                        // dest row, that dest row is a stale copy of the old duration.
                        // The original source row was deleted and re-inserted with the
                        // new duration (new rowid in the chunk), so source_fps still
                        // contains the (timestamp, data) key and cannot detect this.
                        for mut d in near {
                            // A long event can overlap several windows. Only
                            // its own window may deduplicate or replace it.
                            if d.timestamp < min
                                || d.timestamp > max
                                || !ts_set.contains(&d.timestamp)
                            {
                                continue;
                            }
                            // A clipped tail would look like a different
                            // duration and cause a duplicate on replay.
                            if d.timestamp + d.duration == end {
                                if let Some(id) = d.id {
                                    if let Some(stored) =
                                        ds_to.get_stored_event(&bucket_to.id, id)?
                                    {
                                        if stored.timestamp != d.timestamp {
                                            continue;
                                        }
                                        d = stored;
                                    }
                                }
                            }
                            let dest_fp = (d.timestamp, d.timestamp + d.duration, d.data.clone());
                            if chunk_fps.contains(&dest_fp) {
                                if !consume_copy(&mut source_prefix, &dest_fp) {
                                    *replay_copies.entry(dest_fp).or_default() += 1;
                                }
                                continue;
                            }
                            let Some(id) = d.id else { continue };
                            let in_source = source_fps.contains(&(d.timestamp, d.data.clone()));
                            // Chunk has same (timestamp, data) but different end_time →
                            // this is a duration-only replacement, not just a coexisting
                            // event. Unless the source still holds the dest row's exact
                            // interval: then the chunk event is a distinct sibling that
                            // only shares (timestamp, data), and the dest copy is live.
                            let chunk_replaces = chunk_ts_data
                                .contains(&(d.timestamp, d.data.clone()))
                                && !source_prefix.contains_key(&dest_fp);
                            if !in_source || chunk_replaces {
                                // Older HTTP servers ignore unclipped=true. A
                                // range-clipped row must never authorize deletion
                                // of the full stored event behind the same id.
                                let stored = ds_to.get_stored_event(bucket_to.id.as_str(), id)?;
                                if stored.is_some_and(|e| {
                                    (e.timestamp, e.timestamp + e.duration, e.data) == dest_fp
                                }) {
                                    if chunk_replaces {
                                        if let Some(full) = chunk.iter().find(|e| {
                                            e.timestamp == d.timestamp
                                                && e.data == d.data
                                                && e.duration > d.duration
                                        }) {
                                            stale.extend(legacy_tail_ids(
                                                ds_from,
                                                ds_to,
                                                &bucket_from,
                                                &bucket_to,
                                                filter,
                                                &d,
                                                full,
                                            )?);
                                        }
                                    }
                                    stale.push(id);
                                } else {
                                    warn!("Skipping stale deletion of event {id}: unclipped identity not verified");
                                }
                            }
                        }
                    }
                }
                let to_insert: Vec<Event> = chunk
                    .into_iter()
                    .filter(|e| {
                        let fp = (e.timestamp, e.timestamp + e.duration, e.data.clone());
                        !consume_copy(&mut replay_copies, &fp)
                    })
                    .map(|e| originals.for_insert(e))
                    .collect();
                events_sent += to_insert.len();
                destination_count += to_insert.len() as i64;
                for batch in to_insert.chunks(BATCH_SIZE) {
                    ds_to.insert_events(bucket_to.id.as_str(), batch.to_vec())?;
                }
                // Never remove an old copy before committing its replacement.
                if !stale.is_empty() {
                    let mut seen = HashSet::new();
                    stale.retain(|id| seen.insert(*id));
                    destination_count -= stale.len() as i64;
                    ds_to.delete_events_by_id(bucket_to.id.as_str(), stale)?;
                }
                if source_max == Some(max_rowid) {
                    // The last page is committed below with the measured count.
                    break;
                }
                // Persist after dest flush so a crash cannot advance the
                // cursor past events the dest worker has not committed.
                // Replay dedup still covers insert-then-crash-before-cursor.
                persist_rowid_cursor(
                    ds_to,
                    cds,
                    &ck,
                    max_rowid,
                    destination_count,
                    &bucket_from.id,
                )?;
                let (next_batch, next_scanned) = read_page(max_rowid)
                    .unwrap_or_else(|| Ok((vec![], max_rowid)))
                    .map_err(|e| {
                        format!(
                            "get_events_since_rowid (page) failed for '{}': {e}",
                            bucket_from.id
                        )
                    })?;
                max_rowid = next_scanned;
                current_batch = next_batch;
            }
            let eventcount_to_new = ds_to.get_event_count(bucket_to.id.as_str())?;
            persist_rowid_cursor(
                ds_to,
                cds,
                &ck,
                max_rowid,
                eventcount_to_new,
                &bucket_from.id,
            )?;
            let new_events_count = eventcount_to_new - eventcount_to_old;
            if new_events_count > 0 {
                info!("  = Synced {} new events (rowid cursor)", events_sent);
            } else {
                info!("  ✓ Already up to date (rowid cursor)!");
            }
            return Ok(BucketReport {
                bucket_id: bucket_to.id,
                events_new: new_events_count,
                resumed_at: resume_sync_at,
                error: None,
            });
        }
    }
    // ── End rowid cursor fast path; fall through to timestamp-based path ────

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
    // to its unclipped destination counterpart. Nanosecond precision avoids millisecond-window
    // collisions between distinct events, consistent with the datastore's own event identity.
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
            let fp = (
                (e.timestamp + e.duration)
                    .timestamp_nanos_opt()
                    .unwrap_or(0),
                serde_json::to_string(&e.data).unwrap_or_default(),
            );
            *counts.entry(fp).or_insert(0) += 1;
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
        page.retain(|e| {
            let fp = (
                (e.timestamp + e.duration)
                    .timestamp_nanos_opt()
                    .unwrap_or(0),
                serde_json::to_string(&e.data).unwrap_or_default(),
            );
            match remaining.get_mut(&fp) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            }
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
    if new_events_count < 0 {
        return Err(format!(
            "Event count of bucket '{}' shrank during sync ({eventcount_to_old} -> {eventcount_to_new})",
            bucket_to.id
        ));
    }
    if new_events_count > 0 {
        info!("  = Synced {} new events", new_events_count);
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
        resumed_at: resume_sync_at,
        error: None,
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

    #[cfg(unix)]
    #[test]
    fn sync_folder_that_links_nowhere_is_named_in_the_error() {
        let dir = temp_dir();
        let link = dir.join("ActivityWatchSync");
        let target = dir.join("Dropbox");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = maybe_setup_local_remote(&link, "device-local", SyncMode::Push)
            .err()
            .unwrap();
        let msg = sync_dir_error(&link, err.as_ref());
        assert!(msg.contains(link.to_str().unwrap()), "{msg}");
        assert!(
            msg.contains(&format!(
                "a link to {}, which doesn't exist",
                target.display()
            )),
            "{msg}"
        );
        // What a push passes: a host folder below the broken link.
        let host = link.join("host");
        let err = maybe_setup_local_remote(&host, "device-local", SyncMode::Push)
            .err()
            .unwrap();
        let msg = sync_dir_error(&host, err.as_ref());
        assert!(
            msg.contains(&format!(
                "{} is a link to {}, which doesn't exist",
                link.display(),
                target.display()
            )),
            "{msg}"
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
        pull_from_remotes(
            &remotes,
            &dest,
            &SyncSpec::default(),
            &mut report,
            false,
            None,
        )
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

    /// One bucket failing while its sibling imports must not look like a clean
    /// import: the peer stays `imported` (the sibling did), but the failed bucket
    /// is on the report so `status` and the daemon log line show it
    /// (ActivityWatch/aw-server-rust#875 item 13).
    #[test]
    fn per_bucket_failure_is_reported_as_a_warning() {
        let src = Datastore::new_in_memory(false);
        src.create_bucket(&bucket("aw-watcher-window", "host-ok"))
            .unwrap();
        // A punctuation-only hostname sanitizes to the unknown sentinel, which a
        // pull refuses per bucket.
        src.create_bucket(&bucket("aw-watcher-afk", "???")).unwrap();
        let dest = Datastore::new_in_memory(false);

        let db = peer_db("dev-a", "host-ok", PathBuf::from("/nonexistent-a.db"));
        let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> = vec![(&db, &src)];
        let mut report = dummy_report();
        pull_from_remotes(
            &remotes,
            &dest,
            &SyncSpec::default(),
            &mut report,
            true,
            None,
        )
        .expect("one bucket failing must stay Ok");

        assert!(
            dest.get_buckets()
                .unwrap()
                .contains_key("aw-watcher-window-synced-from-host-ok"),
            "the healthy bucket still imports"
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("host-ok") && w.contains("aw-watcher-afk failed")),
            "the failed bucket must be on the report, got: {:?}",
            report.warnings
        );
        assert!(report.summary_message().contains("aw-watcher-afk failed"));
        src.close();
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
        let err = pull_from_remotes(
            &remotes,
            &dest,
            &SyncSpec::default(),
            &mut report,
            false,
            None,
        )
        .expect_err("total failure must be Err");
        assert!(
            err.contains("all 2 peers failed"),
            "error should report total failure, got: {err}"
        );
        broken_a.close();
        broken_b.close();
        dest.close();
    }

    /// #875 item 8: when every peer fails on pull, this device must still
    /// push its own data. Before, the pull error returned before the push
    /// block, so one shared bad peer stopped every device publishing.
    #[test]
    fn all_peers_failing_on_pull_still_pushes_own_data() {
        let local = Datastore::new_in_memory(false);
        local
            .create_bucket(&bucket("aw-watcher-window_own-host", "own-host"))
            .unwrap();
        let event: aw_models::Event = serde_json::from_value(serde_json::json!({
            "timestamp": "2026-01-01T12:00:00Z", "duration": 60,
            "data": {"app": "editor", "title": "unsynced activity"}
        }))
        .unwrap();
        local
            .insert_events("aw-watcher-window_own-host", std::slice::from_ref(&event))
            .unwrap();
        let staging = Datastore::new_in_memory(false);
        let broken = unreadable_peer("push-after-pull");
        let db = peer_db("dev-a", "host-a", PathBuf::from("/nonexistent-a.db"));
        let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> = vec![(&db, &broken)];
        let mut report = SyncReport::new(SyncMode::Both);

        let err = pull_then_push(
            Some(Ok(remotes.as_slice())),
            &local,
            Some(&staging),
            "own-device",
            &SyncSpec::default(),
            &mut report,
            None,
        )
        .expect_err("a failed pull is still reported as Err");

        assert!(err.contains("all 1 peers failed"), "got: {err}");
        assert!(
            staging
                .get_buckets()
                .unwrap()
                .contains_key("aw-watcher-window_own-host"),
            "own bucket must be pushed despite the pull failure"
        );
        assert_eq!(report.pushed.len(), 1);
        assert_eq!(report.pushed[0].events_new, 1);
        let copied = staging
            .get_events("aw-watcher-window_own-host", None, None, None)
            .unwrap();
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].timestamp, event.timestamp);
        assert_eq!(copied[0].duration, event.duration);
        assert_eq!(copied[0].data, event.data);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.starts_with("pull failed:")),
            "pull failure must stay visible: {:?}",
            report.warnings
        );
        broken.close();
        local.close();
        staging.close();
    }

    /// Same as above when every peer already failed to *open*.
    #[test]
    fn peer_open_failure_still_pushes_own_data() {
        let local = Datastore::new_in_memory(false);
        local
            .create_bucket(&bucket("aw-watcher-afk_own-host", "own-host"))
            .unwrap();
        let event: aw_models::Event = serde_json::from_value(serde_json::json!({
            "timestamp": "2026-01-02T12:00:00Z", "duration": 30,
            "data": {"status": "not-afk"}
        }))
        .unwrap();
        local
            .insert_events("aw-watcher-afk_own-host", std::slice::from_ref(&event))
            .unwrap();
        let staging = Datastore::new_in_memory(false);
        let mut report = SyncReport::new(SyncMode::Both);

        let err = pull_then_push(
            Some(Err("all 2 discovered peers failed to open".to_string())),
            &local,
            Some(&staging),
            "own-device",
            &SyncSpec::default(),
            &mut report,
            None,
        )
        .expect_err("open failure is still Err");

        assert!(err.contains("failed to open"), "got: {err}");
        assert!(staging
            .get_buckets()
            .unwrap()
            .contains_key("aw-watcher-afk_own-host"));
        assert_eq!(report.pushed[0].events_new, 1);
        let copied = staging
            .get_events("aw-watcher-afk_own-host", None, None, None)
            .unwrap();
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].timestamp, event.timestamp);
        assert_eq!(copied[0].duration, event.duration);
        assert_eq!(copied[0].data, event.data);
        local.close();
        staging.close();
    }

    /// Pull-only passes keep the old contract: no push, pull error returned.
    #[test]
    fn pull_only_failure_is_err_without_push() {
        let local = Datastore::new_in_memory(false);
        let broken = unreadable_peer("pull-only");
        let db = peer_db("dev-a", "host-a", PathBuf::from("/nonexistent-a.db"));
        let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> = vec![(&db, &broken)];
        let mut report = SyncReport::new(SyncMode::Pull);
        pull_then_push(
            Some(Ok(remotes.as_slice())),
            &local,
            None,
            "own-device",
            &SyncSpec::default(),
            &mut report,
            None,
        )
        .expect_err("total pull failure is Err");
        assert!(report.pushed.is_empty());
        broken.close();
        local.close();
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
        pull_from_remotes(
            &remotes,
            &dest,
            &SyncSpec::default(),
            &mut report,
            false,
            None,
        )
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

#[cfg(test)]
mod rowid_cursor_tests {
    //! Tests for the per-source rowid cursor introduced in #696.
    //!
    //! These tests live here (not in `tests/sync.rs`) to access the private
    //! `sync_datastores_with_cursor` function.  The integration test file uses
    //! only the public `sync_datastores` API, which does not thread cursor
    //! state (cursor support is only available on the `sync_run` pull path).

    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn corrupt_cursor_store_is_rejected_before_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cursors.db");
        fs::write(&path, b"not a sqlite database").unwrap();
        if let Ok(ds) = open_or_create_cursor_ds(&path) {
            ds.close();
            panic!("a broken cursor store must trigger timestamp fallback");
        }
    }

    #[test]
    fn get_stored_event_missing_event_is_none_not_error() {
        // Regression: a missing event must come back as Ok(None) per the
        // AccessMethod contract, not Err(NoSuchEvent) — reconcile callers use
        // `?` and an error would abort the whole bucket pull.
        let ds = Datastore::new_in_memory(false);
        ds.create_bucket(&make_bucket("missing-event", "dev"))
            .unwrap();
        let stored = AccessMethod::get_stored_event(&ds, "missing-event", 12345).unwrap();
        assert!(stored.is_none());
    }

    fn make_bucket(id: &str, hostname: &str) -> Bucket {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "type": "test",
            "hostname": hostname,
            "client": "test"
        }))
        .unwrap()
    }

    fn make_event(ts_offset_secs: i64) -> Event {
        let ts = Utc::now() - Duration::seconds(3600) + Duration::seconds(ts_offset_secs);
        serde_json::from_value(serde_json::json!({
            "timestamp": ts.to_rfc3339(),
            "duration": 1,
            "data": {"seq": ts_offset_secs}
        }))
        .unwrap()
    }

    #[test]
    fn different_destination_servers_do_not_share_progress() {
        let root = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let first = AwClient::new("localhost", 5600, "test").unwrap();
        let second = AwClient::new("localhost", 5667, "test").unwrap();
        let path_for = |client: &AwClient| {
            // Mirror the production path selection, relocating only the local state dir.
            let path =
                cursor_store_path_for_destination(root.path(), client, "same-device").unwrap();
            local.path().join(path.file_name().unwrap())
        };
        let first_path = path_for(&first);
        let second_path = path_for(&second);
        let source = Datastore::new_in_memory(false);
        let destination_a = Datastore::new_in_memory(false);
        let destination_b = Datastore::new_in_memory(false);
        let bucket = "destination-scope";
        let device = "peer";
        let dest_id = "destination-scope-synced-from-peer";
        source.create_bucket(&make_bucket(bucket, device)).unwrap();
        // Both destinations have the same count and newest event, but B lacks
        // an old backfill outside reconciliation. A's checkpoint cannot prove
        // anything about B, even when both servers report the same device id.
        let old = make_event(-30 * 24 * 3600);
        let newest = make_event(200);
        source
            .insert_events(bucket, &[old, newest.clone()])
            .unwrap();
        destination_b
            .create_bucket(&make_bucket(dest_id, device))
            .unwrap();
        destination_b
            .insert_events(dest_id, &[make_event(-29 * 24 * 3600), newest])
            .unwrap();
        for (destination, path) in [
            (&destination_a, &first_path),
            (&destination_b, &second_path),
        ] {
            let cursors = open_or_create_cursor_ds(path).unwrap();
            sync_datastores_with_cursor(
                &source,
                destination,
                false,
                None,
                &SyncSpec::default(),
                Some(&cursors),
                Some(device),
            )
            .unwrap();
            cursors.close();
        }
        let events = destination_b.get_events(dest_id, None, None, None).unwrap();
        assert!(
            events.iter().any(|e| e.data["seq"] == -30 * 24 * 3600),
            "a second destination must replay the old source row: {events:?}"
        );
        assert_ne!(first_path, second_path);
        assert_eq!(path_for(&first), first_path);
        assert_eq!(
            cursor_store_path_for_destination(&root.path().join("."), &first, "same-device")
                .unwrap(),
            cursor_store_path_for_destination(root.path(), &first, "same-device").unwrap()
        );
        let other_host = AwClient::new("127.0.0.2", 5600, "test").unwrap();
        assert_ne!(path_for(&other_host), first_path);
        assert_ne!(
            cursor_store_path_for_destination(root.path(), &first, "other-device").unwrap(),
            cursor_store_path_for_destination(root.path(), &first, "same-device").unwrap()
        );
        source.close();
        destination_a.close();
        destination_b.close();
    }

    #[test]
    fn selected_file_identity_is_canonical_across_pull_entrypoints() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("peer");
        let folder = host.join("same-device");
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("sync.db");
        fs::write(&path, []).unwrap();
        let daemon = RemoteDb {
            hostname: "peer".into(),
            device_id: "same-device".into(),
            path: path.clone(),
            size: 0,
        };
        let cli = RemoteDb {
            path: host.join(".").join("same-device").join("sync.db"),
            ..daemon.clone()
        };
        assert_eq!(
            source_cursor_identity(&daemon).unwrap(),
            source_cursor_identity(&cli).unwrap()
        );
        #[cfg(unix)]
        {
            let alias = root.path().join("alias.db");
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            let linked = RemoteDb {
                path: alias,
                ..daemon.clone()
            };
            assert_eq!(
                source_cursor_identity(&daemon).unwrap(),
                source_cursor_identity(&linked).unwrap()
            );
        }
        fs::write(folder.join("test.db"), []).unwrap();
        let other = RemoteDb {
            path: folder.join("test.db"),
            ..daemon.clone()
        };
        assert_ne!(
            source_cursor_identity(&daemon).unwrap(),
            source_cursor_identity(&other).unwrap()
        );
        fs::remove_file(&path).unwrap();
        assert!(source_cursor_identity(&daemon).is_err());
    }

    #[test]
    fn switching_same_device_peer_files_replays_distinct_old_history() {
        for second_count in [2, 3] {
            let root = tempfile::tempdir().unwrap();
            let device = "same-device";
            let bucket = "source-scope";
            let dest_id = "source-scope-synced-from-peer";
            let first_path = root.path().join("test.db");
            let second_path = root.path().join("sync.db");
            let first = create_datastore(&first_path).unwrap();
            let second = create_datastore(&second_path).unwrap();
            let destination = Datastore::new_in_memory(false);
            let cursors = Datastore::new_in_memory(false);
            let newest = make_event(200);
            for (source, offset) in [(&first, -30 * 24 * 3600), (&second, -29 * 24 * 3600)] {
                source.create_bucket(&make_bucket(bucket, "peer")).unwrap();
                source
                    .insert_events(bucket, &[make_event(offset), newest.clone()])
                    .unwrap();
                source.force_commit().unwrap();
            }
            if second_count == 3 {
                second.insert_events(bucket, &[make_event(300)]).unwrap();
                second.force_commit().unwrap();
            }
            // Old device-only progress is ambiguous and must not be inherited.
            persist_rowid_cursor(
                &destination,
                &cursors,
                &cursor_key(device, bucket),
                2,
                0,
                dest_id,
            )
            .unwrap();
            for (path, source) in [
                (&first_path, &first),
                (&second_path, &second),
                (&second_path, &second),
                (&first_path, &first),
            ] {
                let peer = RemoteDb {
                    hostname: "peer".into(),
                    device_id: device.into(),
                    path: path.clone(),
                    size: 0,
                };
                pull_from_remotes(
                    &[(&peer, source as &dyn AccessMethod)],
                    &destination,
                    &SyncSpec {
                        path: root.path().to_path_buf(),
                        ..SyncSpec::default()
                    },
                    &mut SyncReport::new(SyncMode::Pull),
                    true,
                    Some(&cursors),
                )
                .unwrap();
            }
            let events = destination.get_events(dest_id, None, None, None).unwrap();
            assert!(events.iter().any(|e| e.data["seq"] == -29 * 24 * 3600),
                "switching to a same-device file with an equal-or-higher maximum must recover its old history: {events:?}");
            assert!(events.iter().any(|e| e.data["seq"] == -30 * 24 * 3600));
            assert_eq!(
                events.len(),
                second_count + 1,
                "repeated pulls must not duplicate shared rows"
            );
            first.close();
            second.close();
            destination.close();
            cursors.close();
        }
    }

    #[test]
    fn broadening_start_date_replays_previously_excluded_history() {
        let source = Datastore::new_in_memory(false);
        let destination = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        let bucket = "start-scope";
        let device = "peer";
        source.create_bucket(&make_bucket(bucket, device)).unwrap();
        let old = make_event(-30 * 24 * 3600);
        let newest = make_event(200);
        source
            .insert_events(bucket, &[old.clone(), newest.clone()])
            .unwrap();
        for start in [Some(newest.timestamp), None] {
            sync_datastores_with_cursor(
                &source,
                &destination,
                false,
                None,
                &SyncSpec {
                    start,
                    ..SyncSpec::default()
                },
                Some(&cursors),
                Some(device),
            )
            .unwrap();
        }
        let dest_id = "start-scope-synced-from-peer";
        let events = destination.get_events(dest_id, None, None, None).unwrap();
        assert_eq!(
            events.len(),
            2,
            "broadening the range must recover old rows: {events:?}"
        );
        assert!(events.iter().any(|e| e.timestamp == old.timestamp));
        source.close();
        destination.close();
        cursors.close();
    }

    #[test]
    fn restored_nonempty_destination_recovers_backfill_without_duplicates() {
        let source = Datastore::new_in_memory(false);
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        let bucket = "restore";
        let device = "peer";
        let dest_id = "restore-synced-from-peer";
        source.create_bucket(&make_bucket(bucket, device)).unwrap();
        let initial = [make_event(100), make_event(200)];
        source.insert_events(bucket, &initial).unwrap();
        let pull = |to: &Datastore| {
            sync_datastores_with_cursor(
                &source,
                to,
                false,
                None,
                &SyncSpec::default(),
                Some(&cursors),
                Some(device),
            )
            .unwrap()
        };
        pull(&dest);

        // The backup predates a page of late arrivals and a newer event.
        // Merely resuming from the backup's newest timestamp would lose the former.
        let mut more: Vec<_> = (0..BATCH_SIZE).map(|i| make_event(i as i64)).collect();
        more.push(make_event(300));
        source.insert_events(bucket, &more).unwrap();
        pull(&dest);
        let expected = dest.get_events(dest_id, None, None, None).unwrap();
        assert_eq!(expected.len(), initial.len() + more.len());

        // Restore only the destination, keeping the newer local cursor file.
        let ck = cursor_key(device, bucket);
        for legacy in [false, true] {
            if legacy {
                // Older builds stored the rowid alone, without the count.
                let max_id = source.get_max_event_rowid(bucket).unwrap();
                cursors
                    .set_key_value_and_commit(&ck, &max_id.to_string())
                    .unwrap();
            }
            let backup = Datastore::new_in_memory(false);
            backup.create_bucket(&make_bucket(dest_id, device)).unwrap();
            backup.insert_events(dest_id, &initial).unwrap();
            for _ in 0..2 {
                pull(&backup);
                let restored = backup.get_events(dest_id, None, None, None).unwrap();
                assert_eq!(restored, expected);
                let saved = load_rowid_cursor(&cursors, &ck).unwrap().unwrap();
                assert_eq!(saved.destination_count, expected.len() as i64);
            }
            backup.close();
        }
        source.close();
        dest.close();
        cursors.close();
    }

    #[test]
    fn in_place_heartbeat_extension_reaches_destination() {
        check_heartbeat_extension(5);
    }

    #[test]
    fn zero_duration_heartbeat_at_resume_extends_in_place() {
        check_heartbeat_extension(0);
    }

    fn check_heartbeat_extension(initial: i64) {
        let source = Datastore::new_in_memory(false);
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        let bucket_id = "heartbeat";
        let device = "heartbeat-device";
        let dest_id = format!("{bucket_id}-synced-from-{device}");
        source
            .create_bucket(&make_bucket(bucket_id, device))
            .unwrap();
        let base = Utc::now() - Duration::seconds(3600);
        let event = make_event_full(base, 0, initial, serde_json::json!({"app": "firefox"}));
        source
            .insert_events(bucket_id, std::slice::from_ref(&event))
            .unwrap();
        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &spec,
                Some(&cursors),
                Some(device),
            )
            .unwrap()
        };
        pull();
        let before = source.get_events(bucket_id, None, None, None).unwrap()[0].id;
        let heartbeat = make_event_full(
            base,
            initial,
            60 - initial,
            serde_json::json!({"app": "firefox"}),
        );
        source.heartbeat(bucket_id, heartbeat, 60.0).unwrap();
        source.force_commit().unwrap();
        let updated = source.get_events(bucket_id, None, None, None).unwrap();
        assert_eq!(updated[0].id, before, "heartbeat must update in place");
        assert_eq!(updated[0].duration, Duration::seconds(60));
        pull();
        let copied = dest.get_events(&dest_id, None, None, None).unwrap();
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].duration, Duration::seconds(60));
        pull();
        assert_eq!(dest.get_event_count(&dest_id, None, None).unwrap(), 1);
        source.close();
        dest.close();
        cursors.close();
    }

    #[test]
    fn heartbeat_extension_preserves_same_timestamp_data_sibling() {
        for sibling_duration in [5, 10] {
            let source = Datastore::new_in_memory(false);
            let dest = Datastore::new_in_memory(false);
            let cursors = Datastore::new_in_memory(false);
            let bucket = "heartbeat-siblings";
            let device = "peer";
            let dest_id = "heartbeat-siblings-synced-from-peer";
            source.create_bucket(&make_bucket(bucket, device)).unwrap();
            let base = Utc::now() - Duration::hours(1);
            let data = serde_json::json!({"app": "firefox"});
            source
                .insert_events(
                    bucket,
                    &[
                        make_event_full(base, 0, sibling_duration, data.clone()),
                        make_event_full(base, 0, 10, data.clone()),
                    ],
                )
                .unwrap();
            let pull = || {
                sync_datastores_with_cursor(
                    &source,
                    &dest,
                    false,
                    None,
                    &SyncSpec::default(),
                    Some(&cursors),
                    Some(device),
                )
                .unwrap();
            };
            pull();
            let before = source.get_max_event_rowid(bucket).unwrap();
            source
                .heartbeat(bucket, make_event_full(base, 10, 10, data), 60.0)
                .unwrap();
            assert_eq!(source.get_max_event_rowid(bucket).unwrap(), before);
            let mut expected: Vec<_> = source
                .get_events(bucket, None, None, None)
                .unwrap()
                .iter()
                .map(|e| e.duration.num_seconds())
                .collect();
            expected.sort_unstable();
            assert!(
                expected.contains(&20),
                "heartbeat must extend one source row"
            );
            for _ in 0..2 {
                pull();
                let mut durations: Vec<_> = dest
                    .get_events(dest_id, None, None, None)
                    .unwrap()
                    .iter()
                    .map(|e| e.duration.num_seconds())
                    .collect();
                durations.sort_unstable();
                assert_eq!(durations, expected);
            }
            source.close();
            dest.close();
            cursors.close();
        }
    }

    #[test]
    fn reconciled_replacement_still_retires_different_duration_copy() {
        let source = Datastore::new_in_memory(false);
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        let bucket = "edited-siblings";
        let device = "peer";
        let dest_id = "edited-siblings-synced-from-peer";
        source.create_bucket(&make_bucket(bucket, device)).unwrap();
        let base = Utc::now() - Duration::hours(1);
        source
            .insert_events(
                bucket,
                &[
                    make_event_full(base, 0, 5, serde_json::json!({"title": "A"})),
                    make_event_full(base, 0, 10, serde_json::json!({"title": "B"})),
                ],
            )
            .unwrap();
        let pull = || {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &SyncSpec::default(),
                Some(&cursors),
                Some(device),
            )
            .unwrap()
        };
        pull();
        let old = source
            .get_events(bucket, None, None, None)
            .unwrap()
            .into_iter()
            .find(|e| e.data["title"] == "A")
            .unwrap();
        source
            .delete_events_by_id(bucket, vec![old.id.unwrap()])
            .unwrap();
        source
            .insert_events(
                bucket,
                &[make_event_full(
                    base,
                    0,
                    10,
                    serde_json::json!({"title": "C"}),
                )],
            )
            .unwrap();
        for _ in 0..2 {
            pull();
            let events = dest.get_events(dest_id, None, None, None).unwrap();
            let mut titles: Vec<_> = events
                .iter()
                .map(|e| e.data["title"].as_str().unwrap())
                .collect();
            titles.sort_unstable();
            assert_eq!(titles, vec!["B", "C"]);
        }
        source.close();
        dest.close();
        cursors.close();
    }

    #[test]
    fn identical_zero_duration_occurrences_survive_incremental_pulls_and_replay() {
        let source = Datastore::new_in_memory(false);
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        let bucket = "clicks";
        let device = "peer";
        let dest_id = "clicks-synced-from-peer";
        source.create_bucket(&make_bucket(bucket, device)).unwrap();
        let event = make_event_full(Utc::now(), 0, 0, serde_json::json!({"key": "enter"}));
        let pull = || {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &SyncSpec::default(),
                Some(&cursors),
                Some(device),
            )
            .unwrap();
            dest.get_event_count(dest_id, None, None).unwrap()
        };
        for expected in [1, 2] {
            source
                .insert_events(bucket, std::slice::from_ref(&event))
                .unwrap();
            assert_eq!(pull(), expected);
        }
        source
            .insert_events(bucket, &vec![event; BATCH_SIZE + 1])
            .unwrap();
        let total = BATCH_SIZE as i64 + 3;
        assert_eq!(pull(), total);
        // Roll the local cursor back behind two pages of identical rows.
        // A replay must account for prior pages, without inserting extras.
        persist_rowid_cursor(&dest, &cursors, &cursor_key(device, bucket), 1, 1, bucket).unwrap();
        assert_eq!(pull(), total);
        assert_eq!(pull(), total);
        source.close();
        dest.close();
        cursors.close();
    }

    #[derive(Debug)]
    struct ClippingDestination(Datastore);

    impl AccessMethod for ClippingDestination {
        fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
            AccessMethod::get_buckets(&self.0)
        }
        fn get_bucket(&self, id: &str) -> Result<Bucket, aw_datastore::DatastoreError> {
            self.0.get_bucket(id)
        }
        fn create_bucket(&self, bucket: &Bucket) -> Result<(), aw_datastore::DatastoreError> {
            AccessMethod::create_bucket(&self.0, bucket)
        }
        fn get_events(
            &self,
            id: &str,
            start: Option<DateTime<Utc>>,
            end: Option<DateTime<Utc>>,
            limit: Option<u64>,
        ) -> Result<Vec<Event>, String> {
            if let (Some(start), Some(end)) = (start, end) {
                assert!(end - start <= EDIT_RECONCILE_LOOKBACK, "unbounded probe");
            }
            AccessMethod::get_events(&self.0, id, start, end, limit)
        }
        fn insert_events(&self, id: &str, events: Vec<Event>) -> Result<(), String> {
            AccessMethod::insert_events(&self.0, id, events)
        }
        fn get_event_count(&self, id: &str) -> Result<i64, String> {
            AccessMethod::get_event_count(&self.0, id)
        }
        fn heartbeat(&self, id: &str, event: Event, duration: f64) -> Result<(), String> {
            AccessMethod::heartbeat(&self.0, id, event, duration)
        }
        fn delete_events_by_id(&self, id: &str, ids: Vec<i64>) -> Result<(), String> {
            AccessMethod::delete_events_by_id(&self.0, id, ids)
        }
        fn get_stored_event(&self, id: &str, event_id: i64) -> Result<Option<Event>, String> {
            AccessMethod::get_stored_event(&self.0, id, event_id)
        }
        // Deliberately inherit get_events_unclipped: old HTTP servers ignore it.
    }

    #[test]
    fn rowid_probes_batch_dense_starts_but_skip_distant_gaps() {
        let now = Utc::now();
        let old = now - Duration::days(30);
        let mut starts: HashSet<_> = (0..=3600).map(|s| now + Duration::seconds(s)).collect();
        starts.insert(old);
        assert_eq!(
            rowid_probe_windows(&starts),
            vec![(old, old), (now, now + Duration::hours(1))]
        );
    }

    #[test]
    fn mixed_backfill_page_bounds_probes_and_replays_overlapping_events() {
        let source = Datastore::new_in_memory(false);
        let dest = ClippingDestination(Datastore::new_in_memory(false));
        let cursors = Datastore::new_in_memory(false);
        let bucket = "mixed";
        let device = "peer";
        let dest_id = "mixed-synced-from-peer";
        source.create_bucket(&make_bucket(bucket, device)).unwrap();
        let base = Utc::now() - Duration::days(31);
        let day = 86_400;
        // The middle event crosses two probes. On replay, a clipping backend
        // returns a fragment at each, neither of which is the stored event.
        let events = [
            make_event_full(base, 30 * day, 2, serde_json::json!({"n": 3})),
            make_event_full(base, 0, 16 * day, serde_json::json!({"n": 1})),
            make_event_full(base, 15 * day, 2, serde_json::json!({"n": 2})),
        ];
        source.insert_events(bucket, &events).unwrap();
        let pull = || {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &SyncSpec::default(),
                Some(&cursors),
                Some(device),
            )
            .unwrap();
        };
        pull();
        persist_rowid_cursor(&dest, &cursors, &cursor_key(device, bucket), 0, 0, bucket).unwrap();
        pull();
        assert_eq!(
            dest.0.get_events(dest_id, None, None, None).unwrap(),
            source.get_events(bucket, None, None, None).unwrap()
        );
        source.close();
        dest.0.close();
        cursors.close();
    }

    #[test]
    fn clipping_destination_does_not_delete_overlapping_source_event() {
        let source = Datastore::new_in_memory(false);
        let dest = ClippingDestination(Datastore::new_in_memory(false));
        let cursors = Datastore::new_in_memory(false);
        let bucket_id = "clipping";
        let device = "clip-device";
        let dest_id = format!("{bucket_id}-synced-from-{device}");
        source
            .create_bucket(&make_bucket(bucket_id, device))
            .unwrap();
        let base = Utc::now() - Duration::seconds(3600);
        source
            .insert_events(
                bucket_id,
                &[
                    make_event_full(base, 0, 100, serde_json::json!({"kind": "long"})),
                    make_event_full(base, 200, 1, serde_json::json!({"kind": "tail"})),
                ],
            )
            .unwrap();
        let pull = || {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &SyncSpec::default(),
                Some(&cursors),
                Some(device),
            )
            .unwrap()
        };
        pull();
        source
            .insert_events(
                bucket_id,
                &[make_event_full(
                    base,
                    50,
                    1,
                    serde_json::json!({"kind": "backfill"}),
                )],
            )
            .unwrap();
        pull();
        let copied = dest.0.get_events(&dest_id, None, None, None).unwrap();
        assert!(
            copied.iter().any(|e| e.data["kind"] == "long"
                && e.timestamp == base
                && e.duration == Duration::seconds(100)),
            "clipped query results must not authorize deletion of a live row: {copied:?}"
        );
        assert_eq!(copied.len(), 3);
        source.close();
        dest.0.close();
        cursors.close();
    }

    fn pull_past_corrupt_page(corrupt_count: usize) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let bucket_id = "corrupt-page";
        let device = "corrupt-device";
        let source = Datastore::new(path.to_string_lossy().into_owned(), false);
        source
            .create_bucket(&make_bucket(bucket_id, device))
            .unwrap();
        let events: Vec<_> = (0..=BATCH_SIZE)
            .map(|i| make_event(i as i64 * 10))
            .collect();
        source.insert_events(bucket_id, &events).unwrap();
        source.force_commit().unwrap();
        source.close();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE events SET data = 'invalid json' WHERE id <= ?1",
            [corrupt_count as i64],
        )
        .unwrap();
        drop(conn);
        let source = Datastore::new(path.to_string_lossy().into_owned(), false);
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        sync_datastores_with_cursor(
            &source,
            &dest,
            false,
            None,
            &SyncSpec::default(),
            Some(&cursors),
            Some(device),
        )
        .unwrap();
        let dest_id = format!("{bucket_id}-synced-from-{device}");
        assert_eq!(
            dest.get_event_count(&dest_id, None, None).unwrap(),
            (BATCH_SIZE + 1 - corrupt_count) as i64,
            "a corrupt page must not prevent later valid rows syncing in this pass"
        );
        assert_eq!(
            load_rowid_cursor(&cursors, &cursor_key(device, bucket_id))
                .unwrap()
                .unwrap()
                .source_rowid,
            (BATCH_SIZE + 1) as i64
        );
        source.close();
        dest.close();
        cursors.close();
    }

    #[test]
    fn partially_corrupt_page_does_not_end_pull() {
        pull_past_corrupt_page(1);
    }

    #[test]
    fn fully_corrupt_page_does_not_end_pull() {
        pull_past_corrupt_page(BATCH_SIZE);
    }

    /// Core invariant: late-arriving events (old timestamps, new insertion order)
    /// must reach the destination on the second pull.
    ///
    /// Timeline:
    ///   1. Insert events T10, T20, T30 into source.
    ///   2. Pull with cursor — establishes cursor at rowid 3 (3 events seen).
    ///   3. Insert BACKFILL event T5 (timestamp OLDER than everything already
    ///      synced) plus new event T40 into source.
    ///   4. Pull again with the same cursor — cursor was at rowid 3, so both
    ///      the backfill (rowid 4) and T40 (rowid 5) must be fetched.
    ///
    /// Without the rowid cursor, step 4 would use `resume_sync_at = T30+1s`
    /// (dest newest end-time), and T5 would be permanently invisible.
    #[test]
    fn late_arriving_backfill_syncs_on_second_pull() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        // Cursor database lives in a temporary directory.
        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-test-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        // Source bucket hostname must match what sync builds the dest bucket id from.
        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);

        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();
        ds_src.force_commit().unwrap();

        // ── First batch: three events with well-separated timestamps ──────────
        let batch1: Vec<Event> = [10i64, 20, 30].iter().map(|&s| make_event(s)).collect();
        ds_src.insert_events(bucket_id, &batch1).unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        let src_did = src_hostname;
        sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &spec,
            Some(&cursor_ds),
            Some(src_did),
        )
        .expect("first pull must succeed");

        let after_first = ds_dest
            .get_event_count(&dest_bucket_id, None, None)
            .unwrap();
        assert_eq!(
            after_first, 3,
            "first pull must import the 3 initial events"
        );

        // ── Backfill: insert T5 (OLDER timestamp) AND T40 (newer timestamp) ──
        // T5 has an insertion-order rowid > 3, so the cursor catches it.
        // Without cursor, `resume_sync_at = T30+1s` would miss T5 forever.
        let backfill = make_event(5); // timestamp older than already-synced T10
        let new_event = make_event(40); // timestamp newer than everything
        ds_src
            .insert_events(bucket_id, &[backfill, new_event])
            .unwrap();
        ds_src.force_commit().unwrap();

        sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &spec,
            Some(&cursor_ds),
            Some(src_did),
        )
        .expect("second pull must succeed");

        let after_second = ds_dest
            .get_event_count(&dest_bucket_id, None, None)
            .unwrap();
        assert_eq!(
            after_second, 5,
            "second pull must import both the backfill (T5) and the new event (T40); \
             count was {after_second} (expected 5 = 3 initial + 2 new)"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// Crash-replay safety: a pull that dies between inserting a page and
    /// persisting the cursor leaves the cursor behind what was already
    /// inserted. The next pull re-fetches those rows; the (end_time, data)
    /// replay dedup must skip them instead of duplicating the destination.
    ///
    /// The replayed row here is a zero-duration event AT the resume boundary:
    /// its timestamp >= resume_sync_at, so reconcile_updated_events (whose
    /// window ends exclusively at resume) never matches it, and the stale-row
    /// delete only fires on differing data. Without the (end_time, data) dedup
    /// this pull re-inserts the row and the destination grows on every replay.
    #[test]
    fn replayed_rows_after_cursor_rollback_are_not_duplicated() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-replay-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();
        ds_src.force_commit().unwrap();

        let mut batch: Vec<Event> = [10i64, 20].iter().map(|&s| make_event(s)).collect();
        // Zero-duration instant event at the newest position: its end-time is
        // its timestamp, so it defines resume_sync_at exactly.
        let ts = Utc::now() - Duration::seconds(3600) + Duration::seconds(30);
        batch.push(
            serde_json::from_value(serde_json::json!({
                "timestamp": ts.to_rfc3339(),
                "duration": 0,
                "data": {"seq": 30}
            }))
            .unwrap(),
        );
        ds_src.insert_events(bucket_id, &batch).unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &spec,
            Some(&cursor_ds),
            Some(src_hostname),
        )
        .expect("first pull must succeed");
        assert_eq!(
            ds_dest
                .get_event_count(&dest_bucket_id, None, None)
                .unwrap(),
            3
        );

        // Simulate the crash window: rows were inserted at the destination but
        // the cursor persist never happened — roll the cursor back to rowid 2
        // so the next pull re-fetches row 3, which already exists at dest.
        let ck = cursor_key(src_hostname, bucket_id);
        persist_rowid_cursor(&ds_dest, &cursor_ds, &ck, 2, 2, bucket_id).unwrap();

        sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &spec,
            Some(&cursor_ds),
            Some(src_hostname),
        )
        .expect("replay pull must succeed");

        assert_eq!(
            ds_dest
                .get_event_count(&dest_bucket_id, None, None)
                .unwrap(),
            3,
            "replayed rows must be deduplicated, not re-inserted"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// A source-side edit (delete + insert at the same timestamp and duration)
    /// is a new source row above the cursor. reconcile_updated_events already
    /// copies the replacement, so the rowid loop must not insert it again.
    #[test]
    fn edited_event_is_not_copied_twice() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-edit-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();
        let initial: Vec<Event> = [10i64, 20, 30].iter().map(|&s| make_event(s)).collect();
        ds_src.insert_events(bucket_id, &initial).unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };
        pull();

        // Edit the middle event: delete it and insert a replacement with the
        // same timestamp and duration but different data.
        let original = ds_src
            .get_events(bucket_id, None, None, None)
            .unwrap()
            .into_iter()
            .find(|e| e.data["seq"] == 20)
            .unwrap();
        let mut edited = original.clone();
        edited.id = None;
        edited.data =
            serde_json::from_value(serde_json::json!({"seq": 20, "edited": true})).unwrap();
        ds_src
            .delete_events_by_id(bucket_id, vec![original.id.unwrap()])
            .unwrap();
        ds_src.insert_events(bucket_id, &[edited]).unwrap();
        ds_src.force_commit().unwrap();

        pull();

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        let seq20: Vec<&Event> = dest.iter().filter(|e| e.data["seq"] == 20).collect();
        assert_eq!(dest.len(), 3, "edit must not duplicate rows: {dest:?}");
        assert_eq!(seq20.len(), 1);
        assert_eq!(seq20[0].data.get("edited"), Some(&serde_json::json!(true)));

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// A device ID that contains a literal `%1F` must not collide with a device
    /// ID that contains the unit-separator character `\u{1f}`, even though
    /// `\u{1f}` is escaped to `%1F`.  The fix encodes `%` → `%25` first so that
    /// `"A%1F"` → `"A%251F"` while `"A\u{1f}"` → `"A%1F"`, keeping the keys distinct.
    #[test]
    fn cursor_key_no_collision_between_percent_escape_and_unit_separator() {
        // "A\u{1f}" with bucket "B" must differ from "A%1F" with bucket "B".
        let key_with_sep = cursor_key("A\u{1f}", "B");
        let key_with_literal = cursor_key("A%1F", "B");
        assert_ne!(
            key_with_sep, key_with_literal,
            "literal %1F and escaped \\u{{1f}} must not collide"
        );
        // Symmetrically for bucket_id.
        let bkey_with_sep = cursor_key("device", "bucket\u{1f}suffix");
        let bkey_with_literal = cursor_key("device", "bucket%1Fsuffix");
        assert_ne!(
            bkey_with_sep, bkey_with_literal,
            "literal %1F and escaped \\u{{1f}} in bucket_id must not collide"
        );
    }

    /// Cursor is stored per (device_id, bucket_id) so two different source
    /// devices do not share a cursor.
    #[test]
    fn cursors_are_device_scoped() {
        let ds_a = Datastore::new_in_memory(false);
        let ds_b = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-scope-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let bucket_id = "aw-watcher-test";
        ds_a.create_bucket(&make_bucket(bucket_id, "device-a"))
            .unwrap();
        ds_b.create_bucket(&make_bucket(bucket_id, "device-b"))
            .unwrap();
        ds_a.force_commit().unwrap();
        ds_b.force_commit().unwrap();

        let ev_a: Vec<Event> = [10i64, 20].iter().map(|&s| make_event(s)).collect();
        let ev_b: Vec<Event> = [15i64, 25].iter().map(|&s| make_event(s)).collect();
        ds_a.insert_events(bucket_id, &ev_a).unwrap();
        ds_b.insert_events(bucket_id, &ev_b).unwrap();
        ds_a.force_commit().unwrap();
        ds_b.force_commit().unwrap();

        let spec = SyncSpec::default();

        sync_datastores_with_cursor(
            &ds_a,
            &ds_dest,
            false,
            None,
            &spec,
            Some(&cursor_ds),
            Some("device-a"),
        )
        .expect("pull from device-a must succeed");
        sync_datastores_with_cursor(
            &ds_b,
            &ds_dest,
            false,
            None,
            &spec,
            Some(&cursor_ds),
            Some("device-b"),
        )
        .expect("pull from device-b must succeed");

        // Each device's bucket gets its own cursor key; synced event counts are independent.
        let count_a = ds_dest
            .get_event_count("aw-watcher-test-synced-from-device-a", None, None)
            .unwrap();
        let count_b = ds_dest
            .get_event_count("aw-watcher-test-synced-from-device-b", None, None)
            .unwrap();
        assert_eq!(count_a, 2, "device-a bucket must have 2 events");
        assert_eq!(count_b, 2, "device-b bucket must have 2 events");

        cursor_ds.close();
        ds_a.close();
        ds_b.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// Flexible event builder: explicit base time, duration, and data, for
    /// tests that need events outside the reconcile lookback window or with
    /// a changed duration.
    fn make_event_full(
        base: DateTime<Utc>,
        offset_secs: i64,
        duration_secs: i64,
        data: serde_json::Value,
    ) -> Event {
        serde_json::from_value(serde_json::json!({
            "timestamp": (base + Duration::seconds(offset_secs)).to_rfc3339(),
            "duration": duration_secs,
            "data": data,
        }))
        .unwrap()
    }

    /// An edit of an event OLDER than the EDIT_RECONCILE_LOOKBACK window is
    /// invisible to reconcile_updated_events, so the rowid path must remove
    /// the stale dest row itself or the replacement is inserted next to it.
    #[test]
    fn edit_older_than_lookback_is_not_duplicated() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-oldedit-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        // Two events 20 days old, plus one fresh event. The dest resume marker
        // ends up at ~now, so the EDIT_RECONCILE_LOOKBACK window covers only
        // the last 7 days — the old pair is outside it.
        let old_base = Utc::now() - Duration::days(20);
        let initial: Vec<Event> = vec![
            make_event_full(old_base, 10, 1, serde_json::json!({"seq": 10})),
            make_event_full(old_base, 20, 1, serde_json::json!({"seq": 20})),
            make_event_full(Utc::now(), 0, 1, serde_json::json!({"seq": 30})),
        ];
        ds_src.insert_events(bucket_id, &initial).unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };
        pull();

        // Edit the middle event (delete + insert, same timestamp, new data).
        let original = ds_src
            .get_events(bucket_id, None, None, None)
            .unwrap()
            .into_iter()
            .find(|e| e.data["seq"] == 20)
            .unwrap();
        let mut edited = original.clone();
        edited.id = None;
        edited.data =
            serde_json::from_value(serde_json::json!({"seq": 20, "edited": true})).unwrap();
        ds_src
            .delete_events_by_id(bucket_id, vec![original.id.unwrap()])
            .unwrap();
        ds_src.insert_events(bucket_id, &[edited]).unwrap();
        ds_src.force_commit().unwrap();

        pull();

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        let seq20: Vec<&Event> = dest.iter().filter(|e| e.data["seq"] == 20).collect();
        assert_eq!(
            dest.len(),
            3,
            "out-of-window edit must not duplicate rows: {dest:?}"
        );
        assert_eq!(seq20.len(), 1, "exactly one seq-20 row expected: {dest:?}");
        assert_eq!(seq20[0].data.get("edited"), Some(&serde_json::json!(true)));

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// An in-window edit that CHANGES THE DURATION breaks the (timestamp,
    /// duration) identity reconcile_updated_events matches on, so reconcile
    /// never sees the replacement as an edit. The rowid path must still
    /// remove the stale dest row.
    #[test]
    fn longer_replacement_is_not_duplicated() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-longrepl-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        let initial: Vec<Event> = [10i64, 20, 30]
            .iter()
            .map(|&s| {
                make_event_full(
                    Utc::now() - Duration::seconds(3600),
                    s,
                    1,
                    serde_json::json!({"seq": s}),
                )
            })
            .collect();
        ds_src.insert_events(bucket_id, &initial).unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };
        pull();

        // Replace the middle event with a LONGER row: same timestamp, longer
        // duration, different data. Its identity does not match the dest row.
        let original = ds_src
            .get_events(bucket_id, None, None, None)
            .unwrap()
            .into_iter()
            .find(|e| e.data["seq"] == 20)
            .unwrap();
        let ts = original.timestamp;
        ds_src
            .delete_events_by_id(bucket_id, vec![original.id.unwrap()])
            .unwrap();
        ds_src
            .insert_events(
                bucket_id,
                &[make_event_full(
                    ts,
                    0,
                    60,
                    serde_json::json!({"seq": 20, "extended": true}),
                )],
            )
            .unwrap();
        ds_src.force_commit().unwrap();

        pull();

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        let seq20: Vec<&Event> = dest.iter().filter(|e| e.data["seq"] == 20).collect();
        assert_eq!(
            dest.len(),
            3,
            "longer replacement must not duplicate rows: {dest:?}"
        );
        assert_eq!(seq20.len(), 1, "exactly one seq-20 row expected: {dest:?}");
        assert_eq!(
            seq20[0].data.get("extended"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(seq20[0].duration, Duration::seconds(60));

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// An edit that changes only duration (same timestamp, same data) must
    /// replace the old destination row rather than accumulating a duplicate.
    /// Regression for the SourceFingerprint omitting end_time: the old
    /// (timestamp, data) key matched the source's updated row, so the stale
    /// check did not mark the old destination copy for deletion, and the rowid
    /// path then inserted the new row alongside the old one.
    #[test]
    fn duration_only_edit_is_not_duplicated() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-duronly-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        // Insert an initial event and sync it.
        let data = serde_json::json!({"app": "firefox"});
        let initial = vec![make_event_full(
            Utc::now() - Duration::seconds(3600),
            0,
            5,
            data.clone(),
        )];
        ds_src.insert_events(bucket_id, &initial).unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };
        pull();

        // Replace the event with a longer one at the same timestamp, same data.
        let original = ds_src
            .get_events(bucket_id, None, None, None)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let ts = original.timestamp;
        ds_src
            .delete_events_by_id(bucket_id, vec![original.id.unwrap()])
            .unwrap();
        ds_src
            .insert_events(bucket_id, &[make_event_full(ts, 0, 60, data.clone())])
            .unwrap();
        ds_src.force_commit().unwrap();

        pull();

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        assert_eq!(
            dest.len(),
            1,
            "duration-only edit must not duplicate: {dest:?}"
        );
        assert_eq!(
            dest[0].duration,
            Duration::seconds(60),
            "destination must hold the updated duration: {dest:?}"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// Two distinct events legitimately sharing a timestamp must both survive:
    /// a new chunk event at the same timestamp must not evict the destination
    /// copy of the older coexisting event. Regression for the review finding
    /// that the stale-row deletion keyed on "some chunk event at this
    /// timestamp differs" deleted legitimate same-timestamp neighbours.
    #[test]
    fn distinct_same_timestamp_events_are_not_deleted() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-coexist-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };

        // Event Y at timestamp T, synced first (cursor advances past its row).
        let ts_y = Utc::now() - Duration::seconds(1800);
        let ev_y: Event = serde_json::from_value(serde_json::json!({
            "timestamp": ts_y.to_rfc3339(),
            "duration": 1,
            "data": {"seq": 40, "kind": "y"}
        }))
        .unwrap();
        ds_src
            .insert_events(bucket_id, std::slice::from_ref(&ev_y))
            .unwrap();
        ds_src.force_commit().unwrap();
        pull();
        assert_eq!(
            ds_dest
                .get_events(&dest_bucket_id, None, None, None)
                .unwrap()
                .len(),
            1
        );

        // Event X at the SAME timestamp T with different data and a duration
        // that ends before `resume` (so reconcile_updated_events' clipped
        // read does not collapse it onto Y's identity). X then reaches the
        // rowid chunk and exercises the stale-row deletion against Y.
        let ev_x: Event = serde_json::from_value(serde_json::json!({
            "timestamp": ts_y.to_rfc3339(),
            "duration": 0.5,
            "data": {"seq": 40, "kind": "x"}
        }))
        .unwrap();
        ds_src
            .insert_events(bucket_id, std::slice::from_ref(&ev_x))
            .unwrap();
        ds_src.force_commit().unwrap();
        pull();

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        let kinds: Vec<String> = dest
            .iter()
            .filter_map(|e| e.data["kind"].as_str().map(String::from))
            .collect();
        assert_eq!(
            dest.len(),
            2,
            "both coexisting events must survive: {dest:?}"
        );
        assert!(
            kinds.contains(&"y".to_string()),
            "dest copy of Y was deleted: {dest:?}"
        );
        assert!(
            kinds.contains(&"x".to_string()),
            "new coexisting event missing: {dest:?}"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// A dest copy whose end_time was stored shorter than the source (e.g.
    /// clipped by a previous timestamp-path sync) must NOT be deleted when a
    /// new chunk event arrives at the same timestamp.  The stale-row key is
    /// (timestamp, data); end_time is excluded so a clipped copy with the
    /// same data survives.
    #[test]
    fn clipped_dest_row_not_deleted_by_new_same_timestamp_chunk_event() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-clipped-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        let base = Utc::now() - Duration::seconds(3600);
        // E1: a long event at T that will later have a "clipped" dest copy.
        let ev_e1_long = make_event_full(base, 0, 3600, serde_json::json!({"kind": "long"}));
        ds_src
            .insert_events(bucket_id, std::slice::from_ref(&ev_e1_long))
            .unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };
        // First pull: dest gets E1 with full 3600s duration; cursor advances to rowid 1.
        pull();

        // Simulate a previous timestamp-path sync that stored a CLIPPED copy:
        // delete the synced row and re-insert with a shorter duration (1s) but
        // the same data.  This mimics what the old cursor path would have left
        // in dest.
        let dest_ev = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        assert_eq!(dest_ev.len(), 1);
        ds_dest
            .delete_events_by_id(&dest_bucket_id, vec![dest_ev[0].id.unwrap()])
            .unwrap();
        let ev_e1_clipped = make_event_full(base, 0, 1, serde_json::json!({"kind": "long"}));
        ds_dest
            .insert_events(&dest_bucket_id, &[ev_e1_clipped])
            .unwrap();

        // E2: a new late-arriving event at the SAME timestamp T with different data.
        // Its rowid is above the cursor, so it enters the rowid chunk on the next pull.
        let ev_e2 = make_event_full(base, 0, 1, serde_json::json!({"kind": "backfill"}));
        ds_src
            .insert_events(bucket_id, std::slice::from_ref(&ev_e2))
            .unwrap();
        ds_src.force_commit().unwrap();

        // Second pull: chunk = [E2].  The stale-row check must NOT delete dest's
        // clipped E1 copy — source still has an event with (timestamp, data) =
        // (T, {"kind": "long"}), only the end_time differs.
        pull();

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        let kinds: Vec<&str> = dest
            .iter()
            .filter_map(|e| e.data["kind"].as_str())
            .collect();
        assert!(
            kinds.contains(&"long"),
            "clipped E1 copy must not be deleted: {dest:?}"
        );
        assert!(
            kinds.contains(&"backfill"),
            "new E2 must be inserted: {dest:?}"
        );
        assert_eq!(dest.len(), 2, "both events must be present: {dest:?}");

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// A new source event that shares (timestamp, data) with an existing one
    /// but has a different duration is a sibling, not a duration-only edit,
    /// as long as the original is still in the source. The dest copy of the
    /// original must survive (ActivityWatch/aw-server-rust#798).
    #[test]
    fn same_timestamp_and_data_sibling_does_not_delete_live_dest_copy() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-sibling-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };

        let base = Utc::now() - Duration::seconds(3600);
        let data = serde_json::json!({"kind": "same"});
        let ev_a = make_event_full(base, 0, 5, data.clone());
        ds_src.insert_events(bucket_id, &[ev_a]).unwrap();
        ds_src.force_commit().unwrap();
        pull();

        // B: distinct row at the same timestamp with the same data and a
        // longer duration. A stays in the source.
        let ev_b = make_event_full(base, 0, 10, data);
        ds_src.insert_events(bucket_id, &[ev_b]).unwrap();
        ds_src.force_commit().unwrap();
        pull();

        let mut durations: Vec<i64> = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap()
            .iter()
            .map(|e| e.duration.num_seconds())
            .collect();
        durations.sort();
        assert_eq!(
            durations,
            vec![5, 10],
            "dest must hold both siblings, A's copy must not be deleted"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// Existing timestamps are not a high-water mark for older arrivals.
    #[test]
    fn upgrade_imports_older_backfill_and_newer_tail_exactly_once() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-bootstrap-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();
        let initial = [make_event(30), make_event(5), make_event(40)];
        ds_src.insert_events(bucket_id, &initial).unwrap();
        ds_src.force_commit().unwrap();

        // Simulate the pre-upgrade state: destination has events (copied by
        // the timestamp path) but no stored rowid cursor.
        ds_dest
            .create_bucket(&make_bucket(&dest_bucket_id, "dest-host"))
            .unwrap();
        ds_dest
            .insert_events(&dest_bucket_id, &initial[..1])
            .unwrap();
        ds_dest.force_commit().unwrap();

        let spec = SyncSpec::default();
        for _ in 0..2 {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                Some(&cursor_ds),
                Some(src_hostname),
            )
            .expect("bootstrap pull must succeed");

            let copied = ds_dest
                .get_events(&dest_bucket_id, None, None, None)
                .unwrap();
            assert_eq!(copied.len(), initial.len());
            for event in &initial {
                assert!(copied.contains(event));
            }
        }
        let src_max = ds_src.get_max_event_rowid(bucket_id).unwrap();
        let stored = load_rowid_cursor(&cursor_ds, &cursor_key(src_hostname, bucket_id))
            .unwrap()
            .unwrap()
            .source_rowid;
        assert_eq!(
            stored, src_max,
            "cursor must equal source max rowid after bootstrap"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    /// Failed upgrades must not certify rows they failed to write.
    #[test]
    fn failed_upgrade_does_not_checkpoint_unwritten_rows() {
        #[derive(Debug)]
        struct FailWrites(Datastore);
        impl AccessMethod for FailWrites {
            fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
                AccessMethod::get_buckets(&self.0)
            }
            fn get_bucket(&self, id: &str) -> Result<Bucket, aw_datastore::DatastoreError> {
                self.0.get_bucket(id)
            }
            fn create_bucket(&self, bucket: &Bucket) -> Result<(), aw_datastore::DatastoreError> {
                AccessMethod::create_bucket(&self.0, bucket)
            }
            fn get_events(
                &self,
                id: &str,
                start: Option<DateTime<Utc>>,
                end: Option<DateTime<Utc>>,
                limit: Option<u64>,
            ) -> Result<Vec<Event>, String> {
                AccessMethod::get_events(&self.0, id, start, end, limit)
            }
            fn insert_events(&self, _id: &str, _events: Vec<Event>) -> Result<(), String> {
                Err("injected upgrade write failure".into())
            }
            fn get_event_count(&self, id: &str) -> Result<i64, String> {
                AccessMethod::get_event_count(&self.0, id)
            }
            fn heartbeat(&self, _id: &str, _event: Event, _duration: f64) -> Result<(), String> {
                Err("injected upgrade write failure".into())
            }
            fn delete_events_by_id(&self, id: &str, ids: Vec<i64>) -> Result<(), String> {
                AccessMethod::delete_events_by_id(&self.0, id, ids)
            }
            fn get_stored_event(&self, id: &str, event_id: i64) -> Result<Option<Event>, String> {
                AccessMethod::get_stored_event(&self.0, id, event_id)
            }
        }

        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = FailWrites(Datastore::new_in_memory(false));
        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-bootstrap-fail-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();
        let initial: Vec<Event> = [10i64, 20, 30].iter().map(|&s| make_event(s)).collect();
        ds_src.insert_events(bucket_id, &initial).unwrap();
        ds_src.force_commit().unwrap();
        ds_dest
            .0
            .create_bucket(&make_bucket(&dest_bucket_id, "dest-host"))
            .unwrap();
        ds_dest
            .0
            .insert_events(&dest_bucket_id, &[make_event(10)])
            .unwrap();
        ds_dest.0.force_commit().unwrap();

        let err = sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &SyncSpec::default(),
            Some(&cursor_ds),
            Some(src_hostname),
        )
        .expect_err("upgrade write must fail");
        assert!(
            err.contains("injected upgrade write failure"),
            "unexpected error: {err}"
        );
        assert!(
            cursor_ds
                .get_key_value(&cursor_key(src_hostname, bucket_id))
                .is_err(),
            "bootstrap cursor must not be persisted when the upgrade write fails"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.0.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    #[test]
    fn failed_first_page_flush_retries_from_zero_not_timestamp() {
        const DEST_ID: &str = "aw-watcher-test-synced-from-test-device";
        #[derive(Debug)]
        struct FlushFailDest(Datastore, bool);
        impl AccessMethod for FlushFailDest {
            fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
                AccessMethod::get_buckets(&self.0)
            }
            fn get_bucket(&self, id: &str) -> Result<Bucket, aw_datastore::DatastoreError> {
                self.0.get_bucket(id)
            }
            fn create_bucket(&self, bucket: &Bucket) -> Result<(), aw_datastore::DatastoreError> {
                AccessMethod::create_bucket(&self.0, bucket)
            }
            fn get_events(
                &self,
                id: &str,
                start: Option<DateTime<Utc>>,
                end: Option<DateTime<Utc>>,
                limit: Option<u64>,
            ) -> Result<Vec<Event>, String> {
                AccessMethod::get_events(&self.0, id, start, end, limit)
            }
            fn insert_events(&self, id: &str, events: Vec<Event>) -> Result<(), String> {
                AccessMethod::insert_events(&self.0, id, events)
            }
            fn get_event_count(&self, id: &str) -> Result<i64, String> {
                AccessMethod::get_event_count(&self.0, id)
            }
            fn heartbeat(&self, id: &str, event: Event, duration: f64) -> Result<(), String> {
                AccessMethod::heartbeat(&self.0, id, event, duration)
            }
            fn delete_events_by_id(&self, id: &str, ids: Vec<i64>) -> Result<(), String> {
                AccessMethod::delete_events_by_id(&self.0, id, ids)
            }
            fn get_stored_event(&self, id: &str, event_id: i64) -> Result<Option<Event>, String> {
                AccessMethod::get_stored_event(&self.0, id, event_id)
            }
            fn supports_durable_cursors(&self) -> Result<bool, String> {
                Ok(!self.1)
            }
            fn flush(&self) -> Result<(), String> {
                if self.0.get_event_count(DEST_ID, None, None).unwrap() == 0 {
                    return Ok(());
                }
                Err("injected dest crash before commit".into())
            }
        }

        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = FlushFailDest(Datastore::new_in_memory(false), false);
        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-flush-fail-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");
        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();
        // The second page is older than everything on the first. A retry
        // via timestamp bootstrap would silently skip this backfill.
        let mut events: Vec<_> = (0..BATCH_SIZE)
            .map(|i| make_event(100 + i as i64))
            .collect();
        events.push(make_event(1));
        ds_src.insert_events(bucket_id, &events).unwrap();
        ds_src.force_commit().unwrap();

        let err = sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &SyncSpec::default(),
            Some(&cursor_ds),
            Some(src_hostname),
        )
        .expect_err("flush failure must abort the pull");
        assert!(
            err.contains("injected dest crash before commit"),
            "unexpected error: {err}"
        );
        assert_eq!(
            ds_dest.0.get_event_count(DEST_ID, None, None).unwrap(),
            BATCH_SIZE as i64
        );
        let ck = cursor_key(src_hostname, bucket_id);
        let before_retry = load_rowid_cursor(&cursor_ds, &ck).unwrap();
        sync_datastores_with_cursor(
            &ds_src,
            &ds_dest.0,
            false,
            None,
            &SyncSpec::default(),
            Some(&cursor_ds),
            Some(src_hostname),
        )
        .expect("retry must resume the rowid pull");
        assert_eq!(
            ds_dest.0.get_event_count(DEST_ID, None, None).unwrap(),
            events.len() as i64
        );
        assert_eq!(before_retry.unwrap().source_rowid, 0);

        // A legacy destination with no durability barrier must still pull via
        // the timestamp path, never call flush, and never save a rowid cursor.
        let legacy_cursors = Datastore::new_in_memory(false);
        let legacy_dest = FlushFailDest(Datastore::new_in_memory(false), true);
        sync_datastores_with_cursor(
            &ds_src,
            &legacy_dest,
            false,
            None,
            &SyncSpec::default(),
            Some(&legacy_cursors),
            Some(src_hostname),
        )
        .expect("legacy destination must retain timestamp-path compatibility");
        assert_eq!(
            legacy_dest.0.get_event_count(DEST_ID, None, None).unwrap(),
            events.len() as i64
        );
        assert!(legacy_cursors
            .get_key_value(&cursor_key(src_hostname, bucket_id))
            .is_err());
        legacy_dest.0.close();
        legacy_cursors.close();

        cursor_ds.close();
        ds_src.close();
        ds_dest.0.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    #[test]
    fn long_afk_heartbeat_extension_reaches_destination() {
        let source = Datastore::new_in_memory(false);
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        let bucket_id = "aw-watcher-afk";
        let device = "afk-device";
        let dest_id = format!("{bucket_id}-synced-from-{device}");
        source
            .create_bucket(&make_bucket(bucket_id, device))
            .unwrap();
        let start = Utc::now() - Duration::days(10);
        let event = make_event_full(start, 0, 10 * 86400, serde_json::json!({"status": "afk"}));
        source.insert_events(bucket_id, &[event]).unwrap();
        source.force_commit().unwrap();
        let spec = SyncSpec::default();
        let pull = || {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &spec,
                Some(&cursors),
                Some(device),
            )
            .unwrap()
        };
        pull();
        let before = source.get_events(bucket_id, None, None, None).unwrap()[0].id;
        let heartbeat =
            make_event_full(start, 10 * 86400, 60, serde_json::json!({"status": "afk"}));
        source.heartbeat(bucket_id, heartbeat, 120.0).unwrap();
        source.force_commit().unwrap();
        let updated = source.get_events(bucket_id, None, None, None).unwrap();
        assert_eq!(updated[0].id, before, "heartbeat must update in place");
        assert_eq!(updated[0].duration, Duration::seconds(10 * 86400 + 60));
        pull();
        let copied = dest.get_events(&dest_id, None, None, None).unwrap();
        assert_eq!(
            copied.len(),
            1,
            "dest must keep a single AFK row: {copied:?}"
        );
        assert_eq!(
            copied[0].duration,
            Duration::seconds(10 * 86400 + 60),
            "heartbeat extension past lookback_start must reach dest"
        );
        source.close();
        dest.close();
        cursors.close();
    }

    #[test]
    fn restored_source_is_not_treated_as_upgrade_bootstrap() {
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        let bucket_id = "aw-watcher-test";
        let device = "restore-device";
        let dest_id = format!("{bucket_id}-synced-from-{device}");
        let spec = SyncSpec::default();

        let src_old = Datastore::new_in_memory(false);
        src_old
            .create_bucket(&make_bucket(bucket_id, device))
            .unwrap();
        let recent: Vec<Event> = (0..20).map(|i| make_event(100 + i * 10)).collect();
        src_old.insert_events(bucket_id, &recent).unwrap();
        src_old.force_commit().unwrap();
        sync_datastores_with_cursor(
            &src_old,
            &dest,
            false,
            None,
            &spec,
            Some(&cursors),
            Some(device),
        )
        .unwrap();
        assert_eq!(dest.get_event_count(&dest_id, None, None).unwrap(), 20);
        src_old.close();

        let src_restored = Datastore::new_in_memory(false);
        src_restored
            .create_bucket(&make_bucket(bucket_id, device))
            .unwrap();
        let ancient_base = Utc::now() - Duration::days(20);
        let restored: Vec<Event> = (0..10)
            .map(|i| {
                make_event_full(
                    ancient_base,
                    i * 60,
                    1,
                    serde_json::json!({"seq": format!("old-{i}")}),
                )
            })
            .collect();
        src_restored.insert_events(bucket_id, &restored).unwrap();
        src_restored.force_commit().unwrap();
        sync_datastores_with_cursor(
            &src_restored,
            &dest,
            false,
            None,
            &spec,
            Some(&cursors),
            Some(device),
        )
        .unwrap();
        let dest_events = dest.get_events(&dest_id, None, None, None).unwrap();
        let restored_copied = dest_events
            .iter()
            .filter(|e| {
                e.data
                    .get("seq")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.starts_with("old-"))
            })
            .count();
        assert_eq!(
            restored_copied, 10,
            "restored historical source rows must be copied, not skipped by upgrade bootstrap: {dest_events:?}"
        );
        src_restored.close();
        dest.close();
        cursors.close();
    }

    /// A timestamp-path sync (no rowid cursor) must replace an event whose
    /// BOTH duration AND data changed, not leave the old data in the head
    /// portion. Regression for the `use_unclipped_source=true` behavior where
    /// the unclipped source identity (timestamp, 60s) differed from the dest
    /// identity (timestamp, 5s), causing reconcile to skip the replacement and
    /// leaving the stale data in the head (ActivityWatch/aw-server-rust#789).
    #[test]
    fn timestamp_path_replaces_event_with_changed_duration_and_data() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        let ts = Utc::now() - Duration::seconds(3600);
        let initial = vec![make_event_full(
            ts,
            0,
            5,
            serde_json::json!({"stage": "orig"}),
        )];
        ds_src.insert_events(bucket_id, &initial).unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        // Timestamp path: no cursor_ds
        let pull = || {
            sync_datastores_with_cursor(
                &ds_src,
                &ds_dest,
                false,
                None,
                &spec,
                None,
                Some(src_hostname),
            )
            .expect("pull must succeed")
        };
        pull();

        // Replace with an event that has a LONGER duration AND different data.
        let original = ds_src
            .get_events(bucket_id, None, None, None)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        ds_src
            .delete_events_by_id(bucket_id, vec![original.id.unwrap()])
            .unwrap();
        ds_src
            .insert_events(
                bucket_id,
                &[make_event_full(
                    ts,
                    0,
                    60,
                    serde_json::json!({"stage": "edited"}),
                )],
            )
            .unwrap();
        ds_src.force_commit().unwrap();

        pull();

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        // The stale head (old data) must be gone; new data must be present.
        // The timestamp path may split the 60s event into a head + tail, so
        // dest.len() may be 2 — but no event with old data may survive.
        assert!(
            !dest.iter().any(|e| e.data["stage"] == "orig"),
            "stale event with old data must not survive: {dest:?}"
        );
        assert!(
            dest.iter().any(|e| e.data["stage"] == "edited"),
            "event with new data must be present: {dest:?}"
        );
        assert!(dest.len() <= 2, "no extra duplicates expected: {dest:?}");

        ds_src.close();
        ds_dest.close();
    }

    /// Replaying from zero must still replace a stale pre-upgrade edit.
    #[test]
    fn upgrade_replaces_event_with_changed_duration_and_data() {
        let ds_src = Datastore::new_in_memory(false);
        let ds_dest = Datastore::new_in_memory(false);

        let cursor_root = std::env::temp_dir().join(format!(
            "aw-sync-cursor-bootstrap-edit-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&cursor_root).unwrap();
        let cursor_ds =
            open_or_create_cursor_ds(&cursor_root.join("cursors.db")).expect("cursor_ds must open");

        let src_hostname = "test-device";
        let bucket_id = "aw-watcher-test";
        let dest_bucket_id = format!("{}-synced-from-{}", bucket_id, src_hostname);
        ds_src
            .create_bucket(&make_bucket(bucket_id, src_hostname))
            .unwrap();

        let ts = Utc::now() - Duration::seconds(3600);
        ds_src
            .insert_events(
                bucket_id,
                &[make_event_full(
                    ts,
                    0,
                    5,
                    serde_json::json!({"stage": "orig"}),
                )],
            )
            .unwrap();
        ds_src.force_commit().unwrap();

        let spec = SyncSpec::default();
        // Pre-upgrade: timestamp path copies the original event.
        sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &spec,
            None,
            Some(src_hostname),
        )
        .expect("pre-upgrade pull must succeed");

        let original = ds_src
            .get_events(bucket_id, None, None, None)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        ds_src
            .delete_events_by_id(bucket_id, vec![original.id.unwrap()])
            .unwrap();
        ds_src
            .insert_events(
                bucket_id,
                &[make_event_full(
                    ts,
                    0,
                    60,
                    serde_json::json!({"stage": "edited"}),
                )],
            )
            .unwrap();
        ds_src.force_commit().unwrap();

        // Upgrade bootstrap: dest has events, cursor_ds is present, no stored
        // rowid. This is the production first-pull-after-upgrade path.
        sync_datastores_with_cursor(
            &ds_src,
            &ds_dest,
            false,
            None,
            &spec,
            Some(&cursor_ds),
            Some(src_hostname),
        )
        .expect("bootstrap pull must succeed");

        let dest = ds_dest
            .get_events(&dest_bucket_id, None, None, None)
            .unwrap();
        assert!(
            !dest.iter().any(|e| e.data["stage"] == "orig"),
            "stale event with old data must not survive upgrade replay: {dest:?}"
        );
        assert!(
            dest.iter().any(|e| e.data["stage"] == "edited"),
            "event with new data must be present after bootstrap: {dest:?}"
        );

        cursor_ds.close();
        ds_src.close();
        ds_dest.close();
        let _ = fs::remove_dir_all(&cursor_root);
    }

    #[test]
    fn cursor_store_unifies_root_aliases() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("Sync");
        fs::create_dir(&root).unwrap();
        let expected = cursor_store_path(&root).unwrap();
        assert_eq!(cursor_store_path(&root.join("")).unwrap(), expected);
        assert_eq!(cursor_store_path(&root.join("../Sync")).unwrap(), expected);
        #[cfg(unix)]
        {
            let link = parent.path().join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            assert_eq!(cursor_store_path(&link).unwrap(), expected);
        }
    }

    #[test]
    fn reconcile_removes_only_surplus_exact_duplicates() {
        let source = Datastore::new_in_memory(false);
        let dest = Datastore::new_in_memory(false);
        let bucket = make_bucket("duplicates", "peer");
        source.create_bucket(&bucket).unwrap();
        dest.create_bucket(&bucket).unwrap();
        let row = make_event(1);
        let mut sibling = row.clone();
        sibling
            .data
            .insert("seq".to_string(), serde_json::json!(42));
        let original = [row.clone(), sibling];
        source.insert_events(&bucket.id, &original).unwrap();
        dest.insert_events(&bucket.id, &original).unwrap();
        let resume = row.timestamp + Duration::seconds(2);
        for use_rowid in [false, true] {
            dest.insert_events(&bucket.id, std::slice::from_ref(&row))
                .unwrap();
            let (_, delta) = reconcile_updated_events(
                &source,
                &dest,
                &bucket,
                &bucket,
                Some(resume),
                use_rowid,
                None,
            )
            .unwrap();
            assert_eq!(delta, -1);
            let rows = dest.get_events(&bucket.id, None, None, None).unwrap();
            assert_eq!(rows.len(), 2);
            for event in &original {
                assert!(rows.iter().any(|e| e.data == event.data));
            }
        }
        source.close();
        dest.close();
    }

    /// Exercise the production directory resolver, not just the path builder.
    /// Read the environment without changing it so parallel tests remain safe.
    #[test]
    fn production_cursor_store_uses_local_state_dir() {
        let root = tempfile::tempdir().unwrap();
        let expected_dir = std::env::var("AW_SYNC_CURSORS_DIR")
            .ok()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| aw_server::dirs::data_dir_path().unwrap().join("aw-sync"));
        let path = cursor_store_path(root.path()).unwrap();
        assert_eq!(path.parent(), Some(expected_dir.as_path()));
        assert!(!path.starts_with(root.path()));
    }

    /// The path builder must preserve its explicitly supplied local directory
    /// and root-scoped filename; production directory selection is tested above.
    #[test]
    fn cursor_store_path_builder_preserves_local_directory() {
        let local_state = std::env::temp_dir().join(format!(
            "aw-sync-local-state-{}",
            crate::util::unique_test_suffix(),
        ));
        let sync_root = std::env::temp_dir().join(format!(
            "aw-sync-shared-root-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&sync_root).unwrap();

        let path = cursor_store_path_in(&local_state, &sync_root);

        assert!(
            path.starts_with(&local_state),
            "cursor store must live in the local state dir; got {}",
            path.display()
        );
        assert!(
            !path.starts_with(&sync_root),
            "cursor store must not live in the shared sync root; got {}",
            path.display()
        );
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(format!("cursors-{}.db", sync_root_tag(&sync_root)).as_str()),
            "the filename carries the root tag"
        );

        let _ = fs::remove_dir_all(&sync_root);
    }

    /// #789: two configured sync roots must not share one peer's progress, and
    /// the same root must always resolve the same file.
    #[test]
    fn cursor_store_is_root_scoped() {
        let dir = std::env::temp_dir().join(format!(
            "aw-sync-root-scope-{}",
            crate::util::unique_test_suffix(),
        ));
        let root_a = Path::new("/srv/a/Sync");
        let root_b = Path::new("/srv/b/Sync");

        let a1 = cursor_store_path_in(&dir, root_a);
        let a2 = cursor_store_path_in(&dir, root_a);
        let b1 = cursor_store_path_in(&dir, root_b);

        assert_eq!(a1, a2, "same sync root must resolve the same store");
        assert_ne!(a1, b1, "different sync roots must not share a cursor store");
    }

    /// #789: no per-device subdirectory. `cursor_key` already carries the
    /// source device id, so the local device id must not select a directory.
    #[test]
    fn cursor_store_has_no_per_device_subdirectory() {
        let dir = std::env::temp_dir().join(format!(
            "aw-sync-single-file-{}",
            crate::util::unique_test_suffix(),
        ));
        let root = Path::new("/srv/Sync");

        let path = cursor_store_path_in(&dir, root);

        assert_eq!(
            path.parent(),
            Some(dir.as_path()),
            "the store must sit directly in the state dir, with no per-device nesting"
        );
        assert!(
            !path.to_string_lossy().contains(".cursors"),
            "the old `.cursors/<device>/` layout must be gone; got {}",
            path.display()
        );
    }

    /// The tag must be stable across processes: an unstable hash would reset
    /// every user's cursors on upgrade. Pin one value.
    #[test]
    fn sync_root_tag_is_stable() {
        assert_eq!(sync_root_tag(Path::new("/srv/Sync")), "7b03cc74817fff4f");
        assert_eq!(sync_root_tag(Path::new("/srv/a/Sync")), "075e95dff4e52683");
    }
}

#[cfg(test)]
mod cursor_conformance;

#[cfg(test)]
mod push_hostname_tests {
    use super::*;

    /// A hostname with no ASCII letter or digit sanitizes to "unknown", which
    /// every peer refuses, so push must substitute the device ID for it as it
    /// does for a literal "unknown" (ActivityWatch/aw-server-rust#875 item 6).
    #[test]
    fn hostname_that_sanitizes_to_unknown_survives_push_then_pull() {
        for hostname in ["компьютер", "我的电脑", " * ", "Unknown"] {
            let device_a = Datastore::new_in_memory(false);
            let staging = Datastore::new_in_memory(false);
            let device_b = Datastore::new_in_memory(false);
            let bucket: Bucket = serde_json::from_value(serde_json::json!({
                "id": "bucket-0",
                "type": "test",
                "hostname": hostname,
                "client": "test"
            }))
            .unwrap();
            device_a.create_bucket(&bucket).unwrap();
            let event: Event = serde_json::from_value(serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z",
                "duration": 1,
                "data": {}
            }))
            .unwrap();
            device_a.insert_events("bucket-0", &[event]).unwrap();
            device_a.force_commit().unwrap();

            let spec = SyncSpec::default();
            sync_datastores(&device_a, &staging, true, Some("device-a"), &spec).unwrap();
            sync_datastores(&staging, &device_b, false, None, &spec).unwrap();

            assert_eq!(
                device_b
                    .get_event_count("bucket-0-synced-from-device-a", None, None)
                    .unwrap(),
                1,
                "hostname {hostname:?} did not reach the peer"
            );
        }
    }
}
