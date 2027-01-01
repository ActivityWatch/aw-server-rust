use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// Only used by the binary (main.rs) and the Android entrypoint, so these are
// dead code in the plain library build.
#[allow(dead_code)]
pub struct ServerConfig {
    pub port: u16,
    pub api_key: Option<String>,
}

#[allow(dead_code)]
impl ServerConfig {
    pub fn default_for(testing: bool) -> Self {
        Self {
            port: if testing { 5666 } else { 5600 },
            api_key: None,
        }
    }
}

/// Returns the settings aw-sync needs from the selected aw-server config.
///
/// Also used on Android: the embedded server writes `config.toml` under
/// `filesDir`, and `get_client()` in `android.rs` must send the same
/// `[auth].api_key` or `/api/0/buckets` returns 401 (aw-android#247).
#[allow(dead_code)]
pub fn get_server_config(
    testing: bool,
    config_override: Option<&Path>,
) -> Result<ServerConfig, Box<dyn Error>> {
    let path = match config_override {
        Some(path) => path.to_path_buf(),
        None => crate::dirs::get_server_config_path(testing)
            .map_err(|_| "Could not get aw-server config path")?,
    };
    let default = ServerConfig::default_for(testing);
    if !path.exists() {
        return Ok(default);
    }

    let mut contents = String::new();
    File::open(path)?.read_to_string(&mut contents)?;
    let value: toml::Value = toml::from_str(&contents)?;
    let port = value
        .get("port")
        .and_then(|v| v.as_integer())
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(default.port);
    let api_key = value
        .get("auth")
        .and_then(|a| a.get("api_key"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);

    Ok(ServerConfig { port, api_key })
}

/// Local config must never be read for a caller-selected remote target.
#[cfg(not(target_os = "android"))]
#[allow(dead_code)]
pub fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Add URL brackets around bare IPv6 literals.
#[cfg(not(target_os = "android"))]
#[allow(dead_code)]
pub fn host_for_url(host: &str) -> String {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(_)) => format!("[{host}]"),
        _ => host.to_string(),
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::{get_server_config, host_for_url, is_loopback_host};
    use std::fs;
    use std::path::Path;

    #[test]
    fn reads_port_and_api_key_from_config_override() {
        let config_path = std::env::temp_dir().join(format!(
            "aw-sync-config-{}.toml",
            crate::util::unique_test_suffix(),
        ));
        fs::write(
            &config_path,
            "port = 5611\n[auth]\napi_key = \"custom-key\"\n",
        )
        .unwrap();

        let config = get_server_config(false, Some(&config_path)).unwrap();

        fs::remove_file(config_path).unwrap();
        assert_eq!(config.port, 5611);
        assert_eq!(config.api_key.as_deref(), Some("custom-key"));
    }

    #[test]
    fn missing_config_override_uses_defaults() {
        let config_path = std::env::temp_dir().join(format!(
            "missing-aw-sync-config-{}.toml",
            crate::util::unique_test_suffix()
        ));
        let _ = fs::remove_file(&config_path);

        let production = get_server_config(false, Some(&config_path)).unwrap();
        let testing = get_server_config(true, Some(&config_path)).unwrap();

        assert_eq!(production.port, 5600);
        assert!(production.api_key.is_none());
        assert_eq!(testing.port, 5666);
        assert!(testing.api_key.is_none());
    }

    #[test]
    fn commented_or_empty_api_key_is_absent() {
        let config_path = std::env::temp_dir().join(format!(
            "aw-sync-config-commented-{}.toml",
            crate::util::unique_test_suffix(),
        ));
        fs::write(
            &config_path,
            "port = 5600\n[auth]\n#api_key = \"secret\"\napi_key = \"\"\n",
        )
        .unwrap();

        let config = get_server_config(false, Some(&config_path)).unwrap();
        fs::remove_file(config_path).unwrap();
        assert!(config.api_key.is_none());
    }

    #[test]
    fn recognizes_only_loopback_hosts() {
        for host in ["127.0.0.1", "127.0.0.2", "::1", "localhost", "LOCALHOST"] {
            assert!(is_loopback_host(host));
        }
        for host in ["example.com", "192.0.2.1", "localhost.example.com"] {
            assert!(!is_loopback_host(host));
        }
    }

    #[test]
    fn brackets_bare_ipv6_hosts_for_urls() {
        assert_eq!(host_for_url("::1"), "[::1]");
        assert_eq!(host_for_url("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(host_for_url("127.0.0.1"), "127.0.0.1");
        assert_eq!(host_for_url("localhost"), "localhost");
    }

    fn temp_sync_root() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "aw-sync-remotes-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_remote_db(
        root: &std::path::Path,
        host: &str,
        device_id: &str,
        size: usize,
    ) -> std::path::PathBuf {
        let dir = root.join(host).join(device_id);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        fs::write(&path, vec![0u8; size]).unwrap();
        path
    }

    #[test]
    fn list_remote_dbs_walks_hostname_device_layout() {
        let root = temp_sync_root();
        let large = write_remote_db(&root, "poco_f8_ultra", "device-1", 64);
        let small = write_remote_db(&root, "POCO F8 Ultra", "device-1", 8);
        write_remote_db(&root, "other-host", "device-2", 16);

        let mut listed = super::list_remote_dbs(&root).unwrap();
        listed.sort_by(|a, b| a.path.cmp(&b.path));
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(listed.len(), 3);
        assert!(listed.iter().any(|d| d.path == large && d.size == 64));
        assert!(listed.iter().any(|d| d.path == small && d.size == 8));
        assert!(listed.iter().any(|d| d.device_id == "device-2"));
    }

    #[test]
    fn list_remote_dbs_skips_legacy_two_level_root_dbs() {
        // `{sync_root}/{device_id}/test.db` is the leftover daemon layout
        // from #682. pull_all must not import it.
        let root = temp_sync_root();
        let three = write_remote_db(&root, "poco_f8_ultra", "device-1", 64);
        let two_level_dir = root.join("device-orphan");
        fs::create_dir_all(&two_level_dir).unwrap();
        let orphan = two_level_dir.join("test.db");
        fs::write(&orphan, vec![0u8; 128]).unwrap();

        let listed = super::list_remote_dbs(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, three);
        assert!(listed.iter().all(|d| d.path != orphan));
    }

    #[test]
    fn select_remote_dbs_keeps_largest_per_device_id() {
        let root = temp_sync_root();
        let large = write_remote_db(&root, "poco_f8_ultra", "device-1", 64);
        write_remote_db(&root, "POCO F8 Ultra", "device-1", 8);
        let other = write_remote_db(&root, "other-host", "device-2", 16);

        let listed = super::list_remote_dbs(&root).unwrap();
        // Reverse to prove selection does not depend on discovery order.
        let mut reversed = listed.clone();
        reversed.reverse();
        let selected = super::select_remote_dbs_by_device_id(reversed);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(selected.len(), 2);
        let device_1 = selected.iter().find(|d| d.device_id == "device-1").unwrap();
        assert_eq!(device_1.path, large);
        assert_eq!(device_1.size, 64);
        let device_2 = selected.iter().find(|d| d.device_id == "device-2").unwrap();
        assert_eq!(device_2.path, other);
    }

    #[test]
    fn select_remote_dbs_keeps_unique_device_ids() {
        let a = super::RemoteDb {
            hostname: "host-a".into(),
            device_id: "aaa".into(),
            path: std::path::PathBuf::from("/sync/host-a/aaa/test.db"),
            size: 10,
        };
        let b = super::RemoteDb {
            hostname: "host-b".into(),
            device_id: "bbb".into(),
            path: std::path::PathBuf::from("/sync/host-b/bbb/test.db"),
            size: 1,
        };
        let selected = super::select_remote_dbs_by_device_id(vec![a.clone(), b.clone()]);
        assert_eq!(selected, vec![a, b]);
    }

    /// The daemon repeats the choice on every pass, so only a new one is news.
    #[test]
    fn an_unchanged_selection_is_not_news() {
        let db = |path: &str, size| super::RemoteDb {
            hostname: "host".into(),
            device_id: "device-selection-news".into(),
            path: path.into(),
            size,
        };
        let changed = |winner: &super::RemoteDb, losers: &[super::RemoteDb]| {
            super::selection_changed(Path::new("/s"), "device-selection-news", winner, losers)
        };
        let (a, b, c) = (
            db("/s/a/d/sync.db", 9),
            db("/s/b/d/sync.db", 5),
            db("/s/c/d/sync.db", 1),
        );
        assert!(changed(&a, &[b.clone(), c.clone()]));
        assert!(!changed(&a, &[c.clone(), b.clone()]), "order doesn't count");
        assert!(
            !changed(&db("/s/a/d/sync.db", 99), &[b.clone(), c.clone()]),
            "nor does size"
        );
        assert!(changed(&b, &[a.clone(), c.clone()]));
        assert!(changed(&b, &[a]));
    }

    /// A pass looks at the folder twice, and only the first look also sees the
    /// legacy layout. The second must not make the next pass's choice look new.
    #[test]
    fn a_device_in_both_layouts_is_logged_once() {
        let root = temp_sync_root();
        let device = "device-both-layouts";
        write_remote_db(&root, "host", device, 64);
        write_remote_db(&root, "host-old", device, 8);
        fs::create_dir_all(root.join(device)).unwrap();
        fs::write(root.join(device).join("test.db"), [0u8; 16]).unwrap();

        let selection = crate::sync::discover_peers(&root, "own-device").unwrap();
        let found: Vec<_> = selection.selected.iter().map(|d| d.path.clone()).collect();
        super::pull_discovery_warnings(&root, Some("own-device"), &found);
        fs::remove_dir_all(&root).unwrap();

        let losers: Vec<_> = selection.skipped.into_iter().map(|s| s.db).collect();
        assert_eq!(losers.len(), 2);
        assert!(!super::selection_changed(
            &root,
            device,
            &selection.selected[0],
            &losers
        ));
    }

    #[test]
    fn a_returning_duplicate_is_warned_again() {
        use std::sync::Mutex;

        struct Capture(Mutex<Vec<String>>);
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, record: &log::Record<'_>) {
                if record.level() == log::Level::Warn {
                    self.0.lock().unwrap().push(record.args().to_string());
                }
            }
            fn flush(&self) {}
        }
        static LOG: Capture = Capture(Mutex::new(Vec::new()));
        log::set_logger(&LOG).unwrap();
        log::set_max_level(log::LevelFilter::Warn);

        for legacy_duplicate in [false, true] {
            let root = temp_sync_root();
            let device = format!("returning-{}", super::unique_test_suffix());
            let winner = write_remote_db(&root, "host", &device, 64);
            let duplicate = if legacy_duplicate {
                let dir = root.join(&device);
                fs::create_dir_all(&dir).unwrap();
                let db = dir.join("test.db");
                fs::write(&db, [0u8; 8]).unwrap();
                db
            } else {
                write_remote_db(&root, "old-host", &device, 8)
            };
            let count = || {
                LOG.0
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|line| line.starts_with(&format!("device_id {device} has")))
                    .count()
            };
            let discover = || {
                let selection = crate::sync::discover_peers(&root, "own-device").unwrap();
                let found: Vec<_> = selection.selected.iter().map(|d| d.path.clone()).collect();
                super::pull_discovery_warnings(&root, Some("own-device"), &found);
            };
            discover();
            discover();
            assert_eq!(count(), 1, "unchanged duplicates should warn once");
            let other_root = temp_sync_root();
            crate::sync::discover_peers(&other_root, "own-device").unwrap();
            discover();
            assert_eq!(
                count(),
                1,
                "an empty scan of another folder must not reset this one"
            );
            fs::remove_dir_all(other_root).unwrap();
            fs::remove_file(&duplicate).unwrap();
            discover();
            assert_eq!(count(), 1, "a single database is not a warning");
            fs::write(&duplicate, [0u8; 8]).unwrap();
            discover();
            assert_eq!(count(), 2, "a returning duplicate must warn again");
            fs::write(&winner, [0u8; 96]).unwrap();
            discover();
            assert_eq!(count(), 2, "size alone must not repeat the warning");
            fs::remove_file(&winner).unwrap();
            fs::remove_file(&duplicate).unwrap();
            discover();
            assert_eq!(count(), 2, "an absent device is not a duplicate warning");
            fs::write(&winner, [0u8; 96]).unwrap();
            fs::write(&duplicate, [0u8; 8]).unwrap();
            discover();
            assert_eq!(
                count(),
                3,
                "a fully absent device returning must warn again"
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn select_remote_dbs_detailed_reports_duplicate_skips() {
        let winner = super::RemoteDb {
            hostname: "host-a".into(),
            device_id: "aaa".into(),
            path: std::path::PathBuf::from("/sync/host-a/aaa/test.db"),
            size: 100,
        };
        let loser = super::RemoteDb {
            hostname: "host-a-old".into(),
            device_id: "aaa".into(),
            path: std::path::PathBuf::from("/sync/host-a-old/aaa/test.db"),
            size: 10,
        };
        let other = super::RemoteDb {
            hostname: "host-b".into(),
            device_id: "bbb".into(),
            path: std::path::PathBuf::from("/sync/host-b/bbb/test.db"),
            size: 1,
        };
        let selection = super::select_remote_dbs_detailed(
            Path::new("/sync"),
            vec![winner.clone(), loser.clone(), other.clone()],
        );
        assert_eq!(selection.selected, vec![winner.clone(), other]);
        assert_eq!(selection.skipped.len(), 1);
        assert_eq!(selection.skipped[0].db, loser);
        assert!(selection.skipped[0]
            .reason
            .contains("duplicate device_id aaa"));
        assert!(selection.skipped[0]
            .reason
            .contains("/sync/host-a/aaa/test.db"));
    }

    #[test]
    fn select_remote_dbs_prefers_sync_db_over_test_db_in_same_folder() {
        // When both sync.db and test.db are present in the same device folder
        // (e.g. during an in-progress migration), sync.db must win regardless
        // of file size. test.db is the legacy name; sync.db is authoritative.
        let sync_db = super::RemoteDb {
            hostname: "host-a".into(),
            device_id: "aaa".into(),
            path: std::path::PathBuf::from("/sync/host-a/aaa/sync.db"),
            size: 8, // smaller — but it's the current name
        };
        let test_db = super::RemoteDb {
            hostname: "host-a".into(),
            device_id: "aaa".into(),
            path: std::path::PathBuf::from("/sync/host-a/aaa/test.db"),
            size: 64, // larger — but it's the legacy name
        };
        let selection = super::select_remote_dbs_detailed(
            Path::new("/sync"),
            vec![test_db.clone(), sync_db.clone()],
        );

        assert_eq!(selection.selected.len(), 1, "should collapse to one entry");
        assert_eq!(
            selection.selected[0].path, sync_db.path,
            "sync.db must win over test.db even when test.db is larger"
        );
        assert_eq!(selection.skipped.len(), 1);
        assert_eq!(selection.skipped[0].db.path, test_db.path);
    }

    #[test]
    fn select_remote_dbs_prefers_sync_db_over_a_larger_conflict_copy() {
        for name in [
            "sync.sync-conflict-20261220-101010-ABCDEFG.db",
            "sync (desktop's conflicted copy 2026-12-20).db",
        ] {
            let db = |name: &str, size| super::RemoteDb {
                hostname: "host-a".into(),
                device_id: "aaa".into(),
                path: std::path::Path::new("/sync/aaa").join(name),
                size,
            };
            let selection = super::select_remote_dbs_detailed(
                Path::new("/sync"),
                vec![db(name, 64), db("sync.db", 8)],
            );
            assert_eq!(selection.selected, vec![db("sync.db", 8)], "{name}");
            assert_eq!(selection.skipped.len(), 1);
        }
    }

    #[test]
    fn select_remote_dbs_keeps_larger_db_across_folders() {
        // The sync.db preference is folder-local: a small sync.db in one device
        // folder must not shadow a larger test.db in the same device's other
        // folder. Previously a comparator mixing folder and size had no total
        // order, so discovery order could flip the winner (#800).
        let small_sync = super::RemoteDb {
            hostname: "host-a".into(),
            device_id: "aaa".into(),
            path: std::path::PathBuf::from("/sync/host-a/poco/aaa/sync.db"),
            size: 8,
        };
        let large_test = super::RemoteDb {
            hostname: "host-a-old".into(),
            device_id: "aaa".into(),
            path: std::path::PathBuf::from("/sync/host-a-old/POCO F8 Ultra/aaa/test.db"),
            size: 64,
        };
        let selection = super::select_remote_dbs_detailed(
            Path::new("/sync"),
            vec![small_sync.clone(), large_test.clone()],
        );

        assert_eq!(selection.selected.len(), 1);
        assert_eq!(
            selection.selected[0].path, large_test.path,
            "the larger test.db in a different folder must win"
        );
        assert_eq!(selection.skipped.len(), 1);
        assert_eq!(selection.skipped[0].db.path, small_sync.path);
    }

    #[test]
    fn select_db_paths_keeps_largest_per_device_id() {
        let root = temp_sync_root();
        let large = write_remote_db(&root, "poco_f8_ultra", "device-1", 64);
        write_remote_db(&root, "POCO F8 Ultra", "device-1", 8);
        let other = write_remote_db(&root, "other-host", "device-2", 16);
        let listed = super::list_remote_dbs(&root)
            .unwrap()
            .into_iter()
            .map(|d| d.path)
            .collect();
        let selected = super::select_db_paths_by_device_id(listed);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(selected.len(), 2);
        assert!(selected.contains(&large));
        assert!(selected.contains(&other));
    }

    #[test]
    fn list_remote_dbs_skips_dot_directories() {
        // `.stversions` / `.git` look like host folders to a 3-level walk.
        // Trash Can versioning can put a `.db` at a shallow path under them
        // (ActivityWatch/aw-server-rust#689).
        let root = temp_sync_root();
        let real = write_remote_db(&root, "poco_f8_ultra", "device-1", 64);
        write_remote_db(&root, ".stversions", "device-1", 128);
        write_remote_db(&root, ".git", "objects", 8);
        let hidden_device = root.join("poco_f8_ultra").join(".stfolder").join("test.db");
        fs::create_dir_all(hidden_device.parent().unwrap()).unwrap();
        fs::write(&hidden_device, vec![0u8; 4]).unwrap();

        let listed = super::list_remote_dbs(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, real);
    }

    #[test]
    fn find_remotes_skips_dot_directories() {
        // 2-level layout: `{root}/{device_id}/test.db`. A Syncthing Trash Can
        // folder at `{root}/.stversions/test.db` is the same depth and would
        // otherwise look like a peer.
        let root = temp_sync_root();
        let real_dir = root.join("device-1");
        fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("test.db");
        fs::write(&real, vec![0u8; 16]).unwrap();
        let stversions = root.join(".stversions");
        fs::create_dir_all(&stversions).unwrap();
        let junk = stversions.join("test.db");
        fs::write(&junk, vec![0u8; 32]).unwrap();

        let remotes = super::find_remotes(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(remotes, vec![real]);
        assert!(!remotes.iter().any(|p| p == &junk));
    }

    #[cfg(unix)]
    #[test]
    fn find_remotes_skips_unreadable_host_dir_instead_of_aborting() {
        // aw-server-rust#712 P1: an unreadable 2-level host dir must not
        // abort discovery of the other, readable peers.
        use std::os::unix::fs::PermissionsExt;

        let root = temp_sync_root();
        let good_dir = root.join("device-1");
        fs::create_dir_all(&good_dir).unwrap();
        let good = good_dir.join("test.db");
        fs::write(&good, vec![0u8; 16]).unwrap();

        let locked_dir = root.join("device-2");
        fs::create_dir_all(&locked_dir).unwrap();
        fs::write(locked_dir.join("test.db"), vec![0u8; 16]).unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();

        // Root (and some CI containers) can traverse a directory regardless
        // of its mode bits, which would make the assertion below false. Skip
        // rather than assert a permission the process can't actually be
        // denied, instead of assuming a fixed non-root environment.
        if fs::read_dir(&locked_dir).is_ok() {
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
            fs::remove_dir_all(&root).unwrap();
            eprintln!(
                "skipping find_remotes_skips_unreadable_host_dir_instead_of_aborting: \
                 process can read a mode 0o000 directory (running as root?)"
            );
            return;
        }

        let result = super::find_remotes(&root);

        // Restore permissions before cleanup, else remove_dir_all fails.
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(&root).unwrap();

        let remotes = result.expect("unreadable peer dir must not abort discovery");
        assert_eq!(remotes, vec![good]);
    }
}

/// A peer database discovered under `{sync_root}/{hostname}/{device_id}/*.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteDb {
    pub hostname: String,
    pub device_id: String,
    pub path: PathBuf,
    pub size: u64,
}

/// List every `{hostname}/{device_id}/*.db` under `sync_root`.
///
/// Returns device_id and file size so callers can collapse duplicate folders
/// for one device before importing. Only the outer `sync_root` read_dir
/// propagates; inner failures (one bad host or device directory) are logged
/// and skipped so a single inaccessible peer does not abort discovery of all
/// others.
///
/// 3-level-only by design. This is the `pull_all` walker. A leftover 2-level
/// root db (`{sync_root}/{device_id}/test.db`, no hostname folder) is **not**
/// a pull candidate. That is the correct outcome: the 1.19 GB root orphan
/// from ActivityWatch/aw-server-rust#682 must never be imported by a peer.
/// Do not "fix" this by broadening the walk — the advanced `sync_run` path
/// still uses [`find_remotes`] (2-level, relative to whatever directory it
/// is given). Two walkers, two code paths; that is intentional.
///
/// Dot-directories (`.git`, `.stfolder`, `.stversions`) are skipped. They
/// are not host folders, and because I/O errors propagate, an unreadable
/// entry under one of them would abort the whole pass
/// (ActivityWatch/aw-server-rust#689).
pub(crate) fn list_remote_dbs(sync_root: &Path) -> std::io::Result<Vec<RemoteDb>> {
    let mut dbs = Vec::new();
    if !sync_root.exists() {
        return Ok(dbs);
    }
    // The outer read_dir propagates: if sync_root itself is unreadable the
    // caller should know. Inner failures (one bad host or device directory)
    // are logged and skipped so a single inaccessible peer does not abort
    // discovery of all others.
    for host_ent in fs::read_dir(sync_root)? {
        let host_ent = match host_ent {
            Ok(e) => e,
            Err(e) => {
                warn!("list_remote_dbs: skipping unreadable entry in {sync_root:?}: {e}");
                continue;
            }
        };
        let host_path = host_ent.path();
        if !host_path.is_dir() || is_dot_dir(&host_path) {
            continue;
        }
        let Some(hostname) = host_ent.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let device_iter = match fs::read_dir(&host_path) {
            Ok(it) => it,
            Err(e) => {
                warn!("list_remote_dbs: cannot read host dir {host_path:?}: {e}");
                continue;
            }
        };
        for device_ent in device_iter {
            let device_ent = match device_ent {
                Ok(e) => e,
                Err(e) => {
                    warn!("list_remote_dbs: skipping unreadable entry in {host_path:?}: {e}");
                    continue;
                }
            };
            let device_path = device_ent.path();
            if !device_path.is_dir() || is_dot_dir(&device_path) {
                continue;
            }
            let Some(device_id) = device_ent.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let file_iter = match fs::read_dir(&device_path) {
                Ok(it) => it,
                Err(e) => {
                    warn!("list_remote_dbs: cannot read device dir {device_path:?}: {e}");
                    continue;
                }
            };
            for file_ent in file_iter {
                let file_ent = match file_ent {
                    Ok(e) => e,
                    Err(e) => {
                        warn!("list_remote_dbs: skipping unreadable entry in {device_path:?}: {e}");
                        continue;
                    }
                };
                let path = file_ent.path();
                if !(path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("db")) {
                    continue;
                }
                let size = file_ent.metadata().map(|m| m.len()).unwrap_or(0);
                dbs.push(RemoteDb {
                    hostname: hostname.clone(),
                    device_id: device_id.clone(),
                    path,
                    size,
                });
            }
        }
    }
    Ok(dbs)
}

/// A remote that `select_remote_dbs_detailed` chose not to import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkippedRemote {
    pub db: RemoteDb,
    pub reason: String,
}

