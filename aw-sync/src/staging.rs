//! Reset and repair of this device's own push staging database.
//!
//! The staging db under `{sync_root}/{hostname}/{device_id}/` is derived data:
//! the local datastore is the source of truth and the next push rebuilds it.
//! Dropping it is how a device discards copies written by older pushes (the
//! pre-ActivityWatch/aw-server-rust#713 boundary duplicates, see
//! ActivityWatch/aw-android#296) without deduping a peer-visible file in place.
//! It is also why a damaged one can be replaced: nothing is lost with it.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Staging db names a push may have written: `test.db` historically, `sync.db`
/// once the staging rename lands. Both are removed so the reset stays correct
/// on either side of that rename.
const STAGING_DB_NAMES: [&str; 2] = ["test.db", "sync.db"];

/// SQLite sidecars, removed before the main file so a failure part-way never
/// leaves a WAL that a freshly created db would pick up.
const SIDECAR_SUFFIXES: [&str; 2] = ["-wal", "-shm"];

/// Between the name of a damaged staging db and the time it was moved aside.
/// The result doesn't end in `.db`, so no device takes it for a database.
const DAMAGED_INFIX: &str = ".damaged-";

/// `name` must be exactly one ordinary path component: no separators, `.`,
/// `..`, root, or prefix. Anything else could steer the reset out of the
/// device's own directory.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn single_component(name: &str, what: &str) -> Result<(), String> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(c)), None) if c == name => Ok(()),
        _ => Err(format!(
            "refusing to reset staging: invalid {what} {name:?}"
        )),
    }
}

fn remove_if_present(path: &Path, removed: &mut Vec<PathBuf>) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => {
            removed.push(path.to_path_buf());
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to remove {}: {e}", path.display())),
    }
}

/// Move this device's own staging db out of the way if it is damaged, so that
/// the push writes a new one. Without this the device never publishes again,
/// while everything else goes on working (a crash, a full disk or a file
/// syncer can leave a file that is cut short).
///
/// `own_dir` must be the directory of this device: a damaged file of another
/// device is that device's to replace. `thorough` reads the whole file, for
/// after a push that failed. Returns what happened, for the log and the report.
pub(crate) fn set_aside_damaged(own_dir: &Path, thorough: bool) -> Option<String> {
    // The one a push uses: `sync.db`, or a `test.db` it is about to rename.
    let db = ["sync.db", "test.db"]
        .map(|name| own_dir.join(name))
        .into_iter()
        .find(|db| db.is_file())?;
    let damage = match aw_datastore::find_damage(db.to_str()?, thorough) {
        Ok(damage) => damage?,
        Err(e) => {
            // Locked or not readable. The push says so if it is still true.
            debug!("Not replacing {}: {e:?}", db.display());
            return None;
        }
    };
    Some(match move_aside(own_dir, &db) {
        Ok(copy) => format!(
            "this device's own sync file {} was damaged ({damage}). It was moved to {}, and a \
             new one is written from the local database",
            db.display(),
            copy.display()
        ),
        Err(e) => format!(
            "this device's own sync file {} is damaged ({damage}), and moving it aside failed: \
             {e}. Other devices get nothing new from this one until it is deleted",
            db.display()
        ),
    })
}

/// Only the newest copy is kept, so that a folder on a failing disk doesn't
/// fill up with them, here and on every other device.
fn move_aside(own_dir: &Path, db: &Path) -> io::Result<PathBuf> {
    move_aside_with(own_dir, db, &mut |from, to| {
        retry_briefly(|| fs::rename(from, to))
    })
}

