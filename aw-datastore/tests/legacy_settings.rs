//! Moving from the Python aw-server: the first start must bring the user's
//! settings (`settings.json`) along with the events.
//!
//! This sets `HOME` and the XDG variables, which are process-global, so keep
//! this file to a single test (each integration test file is its own process).

// Windows resolves its directories through the known-folder API, so a fixture
// home cannot be injected there. Android has no legacy import.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;

use aw_datastore::{Datastore, LegacyImportOptions};
use aw_models::{Bucket, Event};
use rusqlite::Connection;
use serde_json::json;

#[test]
fn legacy_import_brings_python_settings_along() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    std::env::remove_var("XDG_CONFIG_HOME");
    std::env::remove_var("XDG_DATA_HOME");

    #[cfg(target_os = "linux")]
    let (data_root, config_root) = (".local/share", ".config");
    #[cfg(target_os = "macos")]
    let (data_root, config_root) = ("Library/Application Support", "Library/Application Support");

    let data_dir = home.path().join(data_root).join("activitywatch/aw-server");
    fs::create_dir_all(&data_dir).unwrap();
    Connection::open(data_dir.join("peewee-sqlite.v2.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE bucketmodel (key INTEGER PRIMARY KEY, id TEXT, type TEXT,
                                       client TEXT, hostname TEXT, created TEXT);
             CREATE TABLE eventmodel (id INTEGER PRIMARY KEY, bucket_id INTEGER,
                                      timestamp TEXT, duration REAL, datastr TEXT);",
        )
        .unwrap();

    let config_dir = home
        .path()
        .join(config_root)
        .join("activitywatch/aw-server");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("settings.json"),
        r#"{
            "startOfDay": "09:00",
            "startOfWeek": "Sunday",
            "landingpage": "/activity/testhost",
            "classes": [{"id": 0, "name": ["Work"], "rule": {"type": "regex", "regex": "vim"}}],
            "privacy_filters": [{"enabled": true, "field": "title", "pattern": "secret", "action": "drop"}]
        }"#,
    )
    .unwrap();

    let db_path = home.path().join("sqlite.db");
    let datastore = Datastore::new_with_legacy_import_opts(
        db_path.to_str().unwrap().to_string(),
        LegacyImportOptions {
            enabled: true,
            ..Default::default()
        },
    );

    let settings = datastore.get_key_values("settings.%").unwrap();
    let get = |key: &str| -> serde_json::Value {
        let raw = settings
            .get(&format!("settings.{key}"))
            .unwrap_or_else(|| panic!("setting {key} was not imported: {settings:?}"));
        serde_json::from_str(raw).unwrap()
    };
    assert_eq!(get("startOfDay"), "09:00");
    assert_eq!(get("startOfWeek"), "Sunday");
    assert_eq!(get("landingpage"), "/activity/testhost");
    assert_eq!(get("classes")[0]["name"][0], "Work");
    assert_eq!(settings.len(), 5);

    // Imported privacy filters apply right away, not only after a restart.
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "window", "type": "currentwindow", "client": "test", "hostname": "testhost"
    }))
    .unwrap();
    datastore.create_bucket(&bucket).unwrap();
    let events: Vec<Event> = serde_json::from_value(json!([
        {"timestamp": "2026-01-01T10:00:00Z", "duration": 1, "data": {"title": "a secret"}},
        {"timestamp": "2026-01-01T11:00:00Z", "duration": 1, "data": {"title": "readme"}}
    ]))
    .unwrap();
    datastore.insert_events("window", &events).unwrap();
    let stored = datastore.get_events("window", None, None, None).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].data["title"], "readme");
}