/// Selected remotes plus the duplicates that were dropped.
#[derive(Debug, Clone, Default)]
pub(crate) struct RemoteSelection {
    pub selected: Vec<RemoteDb>,
    pub skipped: Vec<SkippedRemote>,
}

/// Keep one database per `device_id`, preferring the largest file.
///
/// A hostname change (or sanitization) can leave the same device writing under
/// two folder names. Importing both is unsafe: provenance is derived from the
/// bucket hostname, so both land in the same destination bucket, and resume
/// then silently drops the older history. See ActivityWatch/aw-server-rust#683.
pub(crate) fn select_remote_dbs_by_device_id(dbs: Vec<RemoteDb>) -> Vec<RemoteDb> {
    select_remote_dbs(dbs, |_, _, _| {}).selected
}

/// Index of the database to import among `(path, size)` candidates.
///
/// `sync.db` is the only name a device writes, so within one folder it is
/// authoritative. Anything beside it is the legacy `test.db` (briefly, during
/// the compat rename) or a file syncer's conflict copy, such as
/// `sync.sync-conflict-20261220-101010-ABCDEFG.db`, which never gets new events.
/// Those are dropped *before* any cross-folder size comparison; across folders the original "largest wins"
/// rule is preserved. Filtering first yields a stable total order instead of a
/// comparator with cycles, and stops a same-folder `sync.db` from shadowing a
/// larger peer in another folder. See ActivityWatch/aw-server-rust#800.
pub(crate) fn select_best_candidate(candidates: &[(PathBuf, u64)]) -> Option<usize> {
    let shadowed = |path: &Path| -> bool {
        if path.file_name().and_then(|f| f.to_str()) == Some("sync.db") {
            return false;
        }
        let Some(dir) = path.parent() else {
            return false;
        };
        candidates.iter().any(|(other, _)| {
            other.parent() == Some(dir)
                && other.file_name().and_then(|f| f.to_str()) == Some("sync.db")
        })
    };

    candidates
        .iter()
        .enumerate()
        .filter(|(_, (path, _))| !shadowed(path))
        .max_by(|(_, (a_path, a_size)), (_, (b_path, b_size))| {
            a_size.cmp(b_size).then_with(|| b_path.cmp(a_path))
        })
        .map(|(i, _)| i)
}

