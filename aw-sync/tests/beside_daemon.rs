//! Which commands work while the daemon runs, started by aw-qt or aw-tauri as a module.
//! Linux only: the directories are redirected with XDG variables.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn aw_sync(home: &Path, port: u16, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aw-sync"));
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("LOG_LEVEL", "info")
        .env_remove("AW_PROFILE")
        .env_remove("AW_SYNC_DIR")
        .args(["--port", &port.to_string()])
        .args(args);
    command
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn status_works_while_the_daemon_runs() {
    let home = tempfile::tempdir().unwrap();
    // No server is needed: the daemon retries, and `status` says that it isn't reachable.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let run =
        |args: &[&str]| -> Output { aw_sync(home.path(), port, args).output().expect("aw-sync") };

    let mut daemon = Daemon(
        aw_sync(home.path(), port, &["daemon"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // It writes this line once it holds the lock. If it exits instead, its output ends.
    let mut log = BufReader::new(daemon.0.stdout.take().unwrap()).lines();
    let (sender, started) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(log.any(|line| line.unwrap().contains("Starting daemon")));
        // Keep reading, so that the daemon can go on writing.
        log.for_each(drop);
    });
    assert_eq!(
        started.recv_timeout(Duration::from_secs(60)),
        Ok(true),
        "the daemon didn't start"
    );

    // Commands that write don't wait, and say what to do.
    let sync = run(&["sync"]);
    assert!(!sync.status.success());
    assert!(
        String::from_utf8_lossy(&sync.stderr).contains("aw-sync is already running"),
        "{sync:?}"
    );

    let status = run(&["status"]);
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("sync dir:"));
}
