//! What a user deletes must not stay readable in the database file.

use aw_datastore::Datastore;
use aw_models::{Bucket, BucketMetadata, Event};
use chrono::{Duration, TimeZone, Utc};
use serde_json::json;

const SECRET: &str = "SECRETCLIENT";

fn fill(ds: &Datastore, bucket_id: &str, title: &str) {
    ds.create_bucket(&Bucket {
        bid: None,
        id: bucket_id.to_string(),
        _type: "test".to_string(),
        client: "test".to_string(),
        hostname: "test".to_string(),
        created: None,
        data: json!({}).as_object().unwrap().clone(),
        metadata: BucketMetadata::default(),
        events: None,
        last_updated: None,
    })
    .unwrap();
    let start = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let events: Vec<Event> = (0..500)
        .map(|i| Event {
            id: None,
            timestamp: start + Duration::seconds(i),
            duration: Duration::seconds(1),
            data: json!({ "title": format!("{title} {i}") })
                .as_object()
                .unwrap()
                .clone(),
        })
        .collect();
    ds.insert_events(bucket_id, &events).unwrap();
}

fn is_in_file(path: &str, text: &str) -> bool {
    let bytes = std::fs::read(path).unwrap();
    bytes.windows(text.len()).any(|w| w == text.as_bytes())
}

fn assert_gone_after(delete: impl Fn(&Datastore)) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.db").to_str().unwrap().to_owned();

    let ds = Datastore::new(path.clone(), false);
    fill(&ds, "keep", "notes");
    fill(&ds, "window", SECRET);
    ds.close();
    assert!(is_in_file(&path, SECRET));

    let ds = Datastore::new(path.clone(), false);
    delete(&ds);
    let kept = ds.get_events("keep", None, None, None).unwrap();
    assert_eq!(kept.len(), 500);
    ds.close();

    assert!(!is_in_file(&path, SECRET));
    assert!(is_in_file(&path, "notes"));
}

#[test]
fn deleted_events_leave_the_file() {
    assert_gone_after(|ds| {
        let events = ds.get_events("window", None, None, None).unwrap();
        let ids = events.iter().map(|e| e.id.unwrap()).collect();
        ds.delete_events_by_id("window", ids).unwrap();
    });
}

#[test]
fn a_deleted_bucket_leaves_the_file() {
    assert_gone_after(|ds| ds.delete_bucket("window").unwrap());
}
