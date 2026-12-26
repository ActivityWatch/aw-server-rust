#![cfg(all(feature = "cli", target_os = "linux"))]

use std::process::{Command, Output};

fn status_with_config(config: Option<&[u8]>, override_dir: Option<&str>) -> Output {
    let root = tempfile::tempdir().unwrap();
    let config_root = root.path().join("config");
    let sync_config = config_root.join("activitywatch/aw-sync");
    std::fs::create_dir_all(&sync_config).unwrap();
    if let Some(content) = config {
        std::fs::write(sync_config.join("config.toml"), content).unwrap();
    }
    // Own the TCP endpoint for the whole child lifetime. Reject connections
    // without reading requests so status sees an unavailable server, and no
    // unrelated local service can receive these requests.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let (stop, stopped) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.shutdown(std::net::Shutdown::Both).unwrap();
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => panic!("test listener failed: {err}"),
        }
        if stopped.recv_timeout(std::time::Duration::from_millis(5))
            != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            break;
        }
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_aw-sync"));
    command
        .args(["--port", &port, "status"])
        .env_remove("AW_SYNC_DIR")
        .env_remove("AW_PROFILE")
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", &config_root)
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"));
    if let Some(dir) = override_dir {
        command.env("AW_SYNC_DIR", dir);
    }
    let output = command.output().unwrap();
    stop.send(()).unwrap();
    server.join().unwrap();
    output
}

#[test]
fn malformed_sync_config_does_not_fall_back_to_home() {
    let output = status_with_config(Some(br#"sync_dir = "D:\Sync\AW""#), None);
    assert!(
        !output.status.success(),
        "malformed config must fail, not select the home default: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("config.toml"), "{error}");
    assert!(error.contains("escape"), "{error}");
}

#[test]
fn empty_env_does_not_hide_malformed_config() {
    let output = status_with_config(Some(br#"sync_dir = "D:\Sync\AW""#), Some(""));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("config.toml"));
}

#[test]
fn explicit_sync_dir_bypasses_malformed_config() {
    let output = status_with_config(Some(br#"sync_dir = "D:\Sync\AW""#), Some("/explicit-sync"));
    assert!(output.status.success(), "{:?}", output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("/explicit-sync"));
}

#[test]
fn missing_sync_config_still_uses_home_default() {
    let output = status_with_config(None, None);
    assert!(output.status.success(), "{:?}", output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("ActivityWatchSync"));
}