fn move_aside_with(
    own_dir: &Path,
    db: &Path,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let older = damaged_copies_of(own_dir, db);
    let time = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let with_suffix = |path: &Path, suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let copy = with_suffix(db, &format!("{DAMAGED_INFIX}{time}"));

    // The WAL first: a new db must never find the one of the damaged file. A
    // legacy `test.db` whose migration was interrupted has had its sidecars moved
    // to `sync.db` already, and the new db would find those just the same.
    let mut sidecars = vec![(db.to_path_buf(), "")];
    let sync_db = own_dir.join("sync.db");
    if db.ends_with("test.db") && !sync_db.exists() {
        sidecars.push((sync_db, "-sync"));
    }
    // Each step is tried again for a moment: the datastore's worker acks its
    // close before it drops the connection, and on Windows a file that is still
    // open cannot be moved.
    let mut moved_wals: Vec<(PathBuf, PathBuf)> = Vec::new();
    let outcome = (|| -> io::Result<()> {
        for (base, tag) in sidecars {
            let wal = with_suffix(&base, "-wal");
            let wal_copy = with_suffix(&copy, &format!("{tag}-wal"));
            match fs::metadata(&wal) {
                Ok(m) if m.len() > 0 => {
                    rename(&wal, &wal_copy)?;
                    moved_wals.push((wal, wal_copy));
                }
                _ => retry_briefly(|| {
                    remove_if_present(&wal, &mut Vec::new()).map_err(io::Error::other)
                })?,
            }
            retry_briefly(|| {
                remove_if_present(&with_suffix(&base, "-shm"), &mut Vec::new())
                    .map_err(io::Error::other)
            })?;
        }
        rename(db, &copy)
    })();
    if let Err(e) = outcome {
        // Put the WALs back. On their own they hold committed frames of a file
        // that is still in place; the next pass reads a copy's WAL only next to
        // its copy, so it would delete these as stale orphans and the frames
        // would be gone for good.
        for (wal, wal_copy) in moved_wals {
            if let Err(back) = rename(&wal_copy, &wal) {
                warn!(
                    "Could not put {} back after moving {} aside failed: {back}",
                    wal.display(),
                    db.display()
                );
            }
        }
        return Err(e);
    }

    // A `test.db` next to `sync.db` is kept for the user to look at. Alone, the
    // next push would take it over, so leave an empty database in the place.
    // The move already succeeded, so a failure here must not read as "moving
    // it aside failed"; say what will happen instead.
    if db.ends_with("sync.db") && own_dir.join("test.db").exists() {
        if let Err(e) = fs::File::create(db) {
            warn!(
                "Moved the damaged file aside, but could not leave an empty {} so the kept \
                 test.db is not taken over: {e}",
                db.display()
            );
        }
    }

    // Without the copy itself, nor its WAL, should the clock have been set back.
    for path in older.into_iter().filter(|p| !is_copy_or_wal(p, &copy)) {
        if let Err(e) = fs::remove_file(&path) {
            warn!("Could not remove {}: {e}", path.display());
        }
    }
    Ok(copy)
}

/// The damaged copies of `db` in its directory, oldest first.
///
/// A copy of the other staging name (`test.db.damaged-*` while `sync.db` is the
/// one being repaired) belongs to a file that is still in place, so it is not
/// ours to delete.
fn damaged_copies_of(own_dir: &Path, db: &Path) -> Vec<PathBuf> {
    let name = db.file_name().unwrap_or_default().to_string_lossy();
    let prefix = format!("{name}{DAMAGED_INFIX}");
    damaged_copies(own_dir)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .collect()
}

/// `Path::starts_with` compares whole components, so it would not see `<copy>-wal`.
fn is_copy_or_wal(path: &Path, copy: &Path) -> bool {
    path.to_string_lossy().starts_with(&*copy.to_string_lossy())
}