type DuplicateChoices = BTreeMap<String, Vec<PathBuf>>;
static LAST_SELECTIONS: Mutex<BTreeMap<PathBuf, DuplicateChoices>> = Mutex::new(BTreeMap::new());

/// Same collapse as [`select_remote_dbs_by_device_id`], but keeps the losers
/// so a `SyncReport` can record `PeerOutcome::Skipped`, and logs them.
/// `scope` identifies the folder whose complete discovery snapshot `dbs` holds.
pub(crate) fn select_remote_dbs_detailed(scope: &Path, dbs: Vec<RemoteDb>) -> RemoteSelection {
    let mut last = LAST_SELECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    let choices = last.entry(scope.to_path_buf()).or_default();
    let present: HashSet<_> = dbs.iter().map(|db| db.device_id.as_str()).collect();
    choices.retain(|device_id, _| present.contains(device_id.as_str()));
    drop(last);
    select_remote_dbs(dbs, |device_id, winner, losers| {
        log_selection(scope, device_id, winner, losers)
    })
}

/// `on_selection` gets each device ID, the database in use and any duplicates.
fn select_remote_dbs(
    dbs: Vec<RemoteDb>,
    on_selection: impl Fn(&str, &RemoteDb, &[RemoteDb]),
) -> RemoteSelection {
    let mut by_device: HashMap<String, Vec<RemoteDb>> = HashMap::new();
    for db in dbs {
        by_device.entry(db.device_id.clone()).or_default().push(db);
    }

    let mut selected = Vec::with_capacity(by_device.len());
    let mut skipped = Vec::new();
    for (device_id, mut group) in by_device {
        let candidates: Vec<(PathBuf, u64)> =
            group.iter().map(|d| (d.path.clone(), d.size)).collect();
        let winner_idx = select_best_candidate(&candidates).expect("device_id group is non-empty");
        let winner = group.swap_remove(winner_idx);
        let losers: Vec<RemoteDb> = group;
        // Observe single-database choices too, so a resolved duplicate can
        // warn again if its old folder returns on a later pass.
        on_selection(&device_id, &winner, &losers);
        if !losers.is_empty() {
            for db in losers {
                let reason = format!(
                    "duplicate device_id {device_id}; kept {}",
                    winner.path.display()
                );
                skipped.push(SkippedRemote { db, reason });
            }
        }
        selected.push(winner);
    }
    selected.sort_by(|a, b| {
        a.hostname
            .cmp(&b.hostname)
            .then_with(|| a.device_id.cmp(&b.device_id))
            .then_with(|| a.path.cmp(&b.path))
    });
    skipped.sort_by(|a, b| a.db.path.cmp(&b.db.path));
    RemoteSelection { selected, skipped }
}

