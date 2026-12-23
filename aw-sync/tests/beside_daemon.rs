//! Which commands work while the daemon runs, started by aw-qt or aw-tauri as a module.
//! Linux only: the directories are redirected with XDG variables.
#![cfg(target_os = "linux")]

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn aw_sync(home: &Path, port: u16, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aw-sync"));
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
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

    let _daemon = Daemon(
        aw_sync(home.path(), port, &["daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    // Commands that write wait for nobody, and say what to do.
    let start = Instant::now();
    loop {
        let sync = run(&["sync"]);
        assert!(!sync.status.success());
        if String::from_utf8_lossy(&sync.stderr).contains("aw-sync is already running") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the daemon didn't take the lock: {sync:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let status = run(&["status"]);
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("sync dir:"));
}
