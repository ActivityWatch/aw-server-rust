//! A write-protected database opens read-only. The datastore says so but keeps
//! serving reads, so an embedder that doesn't ask (aw-tauri, Android) still
//! lets the user browse their history.
#![cfg(unix)]

use aw_datastore::Datastore;
use std::os::unix::fs::PermissionsExt;

#[test]
fn write_protected_database_still_serves_reads() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("events.db");
    let path = file.to_str().unwrap().to_string();
    let ds = Datastore::new(path.clone(), false);
    assert!(ds.wait_until_open());
    assert!(!ds.is_write_protected());
    ds.close();

    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&file).is_ok() {
        return; // root can write it anyway
    }
    let ds = Datastore::new(path, false);
    assert!(ds.wait_until_open());
    assert!(ds.is_write_protected());
    assert!(ds.get_buckets().is_ok());
}
