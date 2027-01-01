use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use crate::report::{PeerReport, SyncMode, SyncReport};
use crate::sync::{other_folder_warnings, sync_run, OwnIdentity, SyncSpec};
use aw_client_rust::blocking::AwClient;

// Unused by the CLI binary since its sync pushes through `pull_all_partial`;
// still the library's pull-only entry point (Android `syncPull`).
#[allow(dead_code)]
pub fn pull_all(client: &AwClient) -> Result<SyncReport, Box<dyn Error>> {
    let (report, failure) = pull_all_partial(client)?;
    match failure {
        Some(e) => {
            // Persist the aggregate (the failures) so a total abort is
            // visible afterwards, then fail the pass.
            crate::report::persist_last_report_warn(&report);
            Err(e.into())
        }
        None => Ok(report),
    }
}

/// `pull_all`, but a total pull failure comes back next to the report
/// instead of replacing it.
///
/// A caller that pushes after pulling must still push when every peer failed
/// (ActivityWatch/aw-server-rust#875, item 8), and must keep the failed-peer
/// rows in the report it persists. `Err` is left for setup failures before
/// any peer was tried.
pub fn pull_all_partial(client: &AwClient) -> Result<(SyncReport, Option<String>), Box<dyn Error>> {
    let sync_root = crate::dirs::get_sync_dir().map_err(|_| "Could not get sync dir")?;
    pull_all_partial_in(client, &sync_root)
}

fn pull_all_partial_in(
    client: &AwClient,
    sync_root: &Path,
) -> Result<(SyncReport, Option<String>), Box<dyn Error>> {
    let dbs = crate::util::list_remote_dbs(sync_root)?;
    let mut report = SyncReport::new(SyncMode::Pull);
    // An empty sync dir must stay a local filesystem check (#682): reqwest's
    // client timeout is 120s, so do not contact the server when nothing exists.
    if dbs.is_empty() {
        report.capture_warnings(crate::util::pull_discovery_warnings(sync_root, None, &[]));
        info!("No remote databases found in {:?}", sync_root);
        report.finish();
        return Ok((report, None));
    }
    let own_info = client
        .wait_for_start()
        .and_then(|()| client.get_info().map_err(|e| e.into()));
    let own_device_id = match own_info {
        Ok(info) => info.device_id,
        Err(e) => {
            let selection = crate::util::select_remote_dbs_detailed(dbs);
            for skipped in &selection.skipped {
                report.peers.push(PeerReport::skipped(
                    skipped.db.device_id.clone(),
                    skipped.db.hostname.clone(),
                    skipped.db.path.clone(),
                    skipped.reason.clone(),
                ));
            }
            let found: Vec<_> = selection.selected.iter().map(|d| d.path.clone()).collect();
            report.capture_warnings(crate::util::pull_discovery_warnings(
                sync_root, None, &found,
            ));
            let attempted = selection.selected.len();
            for remote in selection.selected {
                report.peers.push(PeerReport::failed(
                    remote.device_id,
                    remote.hostname,
                    remote.path,
                    e.to_string(),
                ));
            }
            report.finish();
            if attempted > 0 {
                let err = format!("all {attempted} peers failed; last error: {e}");
                return Ok((report, Some(err)));
            }
            return Ok((report, None));
        }
    };
    // Filter out our own device before dedup/selection so renamed or duplicate
    // folders of our own staging DB neither run a wasted pull_db nor mask real
    // peer failures (matching `discover_peers` in `sync.rs`).
    let dbs: Vec<_> = dbs
        .into_iter()
        .filter(|db| db.device_id != own_device_id)
        .collect();
    let selection = crate::util::select_remote_dbs_detailed(dbs);
    for skipped in &selection.skipped {
        report.peers.push(PeerReport::skipped(
            skipped.db.device_id.clone(),
            skipped.db.hostname.clone(),
            skipped.db.path.clone(),
            skipped.reason.clone(),
        ));
    }
    let found: Vec<_> = selection.selected.iter().map(|d| d.path.clone()).collect();
    report.capture_warnings(crate::util::pull_discovery_warnings(
        sync_root,
        Some(own_device_id.as_str()),
        &found,
    ));
    if selection.selected.is_empty() {
        info!("No remote databases found in {:?}", sync_root);
        report.finish();
        return Ok((report, None));
    }
    info!(
        "Pulling {} remote database(s): {:?}",
        selection.selected.len(),
        selection
            .selected
            .iter()
            .map(|d| d.path.display().to_string())
            .collect::<Vec<_>>()
    );
    // Partial failure is non-fatal (one bad peer must not skip the rest).
    // Total failure must still be Err so CLI/JNI/supervisor can tell a
    // destination-down pass from a successful one.
    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut last_err: Option<String> = None;
    for remote in selection.selected {
        attempted += 1;
        // Per-peer isolation: a peer that fails to open must not abort the
        // pass and skip every peer after it. Bucket-level errors are already
        // non-fatal in `sync_datastores`; peer-level open failures need the
        // same warn+continue so a later skip-on-mismatch (#693) has somewhere
        // to go instead of becoming "abort pass" (#688).
        match pull_db_in(client, sync_root, &remote.hostname, &remote.path) {
            Ok(one) => {
                succeeded += 1;
                report.merge(one);
            }
            Err(e) => {
                warn!(
                    "Skipping peer '{}' ({:?}): {e}",
                    remote.hostname, remote.path
                );
                report.peers.push(PeerReport::failed(
                    remote.device_id,
                    remote.hostname,
                    remote.path,
                    e.to_string(),
                ));
                last_err = Some(e.to_string());
            }
        }
    }
    report.finish();
    if attempted > 0 && succeeded == 0 {
        let err = format!(
            "all {attempted} peers failed; last error: {}",
            last_err.as_deref().unwrap_or("unknown")
        );
        return Ok((report, Some(err)));
    }
    Ok((report, None))
}

