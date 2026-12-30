//! A recovered database can have events whose bucket is gone. SQLite calls that
//! file sound, so opening it has to say that the events can't be shown.
//!
//! In its own file because it installs a global logger.
use std::sync::Mutex;
use std::time::{Duration, Instant};

use aw_datastore::Datastore;
use aw_models::Event;
use rusqlite::Connection;

static LOGGED: Mutex<Vec<(log::Level, String)>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        let entry = (record.level(), record.args().to_string());
        LOGGED.lock().unwrap().push(entry);
    }
    fn flush(&self) {}
}

fn event(second: i64) -> Event {
    Event {
        id: None,
        timestamp: chrono::DateTime::from_timestamp(1_700_000_000 + second, 0).unwrap(),
        duration: chrono::Duration::seconds(30),
        data: serde_json::Map::new(),
    }
}

/// Wait for the background check that opening a database starts. It logs this
/// line last.
fn wait_for_check() {
    let deadline = Instant::now() + Duration::from_secs(20);
    let passed = || {
        let logged = LOGGED.lock().unwrap();
        logged
            .iter()
            .any(|(_, m)| m.contains("quick_check) passed"))
    };
    while !passed() {
        assert!(Instant::now() < deadline, "the integrity check never ran");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Open and close `path`; return the errors its check logged.
fn errors_on_open(path: &str) -> Vec<String> {
    LOGGED.lock().unwrap().clear();
    let ds = Datastore::new(path.to_string(), false);
    assert_eq!(ds.get_buckets().unwrap().len(), 1);
    wait_for_check();
    ds.close();
    let logged = LOGGED.lock().unwrap();
    let errors = logged.iter().filter(|(l, _)| *l == log::Level::Error);
    errors.map(|(_, m)| m.clone()).collect()
}

#[test]
fn opening_reports_events_whose_bucket_is_missing() {
    log::set_logger(&Capture).unwrap();
    log::set_max_level(log::LevelFilter::Info);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db").to_str().unwrap().to_string();

    let ds = Datastore::new(path.clone(), false);
    for (id, count) in [("kept", 3), ("lost", 5)] {
        let bucket = serde_json::json!({
            "id": id, "type": "t", "client": "c", "hostname": "h"
        });
        ds.create_bucket(&serde_json::from_value(bucket).unwrap())
            .unwrap();
        let events: Vec<_> = (0..count).map(|i| event(i * 60)).collect();
        ds.insert_events(id, &events).unwrap();
    }
    wait_for_check(); // or its line could end the wait for the next one
    ds.close();

    // What `sqlite3 .recover` leaves when the page with the bucket row is lost.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF; DELETE FROM buckets WHERE name = 'lost';")
        .unwrap();
    drop(conn);

    let errors = errors_on_open(&path);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("5 events"), "{errors:?}");
    assert!(errors[0].contains("1 bucket(s)"), "{errors:?}");

    // Reporting leaves the events alone.
    let conn = Connection::open(&path).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 8);

    // With no such events there is nothing to report.
    conn.execute_batch("DELETE FROM events WHERE bucketrow NOT IN (SELECT id FROM buckets);")
        .unwrap();
    drop(conn);
    assert_eq!(errors_on_open(&path), Vec::<String>::new());
}
