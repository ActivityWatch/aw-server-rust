//! Writes that are answered before their commit must survive a commit that
//! fails, as on a full disk.

use aw_datastore::Datastore;
use aw_models::{Bucket, Event};
use chrono::{DateTime, Duration};

fn bucket(id: &str, bucket_type: &str) -> Bucket {
    serde_json::from_value(serde_json::json!({
        "id": id, "type": bucket_type, "client": "test", "hostname": "test"
    }))
    .unwrap()
}

fn event(second: i64, title: &str) -> Event {
    Event {
        id: None,
        timestamp: DateTime::from_timestamp(1_700_000_000 + second, 0).unwrap(),
        duration: Duration::zero(),
        data: serde_json::json!({ "title": title })
            .as_object()
            .unwrap()
            .clone(),
    }
}

/// A database with the buckets `watcher` and `timer`, the latter a stopwatch,
/// whose writes wait for the commit. `fault` is added to the schema.
fn faulty_datastore(dir: &tempfile::TempDir, fault: &str) -> Datastore {
    let path = dir.path().join("test.db");
    let path = path.to_str().unwrap().to_owned();
    let ds = Datastore::new(path.clone(), false);
    ds.create_bucket(&bucket("watcher", "test")).unwrap();
    ds.create_bucket(&bucket("timer", "general.stopwatch"))
        .unwrap();
    ds.close();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(fault).unwrap();
    drop(conn);
    Datastore::new(path, false)
}

fn titles(ds: &Datastore, bucket: &str) -> Vec<String> {
    let mut titles: Vec<String> = ds
        .get_events(bucket, None, None, None)
        .unwrap()
        .iter()
        .map(|e| e.data["title"].as_str().unwrap().to_owned())
        .collect();
    titles.sort();
    titles
}

#[test]
fn answered_writes_survive_a_failed_commit() {
    let dir = tempfile::tempdir().unwrap();
    // An event titled "broken" is inserted, but its deferred foreign key
    // fails the COMMIT of the whole batch.
    let ds = faulty_datastore(
        &dir,
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER fail_commit AFTER INSERT ON events WHEN NEW.data LIKE '%broken%'
         BEGIN INSERT INTO child VALUES (1); END;",
    );
    ds.heartbeat("watcher", event(0, "a"), 1.0).unwrap();
    ds.insert_events("watcher", &[event(10, "b")]).unwrap();
    assert!(!ds.writes_failing());
    let error = ds
        .insert_events("timer", &[event(20, "broken")])
        .unwrap_err();
    assert!(
        format!("{error:?}").contains("Failed to commit"),
        "{error:?}"
    );

    assert!(ds.writes_failing());

    // Until a commit succeeds, a write is only answered after its own.
    assert!(ds.heartbeat("watcher", event(30, "broken"), 1.0).is_err());

    ds.heartbeat("watcher", event(40, "c"), 1.0).unwrap();
    assert!(!ds.writes_failing());
    ds.force_commit().unwrap();
    assert_eq!(titles(&ds, "watcher"), ["a", "b", "c"]);
    assert!(titles(&ds, "timer").is_empty());
    // Cached query results may lack the writes saved late.
    assert_eq!(ds.repairs(), 1);
    ds.close();
}

#[test]
fn answered_writes_survive_sqlite_rolling_the_transaction_back() {
    let dir = tempfile::tempdir().unwrap();
    // SQLite does this on some errors, a full disk among them.
    let ds = faulty_datastore(
        &dir,
        "CREATE TRIGGER roll_back BEFORE INSERT ON events WHEN NEW.data LIKE '%broken%'
         BEGIN SELECT RAISE(ROLLBACK, 'injected'); END;",
    );
    ds.heartbeat("watcher", event(0, "a"), 1.0).unwrap();
    assert!(ds.insert_events("watcher", &[event(10, "broken")]).is_err());
    ds.heartbeat("watcher", event(20, "b"), 1.0).unwrap();
    ds.force_commit().unwrap();
    assert_eq!(titles(&ds, "watcher"), ["a", "b"]);
    ds.close();
}

/// A heartbeat dropped by a privacy rule leaves a gap. Writing the batch again
/// has to leave the same gap, and no other.
#[test]
fn writing_again_leaves_the_same_gap_for_a_dropped_heartbeat() {
    let dir = tempfile::tempdir().unwrap();
    let ds = faulty_datastore(
        &dir,
        "CREATE TRIGGER roll_back BEFORE INSERT ON events WHEN NEW.data LIKE '%broken%'
         BEGIN SELECT RAISE(ROLLBACK, 'injected'); END;",
    );
    let rules = r#"[{"enabled":true,"field":"title","pattern":"private","action":"drop"}]"#;
    ds.set_key_value("settings.privacy_filters", rules).unwrap();
    ds.heartbeat("watcher", event(0, "a"), 20.0).unwrap();
    ds.force_commit().unwrap();

    ds.heartbeat("watcher", event(10, "a"), 20.0).unwrap();
    ds.heartbeat("watcher", event(20, "private"), 20.0).unwrap();
    ds.heartbeat("watcher", event(30, "a"), 20.0).unwrap();
    assert!(ds.insert_events("timer", &[event(40, "broken")]).is_err());
    ds.force_commit().unwrap();
    // Merges with the event at 30, so the gap is not left a second time.
    ds.heartbeat("watcher", event(40, "a"), 20.0).unwrap();

    let mut spans: Vec<(i64, i64)> = ds
        .get_events("watcher", None, None, None)
        .unwrap()
        .iter()
        .map(|e| {
            let start = e.timestamp.timestamp() - 1_700_000_000;
            (start, start + e.duration.num_seconds())
        })
        .collect();
    spans.sort();
    assert_eq!(spans, [(0, 10), (30, 40)]);
    ds.close();
}