pub fn pull(host: &str, client: &AwClient) -> Result<SyncReport, Box<dyn Error>> {
    // Path to the sync folder
    // Sync folder is structured ./{hostname}/{device_id}/sync.db
    let sync_root_dir = crate::dirs::get_sync_dir().map_err(|_| "Could not get sync dir")?;
    let sync_dir = sync_root_dir.join(host);
    let dbs = fs::read_dir(&sync_dir)?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .map(|entry| fs::read_dir(entry.path()))
        .filter_map(Result::ok)
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.path().is_file()
                && entry.path().extension().and_then(|os_str| os_str.to_str()) == Some("db")
        })
        .collect::<Vec<_>>();

    // if more than one db, warn and use the best candidate
    if dbs.len() > 1 {
        warn!(
            "More than one db found in sync folder for host, choosing best db {:?}",
            dbs
        );
    }

    // The preference for `sync.db` over a sibling `test.db` applies only within
    // one device folder; between folders the original largest-file rule stands.
    // Dropping the shadowed legacy candidate before comparing sizes keeps the
    // choice a total order (ActivityWatch/aw-server-rust#800).
    let candidates: Vec<(PathBuf, u64)> = dbs
        .iter()
        .map(|entry| {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            (entry.path(), size)
        })
        .collect();
    let winner = crate::util::select_best_candidate(&candidates)
        .ok_or_else(|| format!("No db found in sync folder {:?}", sync_dir))?;

    pull_db(client, host, &candidates[winner].0)
}

fn pull_db(client: &AwClient, host: &str, db_path: &Path) -> Result<SyncReport, Box<dyn Error>> {
    client.wait_for_start()?;
    let sync_root_dir = crate::dirs::get_sync_dir().map_err(|_| "Could not get sync dir")?;
    pull_db_in(client, &sync_root_dir, host, db_path)
}

fn pull_db_in(
    client: &AwClient,
    sync_root_dir: &Path,
    host: &str,
    db_path: &Path,
) -> Result<SyncReport, Box<dyn Error>> {
    let sync_dir = sync_root_dir.join(host);
    let sync_spec = SyncSpec {
        path: sync_dir,
        path_db: Some(db_path.to_path_buf()),
        buckets: None, // Sync all buckets by default
        start: None,
    };
    sync_run(client, &sync_spec, SyncMode::Pull)
}

