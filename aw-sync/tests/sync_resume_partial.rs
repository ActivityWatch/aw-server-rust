//! Retain an intentional partial import on later paginated pulls.
use aw_datastore::Datastore;
use aw_models::{Bucket, Event};
use aw_sync::{sync_datastores, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

#[test]
fn partial_start_import_is_not_reinserted_on_multipage_resume() {
    let source = Datastore::new_in_memory(false);
    let dest = Datastore::new_in_memory(false);
    let bucket: Bucket = serde_json::from_value(json!({
        "id": "partial", "type": "test", "hostname": "peer", "client": "test"
    }))
    .unwrap();
    source.create_bucket(&bucket).unwrap();
    let timestamp: DateTime<Utc> = "2026-11-29T14:20:05.102Z".parse().unwrap();
    let original = Event::new(
        timestamp,
        Duration::seconds(100),
        json!({"value": "original"}).as_object().unwrap().clone(),
    );
    source.insert_events("partial", &[original]).unwrap();
    source.force_commit().unwrap();
    let spec = SyncSpec {
        start: Some(timestamp + Duration::seconds(50)),
        ..SyncSpec::default()
    };
    sync_datastores(&source, &dest, false, None, &spec).unwrap();
    let first = dest
        .get_events("partial-synced-from-peer", None, None, None)
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].timestamp, timestamp + Duration::seconds(50));
    assert_eq!(first[0].duration, Duration::seconds(50));

    // Integration tests link the library with its production 5000-row page size.
    let new_events: Vec<Event> = (0..5001)
        .map(|i| {
            Event::new(
                timestamp + Duration::seconds(200 + i),
                Duration::zero(),
                json!({"new": i}).as_object().unwrap().clone(),
            )
        })
        .collect();
    source.insert_events("partial", &new_events).unwrap();
    source.force_commit().unwrap();
    sync_datastores(&source, &dest, false, None, &SyncSpec::default()).unwrap();
    let got = dest
        .get_events("partial-synced-from-peer", None, None, None)
        .unwrap();
    assert_eq!(
        got.len(),
        5002,
        "clipped import must not gain a boundary fragment"
    );
    let original_rows: Vec<_> = got
        .iter()
        .filter(|e| e.data.contains_key("value"))
        .collect();
    assert_eq!(original_rows.len(), 1);
    assert_eq!(
        original_rows[0].timestamp,
        timestamp + Duration::seconds(50)
    );
    assert_eq!(original_rows[0].duration, Duration::seconds(50));
}
