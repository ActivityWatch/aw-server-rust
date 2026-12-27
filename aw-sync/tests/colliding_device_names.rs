//! Two devices whose names sanitize to the same string must not share a destination bucket
//! (ActivityWatch/aw-server-rust#875 item 17).

use aw_datastore::Datastore;
use aw_models::{Bucket, BucketMetadata, Event};
use aw_sync::{sync_from_peer, AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, TimeZone, Utc};

const BID: &str = "aw-watcher-android-test";

fn phone(hostname: &str, ts: DateTime<Utc>, title: &str) -> Datastore {
    let ds = Datastore::new_in_memory(false);
    ds.create_bucket(&Bucket {
        bid: None,
        id: BID.to_string(),
        _type: "currentwindow".to_string(),
        client: "aw-android-test".to_string(),
        hostname: hostname.to_string(),
        created: None,
        data: serde_json::Map::new(),
        metadata: BucketMetadata::default(),
        events: None,
        last_updated: None,
    })
    .unwrap();
    let mut data = serde_json::Map::new();
    data.insert("title".into(), serde_json::json!(title));
    ds.insert_events(
        BID,
        &[Event {
            id: None,
            timestamp: ts,
            duration: Duration::seconds(10),
            data,
        }],
    )
    .unwrap();
    ds.force_commit().unwrap();
    ds
}

fn base() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap()
}

/// Bucket ID → titles of its events, sorted by bucket ID.
fn contents(ds: &Datastore) -> Vec<(String, Vec<String>)> {
    let mut ids: Vec<String> = AccessMethod::get_buckets(ds)
        .unwrap()
        .keys()
        .cloned()
        .collect();
    ids.sort();
    ids.into_iter()
        .map(|id| {
            let titles = ds
                .get_events(&id, None, None, None)
                .unwrap()
                .iter()
                .map(|e| e.data["title"].as_str().unwrap().to_string())
                .collect();
            (id, titles)
        })
        .collect()
}

#[test]
fn distinct_devices_with_colliding_sanitized_names_are_not_merged() {
    let masha = phone("Galaxy Маши", base(), "masha-app");
    let petya = phone("Galaxy Пети", base() + Duration::hours(1), "petya-app");
    let desktop = Datastore::new_in_memory(false);

    // Twice, so the second pass must find each device's bucket again.
    for _ in 0..2 {
        sync_from_peer(&masha, &desktop, "a1b2c3d4-masha", &SyncSpec::default()).unwrap();
        sync_from_peer(&petya, &desktop, "e5f6a7b8-petya", &SyncSpec::default()).unwrap();
    }

    assert_eq!(
        contents(&desktop),
        vec![
            (
                format!("{BID}-synced-from-galaxy"),
                vec!["masha-app".to_string()]
            ),
            (
                format!("{BID}-synced-from-galaxy-e5f6a7b8"),
                vec!["petya-app".to_string()]
            ),
        ]
    );
    let stamped = desktop
        .get_bucket(&format!("{BID}-synced-from-galaxy-e5f6a7b8"))
        .unwrap();
    assert_eq!(
        stamped.data["$aw.sync.origin_device_id"],
        serde_json::json!("e5f6a7b8-petya")
    );
}

#[test]
fn same_device_keeps_its_bucket() {
    let masha = phone("Galaxy Маши", base(), "masha-app");
    let desktop = Datastore::new_in_memory(false);
    sync_from_peer(&masha, &desktop, "a1b2c3d4-masha", &SyncSpec::default()).unwrap();
    let later = phone("Galaxy Маши", base() + Duration::hours(2), "masha-later");
    sync_from_peer(&later, &desktop, "a1b2c3d4-masha", &SyncSpec::default()).unwrap();

    assert_eq!(
        contents(&desktop),
        vec![(
            format!("{BID}-synced-from-galaxy"),
            vec!["masha-later".to_string(), "masha-app".to_string()]
        )]
    );
}