pub fn push(client: &AwClient) -> Result<SyncReport, Box<dyn Error>> {
    push_with_hostname(client, &client.hostname)
}

pub fn push_with_hostname(client: &AwClient, hostname: &str) -> Result<SyncReport, Box<dyn Error>> {
    let sync_root = crate::dirs::get_sync_dir().map_err(|_| "Could not get sync dir")?;
    let sync_dir = sync_root.join(hostname);

    let sync_spec = SyncSpec {
        path: sync_dir.clone(),
        path_db: None,
        buckets: None, // Sync all buckets by default
        start: None,
    };
    let mut report = sync_run(client, &sync_spec, SyncMode::Push)?;
    // `sync_run` only saw this host's folder.
    match client.get_info() {
        Ok(info) => report.capture_warnings(other_folder_warnings(
            client,
            &sync_root,
            &sync_dir.join(&info.device_id),
            &OwnIdentity::new(&info.hostname, &info.device_id),
        )),
        Err(e) => warn!("Could not check the other host folders: {e}"),
    }
    Ok(report)
}

/// Keep the pull report when a full sync proceeds to its push phase.
#[cfg(any(target_os = "android", test))]
pub(crate) fn full_sync_pull_result(
    pulled: Result<(SyncReport, Option<String>), Box<dyn Error>>,
) -> (SyncReport, Option<String>) {
    let (mut report, pull_failure) = match pulled {
        Ok(pulled) => pulled,
        Err(e) => (SyncReport::new(SyncMode::Both), Some(e.to_string())),
    };
    report.mode = SyncMode::Both;
    if let Some(e) = &pull_failure {
        report.record_pull_phase_failure(e);
    }
    (report, pull_failure)
}

#[cfg(test)]
mod full_sync_tests {
    use super::*;

    #[test]
    fn failed_full_sync_reports_both_attempted_phases() {
        for pulled in [
            Err("discovery failed".into()),
            Ok((
                SyncReport::new(SyncMode::Pull),
                Some("all peers failed".into()),
            )),
        ] {
            let (mut report, failure) = full_sync_pull_result(pulled);
            assert!(failure.is_some());
            report.record_push_failure("local server unavailable");
            report.finish();
            assert_eq!(report.mode, SyncMode::Both);
            assert_eq!(serde_json::to_value(&report).unwrap()["mode"], "both");
            assert!(report
                .warnings
                .iter()
                .any(|w| w.starts_with("pull failed:")));
            assert!(report
                .warnings
                .iter()
                .any(|w| w.starts_with("push failed:")));
        }
    }
}