fn log_selection(scope: &Path, device_id: &str, winner: &RemoteDb, losers: &[RemoteDb]) {
    let changed = selection_changed(scope, device_id, winner, losers);
    if losers.is_empty() {
        return;
    }
    let level = if changed {
        log::Level::Warn
    } else {
        log::Level::Debug
    };
    let skip_paths: Vec<String> = losers
        .iter()
        .map(|d| format!("{} ({} bytes)", d.path.display(), d.size))
        .collect();
    log!(
        level,
        "device_id {device_id} has {} databases; using {} ({} bytes), skipping: {:?}",
        losers.len() + 1,
        winner.path.display(),
        winner.size,
        skip_paths
    );
}

/// Whether this process last chose differently among this device's databases.
///
/// The daemon chooses again on every pass, and saying so once is enough. Sizes
/// don't count: the database in use grows all the time.
fn selection_changed(
    scope: &Path,
    device_id: &str,
    winner: &RemoteDb,
    losers: &[RemoteDb],
) -> bool {
    let mut paths: Vec<PathBuf> = losers.iter().map(|d| d.path.clone()).collect();
    paths.sort_unstable();
    paths.insert(0, winner.path.clone());
    let mut scopes = LAST_SELECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    let last = scopes.entry(scope.to_path_buf()).or_default();
    if losers.is_empty() {
        return last.remove(device_id).is_some();
    }
    if last.get(device_id) == Some(&paths) {
        return false;
    }
    last.insert(device_id.to_string(), paths);
    true
}

/// 2-level walker: `{sync_directory}/{x}/*.db`.
///
/// Callers pass different roots:
/// - `sync_wrapper::pull` passes a host folder, so this finds
///   `{host}/{device_id}/*.db`
/// - advanced `sync_run` against the sync root finds the legacy
///   `{device_id}/*.db` layout
///
/// Do not broaden this to 3-level at the sync root. That would make a
/// pull import the leftover root orphan from #682. Default-daemon pull
/// is [`list_remote_dbs`] (3-level-only), not this function.
///
/// Only the outer `sync_directory` read_dir propagates (a panic here aborts
/// the app on Android, ActivityWatch/aw-android#220); inner failures (one
/// bad host or device directory) are logged and skipped so a single
/// inaccessible peer does not abort discovery of all others — matching
/// [`list_remote_dbs`]'s per-peer error isolation.
///
/// Dot-directories are skipped for the same reason as [`list_remote_dbs`]
/// (ActivityWatch/aw-server-rust#689). A Syncthing Trash Can layout can
/// place `{sync}/.stversions/*.db` shallow enough to be a 2-level "peer".
fn find_remotes(sync_directory: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut dbs = Vec::new();
    for entry in fs::read_dir(sync_directory)? {
        let hostdir = match entry {
            Ok(e) => e.path(),
            Err(e) => {
                warn!("find_remotes: skipping unreadable entry in {sync_directory:?}: {e}");
                continue;
            }
        };
        if !hostdir.is_dir() || is_dot_dir(&hostdir) {
            continue;
        }
        let device_iter = match fs::read_dir(&hostdir) {
            Ok(it) => it,
            Err(e) => {
                warn!("find_remotes: skipping unreadable host dir {hostdir:?}: {e}");
                continue;
            }
        };
        for entry in device_iter {
            let path = match entry {
                Ok(e) => e.path(),
                Err(e) => {
                    warn!("find_remotes: skipping unreadable entry in {hostdir:?}: {e}");
                    continue;
                }
            };
            if path.extension().unwrap_or_else(|| OsStr::new("")) == "db" {
                dbs.push(path);
            }
        }
    }
    Ok(dbs)
}

/// Returns a list of all remotes, excluding local ones.
///
/// Duplicate folders for one `device_id` are collapsed to the largest db so
/// resume-from-newest cannot silently drop history (aw-server-rust#683).
pub fn find_remotes_nonlocal(
    sync_directory: &Path,
    device_id: &str,
    sync_db: Option<&PathBuf>,
) -> std::io::Result<Vec<PathBuf>> {
    Ok(
        find_remotes_nonlocal_selection(sync_directory, device_id, sync_db)?
            .selected
            .into_iter()
            .map(|d| d.path)
            .collect(),
    )
}

/// Same as [`find_remotes_nonlocal`], plus the duplicate-device_id skips.
pub(crate) fn find_remotes_nonlocal_selection(
    sync_directory: &Path,
    device_id: &str,
    sync_db: Option<&PathBuf>,
) -> std::io::Result<RemoteSelection> {
    find_remotes_nonlocal_dbs(sync_directory, device_id, sync_db)
        .map(|dbs| select_remote_dbs_detailed(sync_directory, dbs))
}

/// Same as [`find_remotes_nonlocal`], before choosing one database per device.
pub(crate) fn find_remotes_nonlocal_dbs(
    sync_directory: &Path,
    device_id: &str,
    sync_db: Option<&PathBuf>,
) -> std::io::Result<Vec<RemoteDb>> {
    let remotes_all = find_remotes(sync_directory)?;
    let filtered: Vec<PathBuf> = remotes_all
        .into_iter()
        // Filter out own remote
        .filter(|path| !path.to_string_lossy().contains(device_id))
        // If sync_db is Some, return only remotes in that path
        .filter(|path| {
            if let Some(sync_db) = sync_db {
                path.starts_with(sync_db)
            } else {
                true
            }
        })
        .collect();
    Ok(paths_to_remote_dbs(filtered))
}

