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
use crate::checkpoint::{self, Checkpoint, CheckpointedDestination};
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
    let ds_localremote =
        match maybe_setup_local_remote(sync_spec.path.as_path(), device_id, mode, &mut report) {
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

    let remotes: Vec<(&RemoteDb, &dyn AccessMethod)> = ds_remotes
        .iter()
        .map(|(db, ds)| (db, ds as &dyn AccessMethod))
        .collect();
    let peers = pulling.then_some(match open_err {
        Some(e) => Err(e),
        None => Ok(remotes.as_slice()),
    });
    let staging = ds_localremote.as_ref().map(|ds| ds as &dyn AccessMethod);
    if let Err(e) = pull_then_push(peers, client, staging, device_id, sync_spec, &mut report) {
        close_opened_datastores(&ds_remotes, &ds_localremote);
        set_aside_after_push(&sync_spec.path.join(device_id), &mut report);
        report.finish();
        crate::report::persist_last_report_warn(&report);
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

    set_aside_after_push(&sync_spec.path.join(device_id), &mut report);
    report.finish();
    Ok(report)
}

/// Look for damage that opening the own file didn't show, once a push failed or
/// left out a bucket. The next pass writes a new file.
fn set_aside_after_push(own_dir: &Path, report: &mut SyncReport) {
    if report.push_incomplete() {
        report.capture_warnings(crate::staging::set_aside_damaged(own_dir, true));
    }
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
) -> Result<(), String> {
    let mut pull_err = None;
    if let Some(peers) = peers {
        info!("Pulling...");
        let pulled =
            peers.and_then(|remotes| pull_from_remotes(remotes, local, sync_spec, report, true));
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
    report: &mut SyncReport,
) -> Result<Option<Datastore>, Box<dyn Error>> {
    if mode == SyncMode::Push || mode == SyncMode::Both {
        report.capture_warnings(crate::staging::set_aside_damaged(
            &path.join(device_id),
            false,
        ));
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
) -> Result<(), String> {
    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut last_err: Option<String> = None;
    for (db, ds_from) in remotes {
        attempted += 1;
        match sync_from_peer(*ds_from, dest, &db.device_id, sync_spec) {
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
    // Imported buckets retain the source's created timestamp. A distinct local
    // generation invalidates an old retry cursor after delete-and-repull.
    bucket_new.data.insert(
        checkpoint::INSTANCE_KEY.into(),
        serde_json::json!(uuid::Uuid::new_v4().to_string()),
    );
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
    sync_buckets(ds_from, ds_to, is_push, src_did, None, sync_spec)
}

/// Pulls the buckets of the peer with device ID `peer_did` into `ds_to`.
///
/// Like `sync_datastores` on pull, but the destination buckets are stamped with `peer_did`, so
/// two devices whose names sanitize to the same string get a bucket each instead of one shared
/// bucket (ActivityWatch/aw-server-rust#875 item 17).
pub fn sync_from_peer(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    peer_did: &str,
    sync_spec: &SyncSpec,
) -> Result<Vec<BucketReport>, String> {
    sync_buckets(ds_from, ds_to, false, None, Some(peer_did), sync_spec)
}

fn sync_buckets(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    is_push: bool,
    src_did: Option<&str>,
    origin_did: Option<&str>,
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
        match sync_one(ds_from, ds_to, bucket_from, bucket_to, sync_spec) {
            Ok(synced) => {
                succeeded += 1;
                buckets.push(synced);
            }
            Err(e) => {
                warn!(
                    " ! Skipping sync for bucket '{bucket_id}': {e}. \
                     Destination may already contain a partial write; next pass uses the saved resume checkpoint"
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

#[derive(Default)]
struct Reconciliation {
    source_ids: HashSet<i64>,
    tail_reconciled: bool,
    tail_replacements: Vec<Event>,
    tail_stale: Vec<i64>,
    deleted_rows: usize,
}

/// A comparison cohort, not a write-time timestamp conversion. Python floors
/// input starts to milliseconds; native destinations retain the original starts.
fn start_cohort(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(timestamp.timestamp_millis()).unwrap()
}

/// A destination that floors starts (Python) stores a source row with its start cut to the
/// millisecond. That is the same row: rewriting it would only be floored again, on every pass.
fn same_row_as_stored(src: &Event, dst: &Event) -> bool {
    dst == src
        || (dst.timestamp == start_cohort(src.timestamp)
            && dst.duration == src.duration
            && dst.data == src.data)
}

/// Position of the destination row that is `src`, preferring one that is exactly equal.
fn position_of_stored(dsts: &[Event], src: &Event) -> Option<usize> {
    dsts.iter()
        .position(|dst| dst == src)
        .or_else(|| dsts.iter().position(|dst| same_row_as_stored(src, dst)))
}

/// Recognize a retained tail from an intentional partial first import.
fn is_partial_import(src: &Event, dst: &Event) -> bool {
    // Python may floor the original cut and round its retained duration.
    let cut = src.timestamp + src.duration - dst.duration;
    dst.timestamp > src.timestamp
        && (dst.timestamp == cut
            || dst.timestamp == start_cohort(cut)
            || dst.timestamp == start_cohort(cut - Duration::microseconds(1))
            || dst.timestamp == start_cohort(cut + Duration::microseconds(1)))
        && dst.data == src.data
}

enum ReconcileMode {
    EditWindow(Option<DateTime<Utc>>),
    RetryPage,
}

/// Reconcile complete rows in the bounded edit window, including live timestamp
/// ties. A clipped row is not an event identity: Python rounds query bounds to
/// milliseconds and can return a different duration from the Rust source.
///
/// Match exact rows first, one for one, then changed rows at the same start.
/// Compare millisecond cohorts without rounding write timestamps. Match exact
/// original rows first, then prefer equal payloads and durations for other edits.
/// Updates use the destination's own ID; source IDs are only returned to
/// suppress their fragments in the incremental fetch.
/// Surplus rows with different durations are left for explicit historical
/// cleanup, rather than guessing that every same-start row is a duplicate.
fn reconcile_updated_events(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: &Bucket,
    bucket_to: &Bucket,
    window_start: Option<DateTime<Utc>>,
    reconcile_through: Option<DateTime<Utc>>,
    mode: ReconcileMode,
) -> Result<Reconciliation, String> {
    let (newest_timestamp, insert_missing) = match mode {
        ReconcileMode::EditWindow(newest) => (newest, true),
        ReconcileMode::RetryPage => (None, false),
    };
    let mut reconciled = Reconciliation::default();
    let Some(resume) = reconcile_through else {
        return Ok(reconciled);
    };
    let lookback_start = window_start.map(start_cohort);
    // Include the entire resume millisecond, even when the destination's latest
    // row is a point floored to its beginning. Source siblings can start later.
    let cohort_end = start_cohort(resume) + Duration::milliseconds(1);

    // Keep the bounded selection (no post-cursor backlog), but recover full
    // boundary rows. This also preserves events straddling the lookback start.
    let mut source_events = ds_from.get_events_unclipped(
        bucket_from.id.as_str(),
        lookback_start,
        Some(cohort_end),
        None,
    )?;
    let mut dest_events = ds_to.get_events_unclipped(
        bucket_to.id.as_str(),
        lookback_start,
        Some(cohort_end),
        None,
    )?;

    // A duration edit can move a row across the lookback boundary while its
    // original (or a legitimate short sibling) remains outside the query.
    // Complete both sides of those timestamp groups before matching any row.
    let boundary_starts: HashSet<_> = source_events
        .iter()
        .chain(&dest_events)
        .filter(|event| lookback_start.is_some_and(|start| event.timestamp < start))
        .map(|event| start_cohort(event.timestamp))
        .collect();
    for timestamp in boundary_starts {
        for (access, bucket, events) in [
            (ds_from, bucket_from, &mut source_events),
            (ds_to, bucket_to, &mut dest_events),
        ] {
            let group = access.get_events_unclipped(
                bucket.id.as_str(),
                Some(timestamp),
                Some(timestamp + Duration::milliseconds(1)),
                None,
            )?;
            events.retain(|event| start_cohort(event.timestamp) != timestamp);
            events.extend(
                group
                    .into_iter()
                    .filter(|event| start_cohort(event.timestamp) == timestamp),
            );
        }
    }

    let mut dest_by_start: HashMap<DateTime<Utc>, Vec<Event>> = HashMap::new();
    for event in dest_events {
        dest_by_start
            .entry(start_cohort(event.timestamp))
            .or_default()
            .push(event);
    }
    let mut src_by_start: HashMap<DateTime<Utc>, Vec<Event>> = HashMap::new();
    for src in source_events {
        // A rounded HTTP end bound can also select rows beyond the cursor.
        if start_cohort(src.timestamp) <= start_cohort(resume) {
            src_by_start
                .entry(start_cohort(src.timestamp))
                .or_default()
                .push(src);
        }
    }

    // Restore rows swallowed by older heartbeat coalescing before shrinking
    // their containing row. The persisted cursor protects a failed restoration;
    // retry-page matching must leave missing initial-import rows to clipping.
    if insert_missing {
        // Per-payload prefix maxima answer containment without a full-window
        // scan for every missing start, including large delayed backlogs.
        let mut coverage: HashMap<_, Vec<_>> = HashMap::new();
        for dst in dest_by_start.values().flatten() {
            if src_by_start
                .get(&start_cohort(dst.timestamp))
                .is_some_and(|anchors| anchors.iter().any(|anchor| anchor.duration < dst.duration))
            {
                coverage
                    .entry(dst.data.clone())
                    .or_default()
                    .push((dst.timestamp, dst.timestamp + dst.duration));
            }
        }
        for spans in coverage.values_mut() {
            spans.sort_unstable_by_key(|(start, _)| *start);
            let mut end = None;
            for (_, until) in spans {
                *until = end.map_or(*until, |previous: DateTime<Utc>| previous.max(*until));
                end = Some(*until);
            }
        }
        let coalesced: Vec<Event> = src_by_start
            .iter()
            .filter(|(timestamp, _)| !dest_by_start.contains_key(timestamp))
            .flat_map(|(_, rows)| rows)
            .filter(|src| {
                coverage.get(&src.data).is_some_and(|spans| {
                    let index = spans.partition_point(|(start, _)| *start < src.timestamp);
                    index > 0 && spans[index - 1].1 >= src.timestamp + src.duration
                })
            })
            .cloned()
            .collect();
        for mut src in coalesced {
            reconciled.source_ids.insert(
                src.id
                    .ok_or("Cannot reconcile a source event without an ID")?,
            );
            src_by_start
                .get_mut(&start_cohort(src.timestamp))
                .unwrap()
                .retain(|event| event.id != src.id);
            src.id = None;
            ds_to.insert_events(bucket_to.id.as_str(), vec![src])?;
        }
    }

    // Reserve exact rows globally, then partial imports, before any cohort can
    // reuse a destination ID for a newly arrived row at an old import cut.
    let mut source_groups: Vec<_> = src_by_start.into_iter().collect();
    // Retain full source evidence before exact/partial reservations consume it.
    // Interrupted insert-before-delete edits can leave a stale same-duration
    // title beside an exact current row.
    let mut durations_by_start: HashMap<_, HashSet<Duration>> = source_groups
        .iter()
        .map(|(start, rows)| (*start, rows.iter().map(|row| row.duration).collect()))
        .collect();
    for (timestamp, srcs) in &mut source_groups {
        let Some(dsts) = dest_by_start.get_mut(timestamp) else {
            continue;
        };
        let mut remaining = Vec::new();
        for src in srcs.drain(..) {
            if let Some(idx) = position_of_stored(dsts, &src) {
                dsts.remove(idx);
                reconciled.source_ids.insert(
                    src.id
                        .ok_or("Cannot reconcile a source event without an ID")?,
                );
                reconciled.tail_reconciled |=
                    Some(*timestamp) == newest_timestamp.map(start_cohort);
            } else {
                remaining.push(src);
            }
        }
        *srcs = remaining;
    }
    // A rounded full sibling is stronger evidence than a possible import cut.
    // Protect it from cross-cohort partial matching; this is only reservation
    // priority, never permission to suppress a native precise-start update.
    let complete_candidates: HashSet<i64> = source_groups
        .iter()
        .flat_map(|(timestamp, srcs)| {
            dest_by_start
                .get(timestamp)
                .into_iter()
                .flatten()
                .filter(|dst| {
                    srcs.iter().any(|src| {
                        dst.timestamp <= src.timestamp
                            && dst.data == src.data
                            && (dst.duration - src.duration).abs() <= Duration::microseconds(1)
                    })
                })
                .filter_map(|dst| dst.id)
        })
        .collect();
    // A partial retains the source payload and end (within input flooring and
    // microsecond duration rounding). Index that evidence instead of scanning
    // the whole seven-day destination window for every rounded source row.
    let mut partial_by_data: HashMap<_, HashMap<_, Vec<_>>> = HashMap::new();
    for (timestamp, dsts) in &dest_by_start {
        for dst in dsts {
            if let Some(id) = dst.id.filter(|id| !complete_candidates.contains(id)) {
                partial_by_data
                    .entry(dst.data.clone())
                    .or_default()
                    .entry((dst.timestamp + dst.duration).timestamp_millis())
                    .or_default()
                    .push((*timestamp, id));
            }
        }
    }
    for (_, srcs) in &mut source_groups {
        let mut remaining = Vec::new();
        for src in srcs.drain(..) {
            let source_end = (src.timestamp + src.duration).timestamp_millis();
            let partial = partial_by_data.get_mut(&src.data).and_then(|by_end| {
                // is_partial_import accepts floor(cut +/- 1us): a retained end
                // can lie two milliseconds below or one above its source cohort.
                (-2..=1).find_map(|offset| {
                    let candidates = by_end.get_mut(&(source_end + offset))?;
                    let (candidate, timestamp, idx) = candidates.iter().enumerate().find_map(
                        |(candidate, (timestamp, id))| {
                            let idx = dest_by_start.get(timestamp)?.iter().position(|dst| {
                                dst.id == Some(*id) && is_partial_import(&src, dst)
                            })?;
                            Some((candidate, *timestamp, idx))
                        },
                    )?;
                    candidates.swap_remove(candidate);
                    Some((timestamp, idx))
                })
            });
            if let Some((timestamp, idx)) = partial {
                dest_by_start.get_mut(&timestamp).unwrap().swap_remove(idx);
                reconciled.source_ids.insert(
                    src.id
                        .ok_or("Cannot reconcile a source event without an ID")?,
                );
                reconciled.tail_reconciled |= Some(timestamp) == newest_timestamp.map(start_cohort);
            } else {
                remaining.push(src);
            }
        }
        *srcs = remaining;
    }

    let mut unmatched_starts = Vec::new();
    for (timestamp, srcs) in source_groups {
        let Some(mut dsts) = dest_by_start.remove(&timestamp) else {
            unmatched_starts.extend(srcs);
            continue;
        };
        let is_tail = Some(timestamp) == newest_timestamp.map(start_cohort);
        reconciled.tail_reconciled |= is_tail;
        let source_durations = durations_by_start.remove(&timestamp).unwrap_or_default();
        let mut unmatched = Vec::new();
        for src in srcs {
            let id = src
                .id
                .ok_or("Cannot reconcile a source event without an ID")?;
            reconciled.source_ids.insert(id);
            if let Some(idx) = position_of_stored(&dsts, &src) {
                dsts.remove(idx);
            } else {
                unmatched.push(src);
            }
        }
        // Other non-exact matches are rewritten with the original source
        // timestamp. A floored destination may be Python, but it may also be a
        // native row whose start was edited: never infer a storage capability.
        // A row whose only difference is that floor counted as equal above.
        let mut replacements = Vec::new();
        let mut title_edits = Vec::new();
        // Match payloads across the whole group before title edits: A/10, B/20
        // growing to A/20, B/30 must not mistake A/20 for an edit of B/20.
        // Duration can also shrink (including Python's microsecond round-trip).
        unmatched.sort_by_key(|src| src.duration);
        for mut src in unmatched {
            let same_data = dsts
                .iter()
                .enumerate()
                .filter(|(_, dst)| dst.data == src.data)
                .min_by_key(|(_, dst)| (dst.duration - src.duration).abs())
                .map(|(idx, _)| idx);
            if let Some(idx) = same_data {
                src.id = Some(
                    dsts.remove(idx)
                        .id
                        .ok_or("Cannot update a destination event without an ID")?,
                );
                replacements.push(src);
            } else {
                title_edits.push(src);
            }
        }
        let mut other_edits = Vec::new();
        for mut src in title_edits {
            if let Some(idx) = dsts.iter().position(|dst| dst.duration == src.duration) {
                src.id = Some(
                    dsts.remove(idx)
                        .id
                        .ok_or("Cannot update a destination event without an ID")?,
                );
                replacements.push(src);
            } else {
                other_edits.push(src);
            }
        }
        for mut src in other_edits {
            if dsts.is_empty() && !insert_missing {
                // Recovery only matches rows already written. Let incremental
                // copying insert missing occurrences with its original clipping
                // (especially an intentional first-import start within a ms).
                reconciled.source_ids.remove(&src.id.unwrap());
                continue;
            }
            // Both title and duration may change together. Replace one existing
            // row per source row; additional source siblings get fresh IDs.
            src.id = match dsts.pop() {
                Some(dst) => Some(
                    dst.id
                        .ok_or("Cannot update a destination event without an ID")?,
                ),
                None => None,
            };
            replacements.push(src);
        }
        // Preserve the existing interrupted-title-edit cleanup, but do not
        // delete different-duration rows that may be historical corruption.
        let stale: Vec<i64> = dsts
            .into_iter()
            .filter(|dst| source_durations.contains(&dst.duration))
            .filter_map(|dst| dst.id)
            .collect();
        if is_tail {
            // Advancing the tail now would move the next pass's resume cursor
            // past arrivals we have not read yet if the incremental copy fails.
            // Their fragments are still skipped; apply full tail rows only
            // after the incremental copy succeeds.
            reconciled.tail_replacements = replacements;
            reconciled.tail_stale = stale;
        } else {
            if !replacements.is_empty() {
                ds_to.insert_events(bucket_to.id.as_str(), replacements)?;
                info!("   ~ Reconciled edited event at {:?}", timestamp);
            }
            if !stale.is_empty() {
                let deleted = stale.len();
                ds_to.delete_events_by_id(bucket_to.id.as_str(), stale)?;
                reconciled.deleted_rows += deleted;
            }
        }
    }
    // A first pull with SyncSpec.start can intentionally store only the tail
    // of a source row. Its start differs, but its inferred cut and payload match.
    // Use only destination rows left after same-start reconciliation, and
    // consume matches once so genuine same-end/data siblings are preserved.
    let mut partials: Vec<Event> = dest_by_start.into_values().flatten().collect();
    for src in unmatched_starts {
        if let Some(idx) = partials.iter().position(|dst| is_partial_import(&src, dst)) {
            partials.swap_remove(idx);
            reconciled.source_ids.insert(
                src.id
                    .ok_or("Cannot reconcile a source event without an ID")?,
            );
        } else if insert_missing
            && newest_timestamp.is_some()
            && src.timestamp < resume
            && src.timestamp + src.duration >= resume
        {
            // A new overlapping boundary row has no intentional stored cut.
            // Copy its full source form after incremental fetch, rather than a
            // clipped fragment that future pulls would mistake for an import.
            reconciled.source_ids.insert(
                src.id
                    .ok_or("Cannot reconcile a source event without an ID")?,
            );
            let mut complete = src;
            complete.id = None;
            reconciled.tail_replacements.push(complete);
        }
    }
    Ok(reconciled)
}

/// Re-reading a failed pass can revisit pages already committed on the
/// destination. Match only this page's interval (plus complete boundary cohorts),
/// not the entire checkpoint-to-newest history, so first-import retries remain
/// paged too. The persisted cursor protects unread arrivals while these edits run.
fn reconcile_retry_page(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: &Bucket,
    bucket_to: &Bucket,
    chunk: &mut Vec<Event>,
) -> Result<usize, String> {
    // Python/Peewee computes event ends in SQL floating point. A point at
    // exactly the lower bound can compare just below it; select from the
    // preceding millisecond so it is included in this complete cohort read.
    let start = chunk
        .iter()
        .map(|event| start_cohort(event.timestamp) - Duration::milliseconds(1))
        .min();
    let end = chunk.iter().map(|event| event.timestamp).max();
    let page = reconcile_updated_events(
        ds_from,
        ds_to,
        bucket_from,
        bucket_to,
        start,
        end,
        ReconcileMode::RetryPage,
    )?;
    chunk.retain(|event| !event.id.is_some_and(|id| page.source_ids.contains(&id)));
    Ok(page.deleted_rows)
}

/// One page of the source's events: those that start before the bound it was fetched with, down to
/// and including `older_before`, the bound of the next older page.
///
/// The bounds are whole milliseconds, for two reasons. Python doesn't round them in a query. And it
/// stores all events of a millisecond with the same start, so they can only be counted together
/// when a retry looks for what is there already: a page must not end between them.
struct Page {
    /// Oldest first, with the source's IDs
    events: Vec<Event>,
    /// `None` if there's nothing older left
    older_before: Option<DateTime<Utc>>,
    /// The events are not cut off at the bound
    whole: bool,
}

/// Fetches the newest page of events that start before `before`.
fn fetch_page(
    ds_from: &dyn AccessMethod,
    bucket_id: &str,
    resume: Option<DateTime<Utc>>,
    before: Option<DateTime<Utc>>,
) -> Result<Page, String> {
    let millisecond = Duration::milliseconds(1);
    // The `end` of a query is inclusive
    let is_before = |e: &Event| before.is_none_or(|before| e.timestamp < before);
    let mut events = ds_from.get_events(bucket_id, resume, before, Some(BATCH_SIZE as u64))?;
    // Oldest first. This also preserves consistent ID assignment across source and
    // destination, which the sync tests rely on.
    events.reverse();
    let (oldest, newest) = match (events.first(), events.last()) {
        (Some(oldest), Some(newest)) if events.len() >= BATCH_SIZE => {
            (start_cohort(oldest.timestamp), newest.timestamp)
        }
        _ => {
            events.retain(is_before);
            return Ok(Page {
                events,
                older_before: None,
                whole: false,
            });
        }
    };
    // There can be more events in the oldest millisecond than fit in this page, so leave all of
    // them to the next older one.
    let from = oldest + millisecond;
    if from <= newest && before.is_none_or(|before| from < before) {
        events.retain(|e| e.timestamp >= from && is_before(e));
        return Ok(Page {
            events,
            older_before: Some(from),
            whole: false,
        });
    }

    // More events than fit in a page start in one millisecond, so fetch it completely. Take the one
    // before it along: a query that ends where this one starts would find the same events again.
    // Nothing is between that millisecond and `before`, which can be far later.
    let before = before.map_or(from, |before| before.min(from));
    let from = before - millisecond * 2;
    let mut events = ds_from.get_events_unclipped(
        bucket_id,
        Some(from),
        Some(before - Duration::nanoseconds(1)),
        None,
    )?;
    events.reverse();
    events.retain_mut(|event| {
        if let Some(start) = resume {
            if event.timestamp + event.duration < start {
                return false;
            }
            if event.timestamp < start {
                event.duration -= start - event.timestamp;
                event.timestamp = start;
            }
        }
        event.timestamp >= from && event.timestamp < before
    });
    Ok(Page {
        events,
        older_before: Some(from).filter(|from| resume.is_none_or(|start| start < *from)),
        whole: true,
    })
}

/// A page that `sync_one` found on its way back and fetches again when it is its turn.
struct PlannedPage {
    before: DateTime<Utc>,
    older_before: Option<DateTime<Utc>>,
}

/// Syncs a single bucket from one datastore to another
fn sync_one(
    ds_from: &dyn AccessMethod,
    ds_to: &dyn AccessMethod,
    bucket_from: Bucket,
    bucket_to: Bucket,
    sync_spec: &SyncSpec,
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
    let implicit_resume = most_recent_events.first().map(|e| e.timestamp + e.duration);
    let checkpoint_key = checkpoint::key(&bucket_to);
    let pending = Checkpoint::load(ds_to, &checkpoint_key, &bucket_from, &bucket_to)?;
    let recovering = pending.is_some();
    let state = pending.unwrap_or_else(|| {
        Checkpoint::new(
            &bucket_from,
            &bucket_to,
            implicit_resume.or(sync_spec.start),
            implicit_resume.is_none(),
        )
    });
    let resume_sync_at = state.resume;
    // Saves the cursor before the first write, including those of reconciliation: an older
    // duration edit may advance the implicit cursor just as an incremental insert does. A failed
    // pass keeps this cursor until all pages and deferred replacements are durable.
    let checkpointed = CheckpointedDestination::new(ds_to, checkpoint_key, &state, recovering)?;
    let ds_to: &dyn AccessMethod = &checkpointed;

    if let Some(resume_time) = resume_sync_at {
        info!("   + Resuming at {:?}", resume_time);
    } else {
        info!("   + Starting from beginning");
    }

    let reconciliation = if recovering && state.initial_import {
        // Every row in an interrupted first import is handled by its recovery
        // page. Reconciliation at the import cut must not insert missing source
        // siblings as full rows before that intentional cut.
        Reconciliation::default()
    } else {
        reconcile_updated_events(
            ds_from,
            ds_to,
            &bucket_from,
            &bucket_to,
            resume_sync_at.map(|start| start - EDIT_RECONCILE_LOOKBACK),
            resume_sync_at,
            ReconcileMode::EditWindow(newest_timestamp),
        )?
    };

    // Fetch events in bounded pages to avoid OOM on devices with limited RAM (e.g. Android).
    // get_events returns the newest events first, so the pages can only be found by walking
    // backwards from the newest event, using the `end` parameter.
    //
    // They must be *written* oldest first, though. The next pass resumes at the newest event in
    // `ds_to`, so whatever is there has to be complete up to that event. If the newest page were
    // written first and this pass stopped halfway (device switched off, server gone), or a peer
    // imported a copy of the file taken halfway, all the older events would never be fetched
    // again (ActivityWatch/aw-server-rust#875). The checkpoint covers the first case only: it
    // stays in `ds_to`'s settings, which a peer doesn't read.
    //
    // So walk back once and note where each page starts, then write from the oldest page to the
    // newest. The two pages at the ends are kept and only those in between are fetched again, so
    // peak memory stays O(BATCH_SIZE), not O(total events in the bucket). Only a run of events
    // in one millisecond that is longer than a page has to be loaded as a whole.
    let fetch = |before| fetch_page(ds_from, &bucket_from.id, resume_sync_at, before);
    let mut newest_page: Option<Page> = None;
    let mut pages_between: Vec<PlannedPage> = Vec::new(); // newest page first
    let mut oldest_page = fetch(None)?;
    let mut oldest_page_before: Option<DateTime<Utc>> = None;
    while let Some(before) = oldest_page.older_before {
        let newer = std::mem::replace(&mut oldest_page, fetch(Some(before))?);
        match oldest_page_before.replace(before) {
            None => newest_page = Some(newer),
            Some(newer_before) => pages_between.push(PlannedPage {
                before: newer_before,
                older_before: newer.older_before,
            }),
        }
    }

    let mut deleted_rows = reconciliation.deleted_rows;
    // Leaves only what is still missing in the destination.
    let mut prepare_page =
        |page: Page, before: Option<DateTime<Utc>>| -> Result<Vec<Event>, String> {
            let mut events = page.events;
            // These source IDs were already matched or copied as complete rows. Filtering by ID avoids
            // rounding fingerprints, or consuming a genuine point event that happens to share another
            // event's end and payload.
            events.retain(|e| {
                !e.id
                    .is_some_and(|id| reconciliation.source_ids.contains(&id))
            });
            // get_events cuts events off at the end of the query
            // (ActivityWatch/aw-server-rust#874). Get their duration back.
            if let Some(end) = before.filter(|_| !page.whole) {
                for event in &mut events {
                    if event.timestamp + event.duration >= end {
                        let id = event
                            .id
                            .ok_or("Cannot recover a clipped event without an ID")?;
                        let full = ds_from.get_event(&bucket_from.id, id)?;
                        event.duration = full.timestamp + full.duration - event.timestamp;
                    }
                }
            }
            if recovering && !events.is_empty() {
                deleted_rows +=
                    reconcile_retry_page(ds_from, ds_to, &bucket_from, &bucket_to, &mut events)?;
            }
            // Unset ID on events, as they are not globally unique
            events.iter_mut().for_each(|e| e.id = None);
            Ok(events)
        };
    let mut events_sent = 0usize;
    let mut write_events = |events: Vec<Event>| -> Result<(), String> {
        for batch in events.chunks(BATCH_SIZE) {
            events_sent += batch.len();
            print!("({}/…)\r", events_sent);
            ds_to.insert_events(bucket_to.id.as_str(), batch.to_vec())?;
        }
        Ok(())
    };

    // Use heartbeat() for the oldest event in the single-page case: the destination's last
    // event is the resume-boundary row, so heartbeat() can merge an adjacent new event into it
    // (delta=0.0 → exact adjacency). Longer syncs insert it as an event of its own.
    //
    // A reconciled tail already has its own source row accounted for. Every remaining row is
    // distinct; heartbeat would collapse a new same-payload point at the old cursor into that
    // tail. After a failed pass the destination can already hold a new occurrence. Heartbeat would
    // merge a missing identical sibling into it; recovery must preserve counted multiplicity.
    let use_heartbeat = newest_page.is_none()
        && !oldest_page.whole
        && !reconciliation.tail_reconciled
        && !recovering;
    let mut oldest_events = prepare_page(oldest_page, oldest_page_before)?;
    if use_heartbeat && !oldest_events.is_empty() {
        let oldest = oldest_events.remove(0);
        ds_to.heartbeat(bucket_to.id.as_str(), oldest, 0.0)?;
    }
    write_events(oldest_events)?;
    for planned in pages_between.iter().rev() {
        let page = fetch(Some(planned.before))?;
        // Events may have been added to the source since this page was planned (e.g. by an
        // importer), or deleted. If the page now begins later than it did, there is a gap before
        // it; if it begins earlier, it repeats what is written already. So stop here: that much
        // is complete, and the next pass continues from there.
        if page.older_before != planned.older_before {
            return Err(format!(
                "Bucket '{}' changed during sync, the next pass will continue",
                bucket_from.id
            ));
        }
        write_events(prepare_page(page, Some(planned.before))?)?;
    }
    if let Some(page) = newest_page {
        write_events(prepare_page(page, None)?)?;
    }

    if !reconciliation.tail_replacements.is_empty() {
        ds_to.insert_events(bucket_to.id.as_str(), reconciliation.tail_replacements)?;
        info!("   ~ Reconciled latest timestamp group");
    }
    if !reconciliation.tail_stale.is_empty() {
        let deleted = reconciliation.tail_stale.len();
        ds_to.delete_events_by_id(bucket_to.id.as_str(), reconciliation.tail_stale)?;
        deleted_rows += deleted;
    }

    let eventcount_to_new = ds_to.get_event_count(bucket_to.id.as_str())?;
    // Account only for acknowledged cleanup of stale replacement copies;
    // an otherwise unexplained count decrease remains an error.
    let new_events_count = eventcount_to_new - eventcount_to_old + deleted_rows as i64;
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

    checkpointed.clear()?;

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

    fn setup(dir: &Path, mode: SyncMode) -> Option<Datastore> {
        maybe_setup_local_remote(dir, "device-local", mode, &mut SyncReport::new(mode)).unwrap()
    }

    #[test]
    fn pull_does_not_create_local_staging_db() {
        let dir = temp_dir();
        let staged = setup(&dir, SyncMode::Pull);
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
        let err = maybe_setup_local_remote(
            &link,
            "device-local",
            SyncMode::Push,
            &mut SyncReport::new(SyncMode::Push),
        )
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
        let err = maybe_setup_local_remote(
            &host,
            "device-local",
            SyncMode::Push,
            &mut SyncReport::new(SyncMode::Push),
        )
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
        let staged = setup(&dir, SyncMode::Pull);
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
        let staged = setup(&dir, SyncMode::Push);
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

    /// A crash, a full disk or a file syncer cut this device's own file short:
    /// the next pass writes it anew, and a peer that had imported the old one
    /// gets what is new and nothing twice.
    #[test]
    fn a_damaged_own_file_is_written_anew_and_imported_without_doubles() {
        const BUCKET: &str = "aw-watcher-window_host-a";
        let dir = temp_dir();
        let local = Datastore::new_in_memory(false);
        let bucket = serde_json::json!({
            "id": BUCKET, "type": "test", "hostname": "host-a", "client": "test"
        });
        local
            .create_bucket(&serde_json::from_value(bucket).unwrap())
            .unwrap();
        let record = |minutes: std::ops::Range<i64>| {
            let start = Utc::now() - Duration::hours(2);
            let events: Vec<Event> = minutes
                .map(|m| {
                    let data = serde_json::json!({"title": m.to_string()});
                    Event {
                        id: None,
                        timestamp: start + Duration::minutes(m),
                        duration: Duration::seconds(50),
                        data: data.as_object().unwrap().clone(),
                    }
                })
                .collect();
            local.insert_events(BUCKET, &events).unwrap();
        };
        let peer = Datastore::new_in_memory(false);
        let spec = SyncSpec::default();
        let pass = || {
            let mut report = SyncReport::new(SyncMode::Push);
            let staging =
                maybe_setup_local_remote(&dir, "device-local", SyncMode::Push, &mut report)
                    .unwrap()
                    .unwrap();
            sync_datastores(&local, &staging, true, Some("device-local"), &spec).unwrap();
            sync_datastores(&staging, &peer, false, None, &spec).unwrap();
            staging.close();
            report.warnings
        };
        let titles = |ds: &Datastore, id: &str| {
            let mut titles: Vec<i64> = ds
                .get_events(id, None, None, None)
                .unwrap()
                .iter()
                .map(|e| e.data["title"].as_str().unwrap().parse().unwrap())
                .collect();
            titles.sort();
            titles
        };

        record(0..40);
        assert!(pass().is_empty());
        let db = dir.join("device-local").join("sync.db");
        // Once the datastore's worker has let go of the file.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(fs::metadata(&db).unwrap().len() > 9000);
        let file = fs::OpenOptions::new().write(true).open(&db).unwrap();
        file.set_len(9000).unwrap();
        drop(file);

        record(40..60);
        let warnings = pass();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("was damaged"), "{warnings:?}");
        assert!(pass().is_empty());

        let all: Vec<i64> = (0..60).collect();
        assert_eq!(titles(&local, BUCKET), all);
        assert_eq!(titles(&peer, &format!("{BUCKET}-synced-from-host-a")), all);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The whole own file is read only after a push that failed or left out a
    /// bucket: not on every pass while some other device's file is broken.
    #[test]
    fn own_file_is_checked_thoroughly_after_an_incomplete_push() {
        let dir = temp_dir();
        let db = dir.join("sync.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE events (data TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
             INSERT INTO events SELECT printf('%0100d', i) FROM n;",
        )
        .unwrap();
        conn.close().unwrap();
        let mut content = fs::read(&db).unwrap();
        content[8192..16384].fill(7);

        for (case, moved) in [("pull", false), ("push", true), ("one bucket", true)] {
            fs::write(&db, &content).unwrap();
            let mut report = SyncReport::new(SyncMode::Both);
            match case {
                "pull" => report.record_pull_phase_failure("peer"),
                "push" => report.record_push_failure("own file"),
                _ => report.pushed = vec![BucketReport::failed("a".into(), "malformed".into())],
            }
            set_aside_after_push(&dir, &mut report);
            assert_eq!(!db.exists(), moved, "{case}: {:?}", report.warnings);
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
        /// Store starts like Python does, without what is below a millisecond
        floors_starts: bool,
    }

    impl<'a> Proxy<'a> {
        fn new(ds: &'a Datastore) -> Self {
            Proxy {
                ds,
                writes: Cell::new(0),
                fails_at: usize::MAX,
                fetches: Cell::new(0),
                before_fetch: Box::new(|_| ()),
                floors_starts: false,
            }
        }
        fn write(&self) -> Result<(), String> {
            if self.writes.get() >= self.fails_at {
                return Err("the destination is gone".to_string());
            }
            self.writes.set(self.writes.get() + 1);
            Ok(())
        }
        fn stored(&self, mut event: Event) -> Event {
            if self.floors_starts {
                event.timestamp = start_cohort(event.timestamp);
            }
            event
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
        fn get_event(&self, bucket_id: &str, event_id: i64) -> Result<Event, String> {
            (self.before_fetch)(self.fetches.replace(self.fetches.get() + 1));
            AccessMethod::get_event(self.ds, bucket_id, event_id)
        }
        fn get_sync_state(&self, key: &str) -> Result<serde_json::Value, String> {
            AccessMethod::get_sync_state(self.ds, key)
        }
        fn set_sync_state(&self, key: &str, value: &serde_json::Value) -> Result<(), String> {
            AccessMethod::set_sync_state(self.ds, key, value)
        }
        fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<(), String> {
            self.write()?;
            let events = events.into_iter().map(|e| self.stored(e)).collect();
            AccessMethod::insert_events(self.ds, bucket_id, events)
        }
        fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
            AccessMethod::get_event_count(self.ds, bucket_id)
        }
        fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
            self.write()?;
            AccessMethod::heartbeat(self.ds, bucket_id, self.stored(event), duration)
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
    fn an_unreadable_checkpoint_is_ignored_not_fatal() {
        // A newer aw-sync's checkpoint, or a damaged setting, must not stop the bucket.
        let unreadable = [
            serde_json::json!({"version": 1, "from_the_future": true}),
            serde_json::json!({"version": 2, "source_id": "bucket-0"}),
            serde_json::json!("garbage"),
        ];
        for value in unreadable {
            let (src, _) = source();
            let dest = Datastore::new_in_memory(false);
            sync_datastores(&src, &dest, false, None, &SyncSpec::default()).unwrap();
            let key = checkpoint::key(&AccessMethod::get_bucket(&dest, SYNCED).unwrap());
            AccessMethod::set_sync_state(&dest, &key, &value).unwrap();

            let more = event(Utc::now() - Duration::minutes(5), 8, "late");
            src.insert_events("bucket-0", &[more]).unwrap();
            src.force_commit().unwrap();
            sync_datastores(&src, &dest, false, None, &SyncSpec::default())
                .unwrap_or_else(|e| panic!("{value}: {e}"));
            assert_eq!(events(&dest, SYNCED), events(&src, "bucket-0"), "{value}");
            assert!(
                AccessMethod::get_sync_state(&dest, &key).unwrap().is_null(),
                "{value}: the first write of the pass replaces the setting"
            );
        }
    }

    #[test]
    fn later_passes_write_nothing_to_a_destination_that_floors_starts() {
        // Python stores `.345ms` starts as `.000ms`. A row stored that way is the
        // source row, so an idle pass has nothing to rewrite.
        let ds = Datastore::new_in_memory(false);
        let bucket: Bucket = serde_json::from_value(serde_json::json!({
            "id": "bucket-0", "type": "test", "hostname": "device-0", "client": "test"
        }))
        .unwrap();
        ds.create_bucket(&bucket).unwrap();
        let first = start_cohort(Utc::now() - Duration::hours(1)) + Duration::microseconds(345);
        let all: Vec<Event> = (0..50)
            .map(|i| event(first + Duration::seconds(i * 10), 8, &format!("e{i}")))
            .collect();
        ds.insert_events("bucket-0", &all).unwrap();
        ds.force_commit().unwrap();
        let floored: Vec<_> = all.iter().map(|e| start_cohort(e.timestamp)).collect();

        let dest = Datastore::new_in_memory(false);
        let mut proxy = Proxy::new(&dest);
        proxy.floors_starts = true;
        let mut writes = Vec::new();
        for _ in 0..4 {
            sync_datastores(&ds, &proxy, false, None, &SyncSpec::default()).unwrap();
            writes.push(proxy.writes.get());
        }
        assert_eq!(times(&dest, SYNCED), floored);
        assert!(writes[0] > 0, "the first pass copied nothing");
        assert_eq!(
            writes,
            vec![writes[0]; 4],
            "later passes wrote rows that were already there"
        );
    }

    #[test]
    fn a_retry_counts_all_events_of_a_millisecond_together() {
        // Python stores them with one start, so a page must not end between them.
        let (bucket, _) = source();
        let bucket = bucket.get_bucket("bucket-0").unwrap();
        let first = start_cohort(Utc::now() - Duration::hours(1));
        for per_ms in [2, 3, 4, 7, 23] {
            let ds = Datastore::new_in_memory(false);
            ds.create_bucket(&bucket).unwrap();
            let all: Vec<Event> = (0..EVENTS)
                .map(|i| {
                    let at = Duration::milliseconds(i / per_ms)
                        + Duration::microseconds(1000 / per_ms * (i % per_ms));
                    event(first + at, 1, "same")
                })
                .collect();
            ds.insert_events("bucket-0", &all).unwrap();
            ds.force_commit().unwrap();
            let floored: Vec<_> = all.iter().map(|e| start_cohort(e.timestamp)).collect();
            for fails_at in 0.. {
                let dest = Datastore::new_in_memory(false);
                let mut proxy = Proxy::new(&dest);
                proxy.floors_starts = true;
                proxy.fails_at = fails_at;
                let first_pass = sync_datastores(&ds, &proxy, false, None, &SyncSpec::default());
                proxy.fails_at = usize::MAX;
                sync_datastores(&ds, &proxy, false, None, &SyncSpec::default()).unwrap();
                assert_eq!(
                    times(&dest, SYNCED),
                    floored,
                    "{per_ms} per millisecond, stopped at write {fails_at}"
                );
                if first_pass.is_ok() {
                    break;
                }
            }
        }
    }

    #[test]
    fn a_gap_between_two_long_runs_of_ties_is_skipped_at_once() {
        let (bucket, _) = source();
        let ds = Datastore::new_in_memory(false);
        ds.create_bucket(&bucket.get_bucket("bucket-0").unwrap())
            .unwrap();
        let first = Utc::now() - Duration::days(2);
        let tied: Vec<Event> = (0..2 * BATCH_SIZE as i64 + 2)
            .map(|i| event(first + Duration::days(i % 2), 1, "tied"))
            .collect();
        ds.insert_events("bucket-0", &tied).unwrap();
        ds.force_commit().unwrap();
        let mut proxy = Proxy::new(&ds);
        proxy.before_fetch = Box::new(|n| assert!(n < 50, "paging makes no progress"));
        let dest = Datastore::new_in_memory(false);
        sync_datastores(&proxy, &dest, false, None, &SyncSpec::default()).unwrap();
        assert_eq!(events(&dest, SYNCED), events(&ds, "bucket-0"));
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
    fn overlapping_and_tied_events_are_whole_wherever_a_page_ends() {
        // Pages can end inside an event, and between events with one timestamp. One such run is
        // longer than two pages.
        let first = Utc::now() - Duration::hours(1);
        let mut events_in = Vec::new();
        for i in 0..EVENTS {
            let ties = if i == 9 {
                2 * BATCH_SIZE as i64 + 1
            } else {
                1 + i % 3
            };
            for tie in 0..ties {
                let at = first + Duration::seconds(i * 10);
                events_in.push(event(at, 25 + tie, &format!("e{i} {tie}")));
            }
        }
        let (bucket, _) = source();
        let bucket = bucket.get_bucket("bucket-0").unwrap();
        for skip in 0..=BATCH_SIZE {
            let ds = Datastore::new_in_memory(false);
            ds.create_bucket(&bucket).unwrap();
            ds.insert_events("bucket-0", &events_in[skip..]).unwrap();
            ds.force_commit().unwrap();

            let dest = Datastore::new_in_memory(false);
            for _ in 0..2 {
                sync_datastores(&ds, &dest, false, None, &SyncSpec::default()).unwrap();
                assert_eq!(
                    events(&dest, SYNCED),
                    events(&ds, "bucket-0"),
                    "without the first {skip} events"
                );
            }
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
            .flat_map(|delete| (0..20).map(move |at| (delete, at)))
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
        pull_from_remotes(&remotes, &dest, &SyncSpec::default(), &mut report, true)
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
        assert!(!report.push_incomplete(), "only the pull failed");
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