#[cfg(test)]
mod pull_all_own_db_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn write_db_file(path: &Path, contents: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    struct MockInfoServer {
        port: u16,
        paths: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: std::thread::JoinHandle<()>,
    }

    impl MockInfoServer {
        fn stop_and_paths(self) -> Vec<String> {
            self.stop.store(true, Ordering::Release);
            self.handle.join().unwrap();
            self.paths.lock().unwrap().clone()
        }
    }

    fn spawn_info_server(device_id: &'static str) -> MockInfoServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let paths_bg = Arc::clone(&paths);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let body = format!(
            r#"{{"hostname":"my-phone","version":"v0.0.0","testing":true,"device_id":"{device_id}"}}"#
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).unwrap_or(0) > 0 {
                            if let Some(path) = request_line.split_whitespace().nth(1) {
                                paths_bg.lock().unwrap().push(path.to_string());
                            }
                            let mut line = String::new();
                            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                                line.clear();
                            }
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        MockInfoServer {
            port,
            paths,
            stop,
            handle,
        }
    }

    #[test]
    fn pull_all_empty_dir_makes_no_http_requests() {
        let dir = tempfile::tempdir().unwrap();
        let server = spawn_info_server("own-device-id");
        let client = AwClient::new("127.0.0.1", server.port, "test-pull-all-empty").unwrap();

        let (report, failure) = pull_all_partial_in(&client, dir.path()).unwrap();
        let seen = server.stop_and_paths();

        assert!(failure.is_none());
        assert!(report.peers.is_empty());
        assert!(
            seen.is_empty(),
            "empty sync dir must not hit HTTP server, got {seen:?}"
        );
    }

    #[test]
    fn pull_all_skips_own_device_db() {
        let dir = tempfile::tempdir().unwrap();
        write_db_file(&dir.path().join("my-phone/own-device-id/sync.db"), b"own-1");
        write_db_file(
            &dir.path().join("old-phone/own-device-id/sync.db"),
            b"own-2",
        );

        let server = spawn_info_server("own-device-id");
        let client = AwClient::new("127.0.0.1", server.port, "test-pull-all-skip-own").unwrap();

        let (report, failure) = pull_all_partial_in(&client, dir.path()).unwrap();
        let seen = server.stop_and_paths();

        assert!(failure.is_none(), "unexpected failure: {failure:?}");
        assert!(
            report.peers.is_empty(),
            "own device DBs must not appear in peers: {:?}",
            report.peers
        );
        assert_eq!(seen, vec!["/api/0/info", "/api/0/info"]);
    }

    #[test]
    fn pull_all_does_not_let_own_db_mask_all_peers_failing() {
        let dir = tempfile::tempdir().unwrap();
        write_db_file(&dir.path().join("my-phone/own-device-id/sync.db"), b"own");
        write_db_file(
            &dir.path().join("peer-pc/peer-device-id/sync.db"),
            b"not a valid sqlite database",
        );

        let server = spawn_info_server("own-device-id");
        let client = AwClient::new("127.0.0.1", server.port, "test-pull-all-own-no-mask").unwrap();

        let (report, failure) = pull_all_partial_in(&client, dir.path()).unwrap();
        let seen = server.stop_and_paths();

        let err = failure.expect("failing peer must not be masked by own DB");
        assert!(
            err.contains("all 1 peers failed"),
            "unexpected failure message: {err}"
        );
        assert_eq!(report.peers.len(), 1);
        assert_eq!(report.peers[0].device_id, "peer-device-id");
        assert!(
            seen.iter().all(|p| p == "/api/0/info"),
            "unexpected HTTP calls: {seen:?}"
        );
    }

    #[test]
    fn pull_all_server_error_reports_selected_peers_failed_and_preserves_skipped() {
        use crate::report::PeerOutcome;

        let dir = tempfile::tempdir().unwrap();
        // Two distinct selected peers plus a smaller duplicate candidate for dev-a.
        write_db_file(
            &dir.path().join("peer-a/dev-a/sync.db"),
            b"larger-dev-a-database-payload",
        );
        write_db_file(&dir.path().join("peer-a-old/dev-a/sync.db"), b"small");
        write_db_file(&dir.path().join("peer-b/dev-b/sync.db"), b"dev-b-payload");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let response =
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                            line.clear();
                        }
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = AwClient::new("127.0.0.1", port, "test-pull-all-server-error").unwrap();
        let (report, failure) = pull_all_partial_in(&client, dir.path()).unwrap();

        stop.store(true, Ordering::Release);
        handle.join().unwrap();

        let err = failure.expect("server error must fail pull_all_partial");
        assert!(
            err.contains("all 2 peers failed"),
            "unexpected failure message: {err}"
        );

        let failed: Vec<_> = report
            .peers
            .iter()
            .filter(|p| matches!(p.outcome, PeerOutcome::Failed { .. }))
            .map(|p| p.device_id.as_str())
            .collect();
        assert_eq!(
            failed.len(),
            2,
            "expected 2 failed peers: {:?}",
            report.peers
        );
        assert!(failed.contains(&"dev-a"));
        assert!(failed.contains(&"dev-b"));

        let skipped: Vec<_> = report
            .peers
            .iter()
            .filter(|p| matches!(p.outcome, PeerOutcome::Skipped { .. }))
            .collect();
        assert_eq!(
            skipped.len(),
            1,
            "expected 1 skipped duplicate: {:?}",
            report.peers
        );
        assert_eq!(skipped[0].device_id, "dev-a");
        assert_eq!(skipped[0].path, dir.path().join("peer-a-old/dev-a/sync.db"));
    }
}