/// Try a file operation again for up to a second while it fails.
fn retry_briefly<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const TRIES: u32 = 10;
    let mut tries = 1;
    loop {
        match op() {
            Err(_) if tries < TRIES => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

/// What [`set_aside_damaged`] left in this device's own directory.
pub(crate) fn damaged_copies(own_dir: &Path) -> Vec<PathBuf> {
    let Ok(files) = fs::read_dir(own_dir) else {
        return Vec::new();
    };
    let mut copies: Vec<PathBuf> = files
        .flatten()
        .filter(|file| {
            let name = file.file_name();
            let name = name.to_string_lossy();
            STAGING_DB_NAMES
                .iter()
                .any(|db| name.starts_with(&format!("{db}{DAMAGED_INFIX}")))
        })
        .map(|file| file.path())
        .collect();
    copies.sort();
    copies
}

/// Delete the staging db files in `{sync_root}/{hostname}/{device_id}/`.
///
/// Only this device's own directory is touched: peer directories, other device
/// ids under the same hostname, and any non-staging file are left alone. The
/// resolved directory must lie under `sync_root` after symlinks are resolved.
/// A missing directory or file is not an error, so repeating the reset is a
/// no-op. Returns the paths that were removed.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn reset_own_staging(
    sync_root: &Path,
    hostname: &str,
    device_id: &str,
) -> Result<Vec<PathBuf>, String> {
    single_component(hostname, "hostname")?;
    single_component(device_id, "device id")?;

    let device_dir = sync_root.join(hostname).join(device_id);
    // Only a missing dir means "nothing to reset". `Path::exists` also returns
    // false on permission errors, which would let the caller record a reset
    // that never happened.
    match fs::metadata(&device_dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("failed to inspect {}: {e}", device_dir.display())),
    }

    let root = sync_root
        .canonicalize()
        .map_err(|e| format!("failed to resolve sync dir {}: {e}", sync_root.display()))?;
    let dir = device_dir
        .canonicalize()
        .map_err(|e| format!("failed to resolve {}: {e}", device_dir.display()))?;
    if !dir.starts_with(&root) || dir == root {
        return Err(format!(
            "refusing to reset staging: {} resolves outside sync dir {}",
            device_dir.display(),
            root.display()
        ));
    }

    let mut removed = Vec::new();
    for name in STAGING_DB_NAMES {
        for suffix in SIDECAR_SUFFIXES {
            remove_if_present(&dir.join(format!("{name}{suffix}")), &mut removed)?;
        }
        remove_if_present(&dir.join(name), &mut removed)?;
    }
    Ok(removed)
}