/// A unique suffix for test temp paths: process id, time, and a per-process counter.
/// The clock alone isn't enough: macOS reports time in microseconds, so tests running in
/// parallel could get the same name and delete each other's files.
#[cfg(test)]
pub(crate) fn unique_test_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Collapse `{…}/{device_id}/*.db` paths to the largest file per device_id.
#[cfg(test)]
fn select_db_paths_by_device_id(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    select_remote_dbs(paths_to_remote_dbs(paths), |_, _, _| {})
        .selected
        .into_iter()
        .map(|d| d.path)
        .collect()
}

fn paths_to_remote_dbs(paths: Vec<PathBuf>) -> Vec<RemoteDb> {
    paths
        .into_iter()
        .filter_map(|path| {
            let device_id = path.parent()?.file_name()?.to_str()?.to_string();
            let hostname = path
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            Some(RemoteDb {
                hostname,
                device_id,
                path,
                size,
            })
        })
        .collect()
}

/// How a database sits in the sync folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncLayout {
    TwoLevel,
    ThreeLevel,
}

impl SyncLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncLayout::TwoLevel => "2-level",
            SyncLayout::ThreeLevel => "3-level",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncEntryKind {
    Peer,
    OwnStaging,
    Unrecognised,
}

impl SyncEntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncEntryKind::Peer => "peer",
            SyncEntryKind::OwnStaging => "own-staging",
            SyncEntryKind::Unrecognised => "unrecognised",
        }
    }
}

/// One filesystem entry in the sync directory, classified without opening sqlite.
#[derive(Debug, Clone)]
pub struct SyncDirEntry {
    pub path: PathBuf,
    pub db_path: Option<PathBuf>,
    pub db_size: Option<u64>,
    pub layout: Option<SyncLayout>,
    pub kind: SyncEntryKind,
    pub hostname_folder: Option<String>,
    pub device_id: Option<String>,
    /// Why this path is not a pull remote (own staging, junk, empty folder).
    pub not_visible_to_daemon: Option<String>,
}

impl SyncDirEntry {
    pub fn diagnostic_line(&self) -> String {
        self.format_diagnostic(true)
    }

    // File growth is not a discovery change. Status keeps the size column,
    // but repeated daemon warnings describe only the layout and paths.
    fn discovery_line(&self) -> String {
        self.format_diagnostic(false)
    }

    fn format_diagnostic(&self, include_size: bool) -> String {
        let size = if include_size {
            format!(
                "  {}",
                self.db_size
                    .map(format_bytes)
                    .unwrap_or_else(|| "-".to_string())
            )
        } else {
            String::new()
        };
        let layout = self.layout.map(|l| l.as_str()).unwrap_or("-");
        let mut line = format!(
            "  [{:<12} {layout}] {}{size}",
            self.kind.as_str(),
            self.path.display()
        );
        if let Some(reason) = &self.not_visible_to_daemon {
            line.push_str(&format!("\n    not pulled: {reason}"));
        }
        line
    }
}

/// Classify the sync folder for `aw-sync status` and empty-pull warnings.
///
/// 3-level databases come from [`list_remote_dbs`] + [`select_remote_dbs_by_device_id`]
/// — the same pair `pull_all` uses — so duplicate-`device_id` "not pulled" reasons
/// match the pull path. Status-only overlay on top of that list: 2-level leftovers,
/// unrecognised files/dirs, own-staging vs peer, [`SyncLayout`].
///
/// Does not open sqlite files and does not create directories. `local_device_id`
/// is used to tell own staging copies from peers; pass `None` when unknown.
pub fn scan_sync_dir(
    sync_directory: &Path,
    local_device_id: Option<&str>,
) -> std::io::Result<Vec<SyncDirEntry>> {
    let remotes = list_remote_dbs(sync_directory)?;
    let selected = select_remote_dbs_by_device_id(remotes.clone());
    let selected_paths: HashSet<PathBuf> = selected.into_iter().map(|d| d.path).collect();
    let remote_paths: HashSet<PathBuf> = remotes.iter().map(|d| d.path.clone()).collect();
    let known_hosts: HashSet<String> = remotes.iter().map(|d| d.hostname.clone()).collect();

    let mut entries: Vec<SyncDirEntry> = remotes
        .into_iter()
        .map(|db| remote_db_to_entry(db, local_device_id, &selected_paths))
        .collect();

    if sync_directory.exists() {
        let (children, _) =
            take_dir_listing(fs::read_dir(sync_directory)?, sync_directory, &mut entries);
        for child in children {
            let path = child.path();
            if path.is_file() {
                entries.push(file_at_root(path));
                continue;
            }
            if !path.is_dir() || is_dot_dir(&path) {
                continue;
            }
            let name = file_name_string(&path);
            if name.as_ref().is_some_and(|n| known_hosts.contains(n)) {
                // Host folder already walked by list_remote_dbs. Pick up
                // leftover 2-level *.db files and unreadable device dirs
                // skipped by that walk, without duplicating readable peers.
                let files = match fs::read_dir(&path) {
                    Ok(it) => it,
                    Err(e) => {
                        entries.push(unreadable_dir(path, &e));
                        continue;
                    }
                };
                let (files, _) = take_dir_listing(files, &path, &mut entries);
                for file in files {
                    let fp = file.path();
                    if fp.is_dir() && !is_dot_dir(&fp) {
                        probe_dir_listing(fs::read_dir(&fp), &fp, &mut entries);
                    } else if fp.is_file()
                        && fp.extension().unwrap_or_else(|| OsStr::new("")) == "db"
                        && !remote_paths.contains(&fp)
                    {
                        entries.push(db_entry(
                            &fp,
                            SyncLayout::TwoLevel,
                            None,
                            name.clone(),
                            local_device_id,
                            None,
                        )?);
                    }
                }
                continue;
            }
            classify_top_dir(&path, local_device_id, &mut entries)?;
        }
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn remote_db_to_entry(
    db: RemoteDb,
    local_device_id: Option<&str>,
    selected_paths: &HashSet<PathBuf>,
) -> SyncDirEntry {
    let own = local_device_id == Some(db.device_id.as_str());
    let not_visible = if own {
        Some("own device_id, excluded from pull".to_string())
    } else if !selected_paths.contains(&db.path) {
        Some(format!(
            "duplicate device_id {}; pull takes one db per device: sync.db before other files \
             in its folder, then the largest (ActivityWatch/aw-server-rust#683)",
            db.device_id
        ))
    } else {
        None
    };
    SyncDirEntry {
        path: db.path.clone(),
        db_path: Some(db.path),
        db_size: Some(db.size),
        layout: Some(SyncLayout::ThreeLevel),
        kind: if own {
            SyncEntryKind::OwnStaging
        } else {
            SyncEntryKind::Peer
        },
        hostname_folder: Some(db.hostname),
        device_id: Some(db.device_id),
        not_visible_to_daemon: not_visible,
    }
}

fn file_at_root(path: PathBuf) -> SyncDirEntry {
    let is_db = path.extension().unwrap_or_else(|| OsStr::new("")) == "db";
    let db_size = fs::metadata(&path).ok().map(|m| m.len());
    SyncDirEntry {
        db_path: is_db.then(|| path.clone()),
        db_size: is_db.then_some(db_size).flatten(),
        layout: None,
        kind: SyncEntryKind::Unrecognised,
        hostname_folder: None,
        device_id: None,
        not_visible_to_daemon: Some(if is_db {
            "database at sync root; expected {device_id}/*.db or {hostname}/{device_id}/*.db"
                .to_string()
        } else {
            "not a database".to_string()
        }),
        path,
    }
}

/// A directory the scan could not read (permissions, or removed mid-scan).
///
/// Listed instead of aborting so `aw-sync status` still reports every other
/// entry, matching how [`list_remote_dbs`] skips unreadable peers
/// (ActivityWatch/aw-server-rust#929).
fn unreadable_dir(path: PathBuf, err: &std::io::Error) -> SyncDirEntry {
    SyncDirEntry {
        path,
        db_path: None,
        db_size: None,
        layout: None,
        kind: SyncEntryKind::Unrecognised,
        hostname_folder: None,
        device_id: None,
        not_visible_to_daemon: Some(format!("cannot read directory: {err}")),
    }
}

/// Check a known device directory without duplicating its discovered databases.
fn probe_dir_listing<T>(
    listing: std::io::Result<impl IntoIterator<Item = std::io::Result<T>>>,
    dir: &Path,
    entries: &mut Vec<SyncDirEntry>,
) {
    match listing {
        Ok(items) => {
            for item in items {
                if let Err(e) = item {
                    entries.push(unreadable_dir(dir.to_path_buf(), &e));
                    break;
                }
            }
        }
        Err(e) => entries.push(unreadable_dir(dir.to_path_buf(), &e)),
    }
}

/// Collect directory entries until the iterator ends or hits an I/O error.
///
/// On error, log it, push [`unreadable_dir`] for `dir`, and stop. Linux
/// `ReadDir` ends the stream after the first iteration error, so `.flatten()`
/// would drop that error *and* every later name — `classify_top_dir` then
/// reports "directory with no database". Returns `(entries, listing_completed)`.
fn take_dir_listing<T>(
    iter: impl IntoIterator<Item = std::io::Result<T>>,
    dir: &Path,
    entries: &mut Vec<SyncDirEntry>,
) -> (Vec<T>, bool) {
    let mut out = Vec::new();
    for child in iter {
        match child {
            Ok(e) => out.push(e),
            Err(e) => {
                warn!("scan_sync_dir: listing error in {dir:?}: {e}");
                entries.push(unreadable_dir(dir.to_path_buf(), &e));
                return (out, false);
            }
        }
    }
    (out, true)
}

fn classify_top_dir(
    dir: &Path,
    local_device_id: Option<&str>,
    entries: &mut Vec<SyncDirEntry>,
) -> std::io::Result<()> {
    let top_name = file_name_string(dir);
    let mut db_files = Vec::new();
    let mut subdirs = Vec::new();
    let children = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) => {
            entries.push(unreadable_dir(dir.to_path_buf(), &e));
            return Ok(());
        }
    };
    let (children, listing_ok) = take_dir_listing(children, dir, entries);
    for child in children {
        let path = child.path();
        if path.is_dir() {
            subdirs.push(path);
        } else if path.extension().unwrap_or_else(|| OsStr::new("")) == "db" {
            db_files.push(path);
        }
    }

    for db in &db_files {
        entries.push(db_entry(
            db,
            SyncLayout::TwoLevel,
            None,
            top_name.clone(),
            local_device_id,
            None,
        )?);
    }

    let mut found_three_level = false;
    for sub in &subdirs {
        let device_id = file_name_string(sub);
        let mut sub_dbs = Vec::new();
        let children = match fs::read_dir(sub) {
            Ok(it) => it,
            Err(e) => {
                entries.push(unreadable_dir(sub.clone(), &e));
                continue;
            }
        };
        let (children, sub_listing_ok) = take_dir_listing(children, sub, entries);
        for child in children {
            let path = child.path();
            if path.extension().unwrap_or_else(|| OsStr::new("")) == "db" {
                sub_dbs.push(path);
            }
        }
        if sub_dbs.is_empty() {
            if sub_listing_ok {
                entries.push(SyncDirEntry {
                    path: sub.clone(),
                    db_path: None,
                    db_size: None,
                    layout: Some(SyncLayout::ThreeLevel),
                    kind: SyncEntryKind::Unrecognised,
                    hostname_folder: top_name.clone(),
                    device_id,
                    not_visible_to_daemon: Some(
                        "hostname/device_id folder with no .db".to_string(),
                    ),
                });
            }
            continue;
        }
        found_three_level = true;
        for db in sub_dbs {
            entries.push(db_entry(
                &db,
                SyncLayout::ThreeLevel,
                top_name.clone(),
                device_id.clone(),
                local_device_id,
                None,
            )?);
        }
    }

    if listing_ok && db_files.is_empty() && !found_three_level && subdirs.is_empty() {
        entries.push(SyncDirEntry {
            path: dir.to_path_buf(),
            db_path: None,
            db_size: None,
            layout: None,
            kind: SyncEntryKind::Unrecognised,
            hostname_folder: None,
            device_id: top_name,
            not_visible_to_daemon: Some("directory with no database".to_string()),
        });
    }
    Ok(())
}