#[test]
fn an_import_that_rolls_the_transaction_back_neither_loses_nor_repeats_events() {
    let dir = tempfile::tempdir().unwrap();
    let ds = faulty_datastore(
        &dir,
        "CREATE TRIGGER roll_back BEFORE INSERT ON events WHEN NEW.data LIKE '%broken%'
         BEGIN SELECT RAISE(ROLLBACK, 'injected'); END;",
    );
    ds.insert_events("watcher", &[event(0, "a")]).unwrap();
    let imported = ds.create_bucket_with_events(bucket("new", "test"), vec![event(10, "broken")]);
    assert!(imported.is_err());
    ds.insert_events("watcher", &[event(20, "b")]).unwrap();
    ds.force_commit().unwrap();
    assert_eq!(titles(&ds, "watcher"), ["a", "b"]);
    assert!(!ds.get_buckets().unwrap().contains_key("new"));
    ds.close();
}

#[test]
fn a_commit_that_writes_nothing_does_not_end_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    let ds = faulty_datastore(
        &dir,
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER fail_commit AFTER INSERT ON events WHEN NEW.data LIKE '%broken%'
         BEGIN INSERT INTO child VALUES (1); END;",
    );
    assert!(ds.insert_events("timer", &[event(0, "broken")]).is_err());
    // An empty commit works on a full disk too, and a query asks for one.
    ds.force_commit().unwrap();
    assert!(ds.writes_failing());
    assert!(ds.heartbeat("watcher", event(10, "broken"), 1.0).is_err());
    ds.close();
}

const ROLL_BACK_BROKEN: &str =
    "CREATE TRIGGER roll_back BEFORE INSERT ON events WHEN NEW.data LIKE '%broken%'
     BEGIN SELECT RAISE(ROLLBACK, 'injected'); END;";

/// A request too large to keep a copy of has to wait for its commit, also when
/// privacy rules leave few of its events.
#[test]
fn a_large_insert_that_is_mostly_filtered_survives_a_failed_commit() {
    let dir = tempfile::tempdir().unwrap();
    let ds = faulty_datastore(&dir, ROLL_BACK_BROKEN);
    let rules = r#"[{"enabled":true,"field":"title","pattern":"private","action":"drop"}]"#;
    ds.set_key_value("settings.privacy_filters", rules).unwrap();
    let mut events: Vec<Event> = (0..150).map(|i| event(i, "private")).collect();
    events.push(event(200, "a"));
    ds.insert_events("watcher", &events).unwrap();
    assert!(ds.insert_events("timer", &[event(300, "broken")]).is_err());
    ds.insert_events("timer", &[event(310, "b")]).unwrap();
    assert_eq!(titles(&ds, "watcher"), ["a"]);
    ds.close();
}

/// After the clock went back, the event being extended is not the latest one.
#[test]
fn writing_again_extends_the_same_event_after_the_clock_went_back() {
    let dir = tempfile::tempdir().unwrap();
    let ds = faulty_datastore(&dir, ROLL_BACK_BROKEN);
    ds.heartbeat("watcher", event(1000, "a"), 20.0).unwrap();
    ds.heartbeat("watcher", event(10, "a"), 20.0).unwrap();
    ds.force_commit().unwrap();
    ds.heartbeat("watcher", event(20, "a"), 20.0).unwrap();
    assert!(ds.insert_events("timer", &[event(30, "broken")]).is_err());
    ds.insert_events("timer", &[event(40, "b")]).unwrap();

    let mut spans: Vec<(i64, i64)> = ds
        .get_events("watcher", None, None, None)
        .unwrap()
        .iter()
        .map(|e| {
            (
                e.timestamp.timestamp() - 1_700_000_000,
                e.duration.num_seconds(),
            )
        })
        .collect();
    spans.sort();
    assert_eq!(spans, [(10, 10), (1000, 0)]);
    ds.close();
}

#[test]
fn close_ends_the_worker_while_writes_still_fail() {
    let dir = tempfile::tempdir().unwrap();
    // Every insert fails from a moment on, also when written again.
    let full_at = chrono::Utc::now().timestamp() + 4;
    let ds = faulty_datastore(
        &dir,
        &format!(
            "CREATE TRIGGER roll_back BEFORE INSERT ON events
             WHEN CAST(strftime('%s', 'now') AS INTEGER) >= {full_at}
             BEGIN SELECT RAISE(ROLLBACK, 'injected'); END;"
        ),
    );
    ds.heartbeat("watcher", event(0, "a"), 1.0).unwrap();
    // A second more: on Windows, SQLite's clock can be a few milliseconds behind chrono's.
    while chrono::Utc::now().timestamp() <= full_at {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(ds.insert_events("timer", &[event(10, "b")]).is_err());
    assert!(ds.writes_failing());
    ds.close();
    assert!(ds.get_buckets().is_err(), "the worker still runs");
}
