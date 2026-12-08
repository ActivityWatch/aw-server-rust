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
    // Reserve a local port without serving requests: status must tolerate an
    // offline server, and these tests must never contact an external host.
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port().to_string();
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
    command.output().unwrap()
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