fn db_entry(
    db: &Path,
    layout: SyncLayout,
    hostname_folder: Option<String>,
    device_id: Option<String>,
    local_device_id: Option<&str>,
    not_visible_to_daemon: Option<String>,
) -> std::io::Result<SyncDirEntry> {
    let db_size = fs::metadata(db).ok().map(|m| m.len());
    let own = match (local_device_id, device_id.as_deref()) {
        (Some(local), Some(did)) => local == did,
        (Some(local), None) => db.to_string_lossy().contains(local),
        _ => false,
    };
    let mut not_visible = not_visible_to_daemon;
    if own && not_visible.is_none() {
        not_visible = Some("own device_id, excluded from pull".to_string());
    }
    Ok(SyncDirEntry {
        path: db.to_path_buf(),
        db_path: Some(db.to_path_buf()),
        db_size,
        layout: Some(layout),
        kind: if own {
            SyncEntryKind::OwnStaging
        } else {
            SyncEntryKind::Peer
        },
        hostname_folder,
        device_id,
        not_visible_to_daemon: not_visible,
    })
}

fn file_name_string(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
}

/// Syncthing (`.stfolder`, `.stversions`), git, and similar metadata dirs
/// are not host folders. Walking them is wasted I/O and, because the
/// walkers propagate I/O errors, an unreadable entry under one of them
/// aborts the whole pass (ActivityWatch/aw-server-rust#689).
fn is_dot_dir(path: &Path) -> bool {
    // `to_string_lossy` (not `to_str`) so a non-UTF8 dot-directory name is
    // still recognized: the leading `.` is valid ASCII and survives lossy
    // conversion even when later bytes are replaced.
    path.file_name()
        .map(|n| n.to_string_lossy())
        .is_some_and(|n| n.starts_with('.'))
}

pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Warn-lines for a pull that found no remotes, missed peers, or could not scan directories.
///
/// `local_device_id` is `None` when the local server was not contacted
/// (`pull_all` must not `get_info()` — that call has a 120s HTTP timeout).
/// Empty string is treated as unknown: `Some("")` is not unclassified, it
/// makes `path.contains("")` true and leftover 2-level own staging look like
/// a peer that pull failed to select.
pub fn pull_discovery_warnings(
    sync_directory: &Path,
    local_device_id: Option<&str>,
    found_remotes: &[PathBuf],
) -> Vec<String> {
    let local_device_id = local_device_id.filter(|s| !s.is_empty());
    let scan = match scan_sync_dir(sync_directory, local_device_id) {
        Ok(entries) => entries,
        Err(e) => {
            return vec![format!(
                "Could not scan sync dir {}: {e}",
                sync_directory.display()
            )]
        }
    };

    let mut lines = Vec::new();
    let found: std::collections::HashSet<&PathBuf> = found_remotes.iter().collect();
    let missed: Vec<&SyncDirEntry> = scan
        .iter()
        .filter(|e| {
            if e.kind != SyncEntryKind::Peer {
                return false;
            }
            let Some(path) = e.db_path.as_ref() else {
                return false;
            };
            if found.contains(path) {
                return false;
            }
            // Without a local id, 2-level leftovers cannot be told from own
            // staging (`{sync_root}/{device_id}/test.db`). `pull_all` also
            // never selects 2-level, so calling them "unselected peers" is
            // a false diagnostic. Known local id keeps the mixed-layout
            // warning for a real 2-level *peer*.
            if local_device_id.is_none() && e.layout == Some(SyncLayout::TwoLevel) {
                return false;
            }
            true
        })
        .collect();

    if found_remotes.is_empty() {
        lines.push(format!(
            "Found 0 remote db files to pull from {}. \
             Zero peers in a configured sync dir is usually a layout or setup problem, not a no-op.",
            sync_directory.display()
        ));
        if scan.is_empty() {
            lines.push(
                "  (sync directory is empty aside from what this process creates)".to_string(),
            );
        } else {
            for entry in &scan {
                lines.push(entry.discovery_line());
            }
        }
    } else {
        // With no remotes, the full scan above already includes read errors.
        // A successful partial pull must not hide directories we could not scan.
        let unreadable: Vec<_> = scan
            .iter()
            .filter(|e| {
                e.not_visible_to_daemon
                    .as_deref()
                    .is_some_and(|reason| reason.starts_with("cannot read directory:"))
            })
            .collect();
        if !unreadable.is_empty() {
            lines.push(format!(
                "Could not scan {} directory(s); peers there may have been skipped:",
                unreadable.len()
            ));
            for entry in unreadable {
                lines.push(entry.discovery_line());
            }
        }
        if !missed.is_empty() {
            lines.push(format!(
                "Found {} peer db(s) that pull did not select:",
                missed.len()
            ));
            for entry in missed {
                lines.push(entry.discovery_line());
            }
        }
    }

    let mut by_device: std::collections::BTreeMap<String, Vec<&SyncDirEntry>> =
        std::collections::BTreeMap::new();
    for entry in scan
        .iter()
        .filter(|e| e.device_id.is_some() && e.db_path.is_some())
    {
        if let Some(did) = &entry.device_id {
            by_device.entry(did.clone()).or_default().push(entry);
        }
    }
    for (did, group) in by_device {
        if group.len() > 1 {
            let folders: Vec<String> = group
                .iter()
                .map(|e| {
                    e.hostname_folder
                        .clone()
                        .unwrap_or_else(|| e.path.display().to_string())
                })
                .collect();
            lines.push(format!(
                "device_id {did} appears under {} folders: {} — pulling both can truncate history (see ActivityWatch/aw-server-rust#683)",
                group.len(),
                folders.join(", ")
            ));
        }
    }

    lines
}