/// Read this device's id without creating one.
///
/// `aw_server::device_id::get_device_id` writes a fresh id when the file is
/// missing, which here would point the reset at a directory no push ever
/// wrote. A missing or empty id is therefore an error, not a new id.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn read_device_id(data_dir: &Path) -> Result<String, String> {
    let path = data_dir.join("device_id");
    let id = fs::read_to_string(&path)
        .map_err(|e| format!("failed to read device id from {}: {e}", path.display()))?;
    // Not trimmed: push names the staging dir after the id exactly as
    // `get_device_id` returns it, so the reset must use the same bytes.
    if id.trim().is_empty() {
        return Err(format!("device id file {} is empty", path.display()));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
    }

    #[test]
    fn removes_own_staging_and_sidecars_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let own = root.join("phone").join("dev-a");
        for f in [
            "test.db",
            "test.db-wal",
            "test.db-shm",
            "sync.db",
            "sync.db-wal",
        ] {
            touch(&own.join(f));
        }
        let unrelated = own.join("notes.txt");
        touch(&unrelated);
        // Same hostname, different device id (e.g. a second phone of the same model).
        let sibling = root.join("phone").join("dev-b").join("test.db");
        touch(&sibling);
        let peer = root.join("desktop").join("dev-c").join("test.db");
        touch(&peer);

        let removed = reset_own_staging(root, "phone", "dev-a").unwrap();

        assert_eq!(removed.len(), 5);
        for f in [
            "test.db",
            "test.db-wal",
            "test.db-shm",
            "sync.db",
            "sync.db-wal",
        ] {
            assert!(!own.join(f).exists(), "{f} should be removed");
        }
        assert!(unrelated.exists());
        assert!(sibling.exists());
        assert!(peer.exists());
    }

    /// A device directory with a closed staging db of about 50 kB.
    fn own_dir_with_db(root: &Path) -> (PathBuf, PathBuf) {
        let dir = root.join("dev-a");
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("sync.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE events (data TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
             INSERT INTO events SELECT printf('%0100d', i) FROM n;",
        )
        .unwrap();
        conn.close().unwrap();
        (dir, db)
    }

    #[test]
    fn a_damaged_own_file_is_moved_aside() {
        for damage in ["cut", "cut to a few bytes", "zeros", "garbage"] {
            let tmp = tempfile::tempdir().unwrap();
            let (dir, db) = own_dir_with_db(tmp.path());
            let whole = fs::read(&db).unwrap();
            assert!(whole.len() > 20_000);
            let content = match damage {
                "cut" => whole[..9000].to_vec(),
                "cut to a few bytes" => whole[..50].to_vec(),
                "zeros" => vec![0; whole.len()],
                _ => vec![7; whole.len()],
            };
            fs::write(&db, &content).unwrap();
            fs::write(dir.join("sync.db-wal"), b"of the damaged file").unwrap();
            let peer = tmp.path().join("dev-b").join("sync.db");
            fs::create_dir_all(peer.parent().unwrap()).unwrap();
            fs::write(&peer, &content).unwrap();

            let message = set_aside_damaged(&dir, false).expect(damage);

            assert!(message.contains("was damaged"), "{damage}: {message}");
            assert!(!db.exists() && !dir.join("sync.db-wal").exists());
            let copies = damaged_copies(&dir);
            assert_eq!(copies.len(), 2, "{damage}: {copies:?}");
            assert_eq!(fs::read(&copies[0]).unwrap(), content);
            assert!(copies[1].to_string_lossy().ends_with("-wal"));
            assert_eq!(fs::read(&peer).unwrap(), content, "not ours to touch");
            assert_eq!(set_aside_damaged(&dir, false), None);
        }
    }

    /// An older copy that has the new copy's name must not take the new copy's
    /// WAL with it (`Path::starts_with` only matches the exact path).
    #[test]
    fn the_cleanup_spares_the_wal_of_the_new_copy() {
        let copy = Path::new("/own/sync.db.damaged-20260101T000000.000Z");
        let wal = Path::new("/own/sync.db.damaged-20260101T000000.000Z-wal");
        let older = Path::new("/own/sync.db.damaged-20250101T000000.000Z");
        assert!(is_copy_or_wal(copy, copy) && is_copy_or_wal(wal, copy));
        assert!(!is_copy_or_wal(older, copy));
        assert!(!is_copy_or_wal(
            Path::new("/own/sync.db.damaged-20250101T000000.000Z-wal"),
            copy
        ));
    }

    /// An interrupted migration left `test.db` with the WAL of `sync.db`: the new
    /// `sync.db` must not find that WAL when `test.db` is the damaged one.
    #[test]
    fn the_wal_of_an_interrupted_migration_goes_with_the_damaged_legacy_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        let legacy = dir.join("test.db");
        fs::rename(&db, &legacy).unwrap();
        fs::write(&legacy, [7; 9000]).unwrap();
        fs::write(dir.join("sync.db-wal"), b"of the damaged file").unwrap();
        fs::write(dir.join("sync.db-shm"), b"x").unwrap();

        set_aside_damaged(&dir, false).unwrap();

        assert!(!legacy.exists() && !db.exists());
        assert!(!dir.join("sync.db-wal").exists() && !dir.join("sync.db-shm").exists());
        assert_eq!(damaged_copies(&dir).len(), 2);
    }

    /// A file that is still open for a moment (Windows) does not fail the move.
    #[test]
    fn a_move_that_fails_at_first_is_tried_again() {
        let mut calls = 0;
        let result = retry_briefly(|| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::other("still open"))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.unwrap(), 3);
    }

    /// The WAL is moved before the main file so a new db never finds it. If the
    /// main file cannot be moved (a Windows handle held longer than the
    /// retries), the WAL must go back: the next pass deletes a copy's WAL that
    /// has no copy, and the committed frames it holds would be gone for good.
    #[test]
    fn a_failed_move_puts_the_wal_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        fs::write(&db, [7; 9000]).unwrap();
        fs::write(dir.join("sync.db-wal"), b"committed frames").unwrap();

        let result = move_aside_with(&dir, &db, &mut |from, to| {
            if from == db {
                Err(io::Error::other("still open"))
            } else {
                fs::rename(from, to)
            }
        });

        assert!(result.is_err());
        assert!(db.exists());
        assert_eq!(
            fs::read(dir.join("sync.db-wal")).unwrap(),
            b"committed frames",
            "the WAL of the file still in place must not be left as an orphan copy"
        );
        assert!(
            damaged_copies(&dir).is_empty(),
            "{:?}",
            damaged_copies(&dir)
        );
    }

    #[test]
    fn only_the_newest_damaged_copy_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        let old = "sync.db.damaged-20260101T000000Z";
        touch(&dir.join(old));
        touch(&dir.join(format!("{old}-wal")));
        touch(&dir.join("notes.txt"));
        fs::write(&db, [7; 9000]).unwrap();

        set_aside_damaged(&dir, false).unwrap();

        let copies = damaged_copies(&dir);
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(fs::read(&copies[0]).unwrap(), [7; 9000]);
        assert!(dir.join("notes.txt").exists());
    }

    #[test]
    fn a_kept_copy_of_the_other_name_is_not_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        let kept = dir.join("test.db.damaged-20260101T000000Z");
        touch(&kept);
        fs::write(&db, [7; 9000]).unwrap();

        set_aside_damaged(&dir, false).unwrap();

        assert!(
            kept.exists(),
            "a damaged copy of test.db is not ours to delete when sync.db is repaired"
        );
        assert_eq!(damaged_copies(&dir).len(), 2, "{:?}", damaged_copies(&dir));
    }

    #[test]
    fn a_second_repair_keeps_its_own_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        for content in [[7; 9000], [8; 9000]] {
            fs::write(&db, content).unwrap();
            set_aside_damaged(&dir, false).unwrap();
            let copies = damaged_copies(&dir);
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(fs::read(&copies[0]).unwrap(), content);
        }
    }

    /// Both names present: the push must go on leaving `test.db` alone
    /// (ActivityWatch/aw-server-rust#800).
    #[test]
    fn a_kept_test_db_is_not_taken_over() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        let kept = dir.join("test.db");
        fs::copy(&db, &kept).unwrap();
        let content = fs::read(&kept).unwrap();
        fs::write(&db, [7; 9000]).unwrap();

        set_aside_damaged(&dir, false).unwrap();

        assert_eq!(fs::metadata(&db).unwrap().len(), 0);
        assert_eq!(set_aside_damaged(&dir, true), None, "empty is not damaged");
        assert_eq!(fs::read(&kept).unwrap(), content);
    }

    #[test]
    fn damage_further_in_is_found_by_the_thorough_check() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        let mut content = fs::read(&db).unwrap();
        content[8192..16384].fill(7);
        fs::write(&db, content).unwrap();

        assert_eq!(set_aside_damaged(&dir, false), None);
        assert!(set_aside_damaged(&dir, true).is_some());
        assert!(!db.exists());
    }

    #[test]
    fn what_is_no_damage_stays_where_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        for thorough in [false, true] {
            assert_eq!(
                set_aside_damaged(&tmp.path().join("no-folder"), thorough),
                None
            );
        }

        let (dir, db) = own_dir_with_db(tmp.path());
        assert_eq!(set_aside_damaged(&dir, true), None, "healthy");

        // A pass that was interrupted before its first write.
        let fresh = tmp.path().join("fresh");
        touch(&fresh.join("sync.db"));
        fs::write(fresh.join("sync.db"), b"").unwrap();
        assert_eq!(set_aside_damaged(&fresh, true), None, "empty");

        let other = rusqlite::Connection::open(&db).unwrap();
        other
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; DELETE FROM events;")
            .unwrap();
        assert!(
            aw_datastore::find_damage(db.to_str().unwrap(), false).is_err(),
            "the test must really lock the file"
        );
        assert_eq!(set_aside_damaged(&dir, false), None, "locked");
        other.execute_batch("ROLLBACK").unwrap();
        drop(other);
        assert!(db.exists());
        assert!(damaged_copies(&dir).is_empty());
    }

    /// A permission error is not damage: nothing is reported and nothing is
    /// moved. When the tests run as root a mode-000 file is still readable, so
    /// the error cannot be built there; the assertions then run against a
    /// readable file, and `what_is_no_damage_stays_where_it_is` covers the
    /// unreadable branch with an exclusive lock that root cannot bypass.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_own_file_is_not_damage() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (dir, db) = own_dir_with_db(tmp.path());
        fs::set_permissions(&db, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read(&db).is_err();
        for thorough in [false, true] {
            assert_eq!(
                set_aside_damaged(&dir, thorough),
                None,
                "unreadable={unreadable}, thorough={thorough}"
            );
        }
        assert!(db.exists());
        assert!(damaged_copies(&dir).is_empty());
    }

    #[test]
    fn repeat_and_missing_dir_are_noops() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(reset_own_staging(root, "phone", "dev-a")
            .unwrap()
            .is_empty());

        touch(&root.join("phone").join("dev-a").join("test.db"));
        assert_eq!(reset_own_staging(root, "phone", "dev-a").unwrap().len(), 1);
        assert!(reset_own_staging(root, "phone", "dev-a")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn rejects_path_components_that_escape_the_device_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sync");
        let outside = tmp.path().join("test.db");
        touch(&outside);
        fs::create_dir_all(&root).unwrap();

        for (host, dev) in [
            ("..", "x"),
            ("phone", ".."),
            (".", "."),
            ("phone/dev-a", "x"),
            ("", "dev-a"),
            ("phone", ""),
            ("/etc", "x"),
        ] {
            assert!(
                reset_own_staging(&root, host, dev).is_err(),
                "{host:?}/{dev:?} should be refused"
            );
        }
        assert!(outside.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_device_dir_symlinked_outside_sync_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sync");
        let elsewhere = tmp.path().join("elsewhere");
        touch(&elsewhere.join("test.db"));
        fs::create_dir_all(root.join("phone")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("phone").join("dev-a")).unwrap();

        let err = reset_own_staging(&root, "phone", "dev-a").unwrap_err();
        assert!(err.contains("outside sync dir"), "{err}");
        assert!(elsewhere.join("test.db").exists());
    }

    #[cfg(unix)]
    #[test]
    fn uninspectable_device_dir_is_an_error_not_a_noop() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let host = root.join("phone");
        touch(&host.join("dev-a").join("test.db"));
        fs::set_permissions(&host, fs::Permissions::from_mode(0o000)).unwrap();
        // Root bypasses permission bits, so the check is meaningless there.
        let denied = fs::metadata(host.join("dev-a")).is_err();
        let result = reset_own_staging(root, "phone", "dev-a");
        fs::set_permissions(&host, fs::Permissions::from_mode(0o755)).unwrap();
        if denied {
            assert!(result.is_err(), "{result:?}");
            assert!(host.join("dev-a").join("test.db").exists());
        }
    }

    #[test]
    fn device_id_is_read_not_created() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read_device_id(tmp.path()).is_err());
        assert!(!tmp.path().join("device_id").exists());

        fs::write(tmp.path().join("device_id"), "  ").unwrap();
        assert!(read_device_id(tmp.path()).is_err());

        fs::write(tmp.path().join("device_id"), "dev-a").unwrap();
        assert_eq!(read_device_id(tmp.path()).unwrap(), "dev-a");

        // Returned verbatim, matching `get_device_id` and therefore the push dir.
        fs::write(tmp.path().join("device_id"), "dev-a\n").unwrap();
        assert_eq!(read_device_id(tmp.path()).unwrap(), "dev-a\n");
    }
}
