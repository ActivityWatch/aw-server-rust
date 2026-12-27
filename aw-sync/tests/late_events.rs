//! Events that get into a bucket after newer ones were synced already
//! (ActivityWatch/aw-server-rust#696): an activity added by hand, an import, or a watcher that
//! delivers its queue late. They have to make both hops: into the sync folder, and from there
//! into the other device.
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;

use aw_datastore::Datastore;
use aw_models::{Bucket, Event};
use aw_sync::SyncSpec;

const BUCKET: &str = "aw-stopwatch";

struct Devices {
    phone: Datastore,
    folder: Datastore,
    laptop: Datastore,
    spec: SyncSpec,
}

impl Devices {
    fn new() -> Self {
        let phone = Datastore::new_in_memory(false);
        let bucket: Bucket = serde_json::from_value(json!({
            "id": BUCKET, "type": "general.stopwatch", "hostname": "phone", "client": "test"
        }))
        .unwrap();
        phone.create_bucket(&bucket).unwrap();
        Devices {
            phone,
            folder: Datastore::new_in_memory(false),
            laptop: Datastore::new_in_memory(false),
            spec: SyncSpec::default(),
        }
    }

    fn record(&self, events: &[Event]) {
        self.phone.insert_events(BUCKET, events).unwrap();
        self.phone.force_commit().unwrap();
    }

    fn sync(&self) {
        let did = Some("device-phone");
        aw_sync::sync_datastores(&self.phone, &self.folder, true, did, &self.spec).unwrap();
        aw_sync::sync_datastores(&self.folder, &self.laptop, false, did, &self.spec).unwrap();
    }

    fn on_laptop(&self) -> Vec<(DateTime<Utc>, Duration, String)> {
        let buckets = self.laptop.get_buckets().unwrap();
        assert_eq!(buckets.len(), 1);
        rows(&self.laptop, buckets.keys().next().unwrap())
    }

    fn on_phone(&self) -> Vec<(DateTime<Utc>, Duration, String)> {
        rows(&self.phone, BUCKET)
    }
}

fn rows(ds: &Datastore, bucket: &str) -> Vec<(DateTime<Utc>, Duration, String)> {
    let mut rows: Vec<_> = ds
        .get_events(bucket, None, None, None)
        .unwrap()
        .into_iter()
        .map(|e| (e.timestamp, e.duration, e.data["label"].to_string()))
        .collect();
    rows.sort();
    rows
}

fn at(minutes: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap() + Duration::minutes(minutes)
}

fn event(start: i64, minutes: i64, label: &str) -> Event {
    let data = json!({ "label": label }).as_object().unwrap().clone();
    Event::new(at(start), Duration::minutes(minutes), data)
}

#[test]
fn late_events_reach_the_other_device() {
    let devices = Devices::new();
    devices.record(&[event(0, 10, "a"), event(60, 10, "b")]);
    devices.sync();

    // Between them, before both of them, and two that are equal
    devices.record(&[
        event(30, 10, "between"),
        event(-600, 10, "before"),
        event(40, 0, "twice"),
        event(40, 0, "twice"),
    ]);
    devices.sync();
    assert_eq!(devices.on_laptop(), devices.on_phone());

    devices.sync();
    devices.record(&[event(120, 10, "c")]);
    devices.sync();
    assert_eq!(devices.on_laptop(), devices.on_phone());
}

#[test]
fn many_late_events_arrive_once() {
    let devices = Devices::new();
    devices.record(&[event(-9000, 1, "a"), event(60, 10, "b")]);
    devices.sync();
    let late: Vec<_> = (0..6000)
        .map(|i| event(-6001 + i, 1, &i.to_string()))
        .collect();
    devices.record(&late);
    devices.sync();
    devices.sync();
    assert_eq!(devices.on_laptop(), devices.on_phone());
}

/// `--start-date` keeps meaning what it says: nothing before it is added later.
#[test]
fn events_before_the_start_date_stay_out() {
    let mut devices = Devices::new();
    devices.spec.start = Some(at(0));
    devices.record(&[
        event(-60, 10, "old"),
        event(-5, 10, "cut"),
        event(60, 10, "b"),
    ]);
    devices.sync();
    let first = devices.on_laptop();
    assert_eq!(first.len(), 2);

    devices.record(&[
        event(-30, 10, "late, before the start"),
        event(-10, 30, "late, cut"),
        event(30, 10, "late"),
    ]);
    devices.sync();
    devices.sync();
    let mut expected = first;
    let cut = (at(0), Duration::minutes(20), "\"late, cut\"".to_string());
    expected.insert(1, cut);
    expected.insert(2, (at(30), Duration::minutes(10), "\"late\"".to_string()));
    assert_eq!(devices.on_laptop(), expected);
}

/// The look back is bounded, because a whole bucket can be too much for a phone's memory.
#[test]
fn events_more_than_a_week_late_stay_out() {
    let devices = Devices::new();
    devices.record(&[event(0, 10, "a")]);
    devices.sync();
    devices.record(&[event(-8 * 24 * 60, 10, "eight days")]);
    devices.sync();
    assert_eq!(devices.on_laptop().len(), 1);
}