/// Read-only peek at a peer sqlite file (bucket hostname, counts, newest event).
///
/// Opens like a pull does (`immutable=1`): with `SQLITE_OPEN_READ_ONLY` alone,
/// SQLite creates `-wal`/`-shm` next to a WAL database and can't remove them
/// again, so a doctor command would leave files in other devices' folders. Only
/// when a `-wal` is already there is it opened normally, to see what is in it.
#[cfg(feature = "cli")]
#[derive(Debug, Clone)]
pub struct DbInspect {
    pub hostname: Option<String>,
    pub bucket_count: usize,
    pub event_count: i64,
    pub newest_event: Option<chrono::DateTime<chrono::Utc>>,
    pub buckets: Vec<BucketInspect>,
}

#[cfg(feature = "cli")]
#[derive(Debug, Clone)]
pub struct BucketInspect {
    pub id: String,
    pub event_count: i64,
}

#[cfg(feature = "cli")]
pub fn inspect_sync_db(path: &Path) -> Result<DbInspect, String> {
    use rusqlite::{Connection, OpenFlags};

    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let conn = match path.to_str() {
        Some(p) if !Path::new(&wal).exists() => Connection::open_with_flags(
            aw_datastore::sqlite_readonly_uri(p),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        ),
        _ => Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY),
    }
    .map_err(|e| format!("failed to open {} read-only: {e}", path.display()))?;

    let mut stmt = conn
        .prepare(
            "SELECT buckets.name, buckets.hostname,
                    COUNT(events.id),
                    MAX(events.endtime)
             FROM buckets
             LEFT JOIN events ON events.bucketrow = buckets.id
             GROUP BY buckets.id",
        )
        .map_err(|e| format!("schema query failed on {}: {e}", path.display()))?;

    let rows = stmt
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let hostname: String = row.get(1)?;
            let events: i64 = row.get(2)?;
            let last_ns: Option<i64> = row.get(3)?;
            Ok((id, hostname, events, last_ns))
        })
        .map_err(|e| e.to_string())?;

    let mut buckets = Vec::new();
    let mut hostname = None;
    let mut event_count = 0i64;
    let mut newest_ns: Option<i64> = None;
    for row in rows {
        let (id, host, events, last_ns) = row.map_err(|e| e.to_string())?;
        event_count += events;
        if hostname.is_none() && !host.is_empty() && host != "unknown" {
            hostname = Some(host.clone());
        }
        if let Some(ns) = last_ns {
            newest_ns = Some(newest_ns.map_or(ns, |cur| cur.max(ns)));
        }
        buckets.push(BucketInspect {
            id,
            event_count: events,
        });
    }

    Ok(DbInspect {
        hostname,
        bucket_count: buckets.len(),
        event_count,
        newest_event: newest_ns.and_then(ns_to_datetime),
        buckets,
    })
}

#[cfg(feature = "cli")]
fn ns_to_datetime(ns: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    let seconds = ns / 1_000_000_000;
    let subnanos = (ns % 1_000_000_000) as u32;
    chrono::DateTime::from_timestamp(seconds, subnanos)
}

#[cfg(all(test, not(target_os = "android")))]
mod scan_tests {
    use super::*;
    use std::fs;

