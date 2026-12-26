//! A server that can't open its database must stop with an error. It used to
//! keep running: `/info` answered 200 while no event was stored.
#![cfg(unix)]

use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Start the server with `dbpath`, wait for it to exit, and return its exit
/// code and output.
fn run(root: &Path, dbpath: &Path) -> (Option<i32>, String) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let log_path = root.join("server.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_aw-server"))
        .args(["--profile", "cannot-open", "--host", "127.0.0.1"])
        .args(["--port", &port.to_string()])
        .arg("--dbpath")
        .arg(dbpath)
        .arg("--config")
        .arg(root.join("config.toml"))
        .env("HOME", root)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("LOG_LEVEL", "info")
        .env_remove("AW_DB_PASSWORD")
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        sleep(Duration::from_millis(20));
    };
    let output = std::fs::read_to_string(&log_path).unwrap();
    (status.and_then(|s| s.code()), output)
}

fn assert_stops(root: &Path, dbpath: &Path) {
    let (code, output) = run(root, dbpath);
    assert_eq!(code, Some(1), "server did not exit with 1:\n{output}");
    let message = output
        .lines()
        .find(|l| l.contains("Could not open the database"))
        .unwrap_or_else(|| panic!("no message for the user:\n{output}"));
    assert!(message.contains(dbpath.to_str().unwrap()), "{message}");
}

#[test]
fn stops_when_the_folder_does_not_exist() {
    let root = tempfile::tempdir().unwrap();
    assert_stops(root.path(), &root.path().join("missing/events.db"));
}

#[test]
fn stops_when_the_path_is_a_folder() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("folder");
    std::fs::create_dir(&dir).unwrap();
    assert_stops(root.path(), &dir);
}

#[test]
fn stops_when_the_file_is_not_a_database() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("notes.txt");
    let text = "not a database ".repeat(100);
    std::fs::write(&file, &text).unwrap();
    assert_stops(root.path(), &file);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
}

#[test]
fn stops_when_the_database_is_write_protected() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("events.db");
    let datastore = aw_datastore::Datastore::new(file.to_str().unwrap().to_string(), false);
    datastore.get_buckets().unwrap();
    datastore.close();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&file).is_ok() {
        return; // root can write it anyway
    }
    assert_stops(root.path(), &file);
}