    fn temp_sync_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "aw-sync-scan-{}",
            crate::util::unique_test_suffix(),
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn touch_db(path: &Path, size: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![0u8; size]).unwrap();
    }

    #[test]
    fn classifies_both_layouts_and_flags_duplicate_device_id() {
        let root = temp_sync_dir();
        let local = "d7bc68e7-aaaa-bbbb-cccc-dddddddddddd";
        let peer = "41662faa-aaaa-bbbb-cccc-dddddddddddd";

        touch_db(&root.join(local).join("test.db"), 64);
        touch_db(&root.join("poco_f8_ultra").join(peer).join("test.db"), 273);
        touch_db(&root.join("POCO F8 Ultra").join(peer).join("test.db"), 9);
        fs::write(root.join("readme.txt"), "noise").unwrap();

        let scan = scan_sync_dir(&root, Some(local)).unwrap();
        let kinds: Vec<_> = scan.iter().map(|e| (e.kind, e.layout)).collect();
        assert!(
            kinds
                .iter()
                .any(|(k, l)| *k == SyncEntryKind::OwnStaging && *l == Some(SyncLayout::TwoLevel)),
            "own 2-level staging: {kinds:?}"
        );
        let three_level_peers: Vec<_> = scan
            .iter()
            .filter(|e| e.kind == SyncEntryKind::Peer && e.layout == Some(SyncLayout::ThreeLevel))
            .collect();
        assert_eq!(three_level_peers.len(), 2);
        let kept: Vec<_> = three_level_peers
            .iter()
            .filter(|e| e.not_visible_to_daemon.is_none())
            .collect();
        let skipped: Vec<_> = three_level_peers
            .iter()
            .filter(|e| e.not_visible_to_daemon.is_some())
            .collect();
        assert_eq!(
            kept.len(),
            1,
            "pull-equivalent winner: {three_level_peers:?}"
        );
        assert_eq!(skipped.len(), 1);
        assert_eq!(kept[0].db_size, Some(273));
        assert!(
            skipped[0]
                .not_visible_to_daemon
                .as_ref()
                .is_some_and(|s| s.contains("duplicate device_id")),
            "skipped duplicate must use the pull selector: {skipped:?}"
        );

        let warnings = pull_discovery_warnings(&root, Some(local), &[]);
        let joined = warnings.join("\n");
        assert!(
            joined.contains("Found 0 remote db files"),
            "empty-pull warning: {joined}"
        );
        assert!(
            joined.contains("3-level"),
            "must list 3-level peers in the dump: {joined}"
        );
        assert!(
            joined.contains(peer),
            "must name the duplicated device_id: {joined}"
        );
        assert!(
            joined.contains("appears under 2 folders"),
            "duplicate device_id warning: {joined}"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn status_keeps_the_same_duplicate_winner_as_pull() {
        let root = temp_sync_dir();
        let local = "local-device";
        let peer = "peer-device";
        touch_db(&root.join("poco_f8_ultra").join(peer).join("test.db"), 273);
        touch_db(&root.join("POCO F8 Ultra").join(peer).join("test.db"), 9);

        let remotes = list_remote_dbs(&root).unwrap();
        let selected = select_remote_dbs_by_device_id(remotes);
        let winner = selected
            .iter()
            .find(|d| d.device_id == peer)
            .expect("pull selector keeps one db for the peer");

        let scan = scan_sync_dir(&root, Some(local)).unwrap();
        let kept: Vec<_> = scan
            .iter()
            .filter(|e| {
                e.kind == SyncEntryKind::Peer
                    && e.layout == Some(SyncLayout::ThreeLevel)
                    && e.not_visible_to_daemon.is_none()
            })
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].db_path.as_ref(), Some(&winner.path));
        assert_eq!(kept[0].db_size, Some(winner.size));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn two_level_peer_is_selected_when_found() {
        let root = temp_sync_dir();
        let local = "local-device";
        let peer = "peer-device";
        touch_db(&root.join(peer).join("test.db"), 8);

        let scan = scan_sync_dir(&root, Some(local)).unwrap();
        let peer_entry = scan
            .iter()
            .find(|e| e.kind == SyncEntryKind::Peer)
            .expect("peer");
        assert_eq!(peer_entry.layout, Some(SyncLayout::TwoLevel));
        assert!(peer_entry.not_visible_to_daemon.is_none());

        let found = vec![root.join(peer).join("test.db")];
        let warnings = pull_discovery_warnings(&root, Some(local), &found);
        assert!(
            warnings
                .iter()
                .all(|l| !l.contains("Found 0 remote db files")),
            "should not warn about empty remotes when a 2-level peer was found: {warnings:?}"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unknown_local_id_does_not_report_two_level_leftover_as_unselected_peer() {
        // Mixed layout: leftover 2-level own staging (pre-#685) plus a
        // 3-level peer that pull_all selected. Passing "" used to classify
        // the leftover as Peer and warn "pull did not select".
        let root = temp_sync_dir();
        let local = "local-device";
        let peer = "peer-device";
        touch_db(&root.join(local).join("test.db"), 64);
        let peer_db = root.join("other-host").join(peer).join("test.db");
        touch_db(&peer_db, 273);
        let found = vec![peer_db];

        let unknown = pull_discovery_warnings(&root, None, &found).join("\n");
        assert!(
            !unknown.contains("pull did not select"),
            "unknown local id must not call leftover 2-level own staging a missed peer: {unknown}"
        );
        let empty_str = pull_discovery_warnings(&root, Some(""), &found).join("\n");
        assert!(
            !empty_str.contains("pull did not select"),
            "empty string is unknown, not a match-everything id: {empty_str}"
        );
        let known = pull_discovery_warnings(&root, Some(local), &found).join("\n");
        assert!(
            !known.contains("pull did not select"),
            "known local id classifies 2-level own as OwnStaging: {known}"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn known_device_probe_reports_open_and_iteration_errors_without_duplicating_peers() {
        let dir = PathBuf::from("host-a/dev-x");
        let mut entries = Vec::new();
        let items: Vec<std::io::Result<i32>> = vec![
            Ok(1),
            Err(std::io::Error::from(std::io::ErrorKind::Other)),
            Ok(2),
        ];
        probe_dir_listing(Ok(items), &dir, &mut entries);
        assert_eq!(entries.len(), 1, "mid-listing error must be visible");
        assert_eq!(entries[0].path, dir);
        assert!(entries[0]
            .not_visible_to_daemon
            .as_deref()
            .unwrap()
            .starts_with("cannot read directory:"));

        entries.clear();
        probe_dir_listing(Ok(vec![Ok(1), Ok(2)]), &dir, &mut entries);
        assert!(
            entries.is_empty(),
            "readable peers are already listed by discovery"
        );

        probe_dir_listing::<i32>(
            Err::<Vec<std::io::Result<i32>>, _>(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            )),
            &dir,
            &mut entries,
        );
        assert_eq!(entries.len(), 1, "open error must remain visible");
        assert_eq!(entries[0].path, dir);
    }

    #[test]
    fn take_dir_listing_records_iteration_error_and_keeps_the_prefix() {
        // Mid-listing EIO/ESTALE is what `.flatten()` used to swallow, after
        // which classify_top_dir reported "directory with no database".
        let dir = PathBuf::from("/tmp/aw-sync-listing-err");
        let mut entries = Vec::new();
        let items: Vec<std::io::Result<i32>> =
            vec![Ok(1), Err(std::io::Error::from_raw_os_error(5)), Ok(2)];
        let (got, ok) = take_dir_listing(items, &dir, &mut entries);
        assert_eq!(got, vec![1]);
        assert!(!ok);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, dir);
        assert_eq!(entries[0].kind, SyncEntryKind::Unrecognised);
        let reason = entries[0].not_visible_to_daemon.as_deref().unwrap_or("");
        assert!(reason.starts_with("cannot read directory"), "{reason}");
    }

    #[cfg(unix)]
    #[test]
    fn scan_sync_dir_reports_unreadable_dirs_instead_of_aborting() {
        // aw-server-rust#929: `aw-sync status` must still list the readable
        // peers and name the directory it could not read.
        use std::os::unix::fs::PermissionsExt;

        let root = temp_sync_dir();
        let good = root.join("host-a").join("dev-a").join("sync.db");
        touch_db(&good, 16);
        // Unknown top-level dir (classify_top_dir path).
        let locked_top = root.join("host-b");
        fs::create_dir_all(locked_top.join("dev-b")).unwrap();
        // Device dir inside a 2-level leftover folder (classify_top_dir subdir path).
        let locked_sub = root.join("host-c").join("dev-c");
        fs::create_dir_all(&locked_sub).unwrap();
        // A readable sibling makes host-a a known host; its unreadable
        // device directory must still appear in the status overlay.
        let locked_known = root.join("host-a").join("dev-x");
        fs::create_dir_all(&locked_known).unwrap();
        for dir in [&locked_top, &locked_sub, &locked_known] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
        }

        if fs::read_dir(&locked_top).is_ok() {
            for dir in [&locked_top, &locked_sub, &locked_known] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let _ = fs::remove_dir_all(&root);
            eprintln!("skipping: process can read a mode 0o000 directory (running as root?)");
            return;
        }

        let res = scan_sync_dir(&root, None);
        let partial_pull = pull_discovery_warnings(&root, None, std::slice::from_ref(&good));
        let empty_pull = pull_discovery_warnings(&root, None, &[]);

        for dir in [&locked_top, &locked_sub, &locked_known] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = fs::remove_dir_all(&root);
        let entries = res.expect("one unreadable directory aborted the whole scan");
        assert!(entries
            .iter()
            .any(|e| e.db_path.as_deref() == Some(good.as_path())));
        for dir in [&locked_top, &locked_sub, &locked_known] {
            let entry = entries
                .iter()
                .find(|e| &e.path == dir)
                .unwrap_or_else(|| panic!("no entry for unreadable {dir:?}: {entries:?}"));
            assert_eq!(entry.kind, SyncEntryKind::Unrecognised);
            assert!(entry.db_path.is_none());
            let reason = entry.not_visible_to_daemon.as_deref().unwrap_or("");
            assert!(reason.starts_with("cannot read directory"), "{reason}");
            for warnings in [&partial_pull, &empty_pull] {
                let diagnostics: Vec<_> = warnings
                    .iter()
                    .filter(|line| line.contains(dir.to_str().unwrap()))
                    .collect();
                assert_eq!(diagnostics.len(), 1, "{dir:?}: {warnings:?}");
                assert!(diagnostics[0].contains("cannot read directory"));
            }
        }
        assert_eq!(
            partial_pull.first().map(String::as_str),
            Some("Could not scan 3 directory(s); peers there may have been skipped:"),
            "partial pull needs a heading for its read errors: {partial_pull:?}"
        );
        assert!(
            !partial_pull
                .iter()
                .any(|line| line.contains(good.to_str().unwrap())),
            "selected peer must not be reported as missed: {partial_pull:?}"
        );
    }

    #[test]
    fn scan_sync_dir_skips_dot_directories() {
        let root = temp_sync_dir();
        let peer = "peer-device";
        touch_db(&root.join("poco_f8_ultra").join(peer).join("test.db"), 16);
        touch_db(&root.join(".stversions").join(peer).join("test.db"), 64);
        fs::create_dir_all(root.join(".stfolder")).unwrap();
        fs::create_dir_all(root.join(".git").join("objects")).unwrap();

        let scan = scan_sync_dir(&root, Some("local-device")).unwrap();
        let _ = fs::remove_dir_all(&root);

        assert!(
            scan.iter().all(|e| e
                .path
                .components()
                .all(|c| c.as_os_str().to_str().is_none_or(|s| !s.starts_with('.')))),
            "dot-dirs must not appear as sync entries: {scan:?}"
        );
        assert_eq!(scan.len(), 1);
        assert_eq!(scan[0].kind, SyncEntryKind::Peer);
    }

    #[cfg(feature = "cli")]
    #[test]
    fn inspect_sync_db_leaves_no_files_beside_a_wal_database() {
        let root = temp_sync_dir();
        fs::create_dir_all(&root).unwrap();
        let db_path = root.join("sync.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE buckets (id INTEGER PRIMARY KEY, name TEXT, hostname TEXT);
             CREATE TABLE events (id INTEGER PRIMARY KEY, bucketrow INTEGER, endtime INTEGER);",
        )
        .unwrap();
        conn.close().unwrap();

        inspect_sync_db(&db_path).unwrap();

        let names: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["sync.db"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(feature = "cli")]
    #[test]
    fn inspect_sync_db_reads_hostname_and_newest_event() {
        let root = temp_sync_dir();
        let db_path = root.join("peer").join("test.db");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        {
            use rusqlite::Connection;
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE buckets (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT UNIQUE NOT NULL,
                    type TEXT NOT NULL,
                    client TEXT NOT NULL,
                    hostname TEXT NOT NULL,
                    created TEXT NOT NULL,
                    data TEXT NOT NULL DEFAULT '{}'
                );
                CREATE TABLE events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    bucketrow INTEGER NOT NULL,
                    starttime INTEGER NOT NULL,
                    endtime INTEGER NOT NULL,
                    data TEXT NOT NULL
                );
                INSERT INTO buckets (name, type, client, hostname, created, data)
                    VALUES ('aw-watcher-android', 'currentwindow', 'aw-android',
                            'POCO F8 Ultra', '2021-01-01T00:00:00Z', '{}');
                INSERT INTO events (bucketrow, starttime, endtime, data)
                    VALUES (1, 1000000000, 2000000000, '{}');",
            )
            .unwrap();
        }

        let info = inspect_sync_db(&db_path).unwrap();
        assert_eq!(info.hostname.as_deref(), Some("POCO F8 Ultra"));
        assert_eq!(info.bucket_count, 1);
        assert_eq!(info.event_count, 1);
        assert!(info.newest_event.is_some());

        let _ = fs::remove_dir_all(root);
    }
}
