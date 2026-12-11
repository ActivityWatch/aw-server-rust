use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, BucketMetadata, Event};
use aw_sync::{sync_datastores, AccessMethod, SyncSpec};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

#[derive(Default, Debug)]
struct CallCounts {
    get_buckets: AtomicUsize,
    get_bucket: AtomicUsize,
    get_event_count: AtomicUsize,
    get_events: AtomicUsize,
    get_events_rows: AtomicUsize,
    get_events_limit_2000: AtomicUsize,
    insert_events: AtomicUsize,
    heartbeat: AtomicUsize,
    delete_events_by_id: AtomicUsize,
}

impl CallCounts {
    fn reset(&self) {
        self.get_buckets.store(0, Ordering::Relaxed);
        self.get_bucket.store(0, Ordering::Relaxed);
        self.get_event_count.store(0, Ordering::Relaxed);
        self.get_events.store(0, Ordering::Relaxed);
        self.get_events_rows.store(0, Ordering::Relaxed);
        self.get_events_limit_2000.store(0, Ordering::Relaxed);
        self.insert_events.store(0, Ordering::Relaxed);
        self.heartbeat.store(0, Ordering::Relaxed);
        self.delete_events_by_id.store(0, Ordering::Relaxed);
    }

    fn summary(&self) -> String {
        format!(
            "get_buckets={} get_bucket={} get_event_count={} get_events={} (rows={}, lim2000={}) insert={} heartbeat={} delete={}",
            self.get_buckets.load(Ordering::Relaxed),
            self.get_bucket.load(Ordering::Relaxed),
            self.get_event_count.load(Ordering::Relaxed),
            self.get_events.load(Ordering::Relaxed),
            self.get_events_rows.load(Ordering::Relaxed),
            self.get_events_limit_2000.load(Ordering::Relaxed),
            self.insert_events.load(Ordering::Relaxed),
            self.heartbeat.load(Ordering::Relaxed),
            self.delete_events_by_id.load(Ordering::Relaxed),
        )
    }
}

#[derive(Debug)]
struct CountingAccess<'a> {
    inner: &'a Datastore,
    counts: CallCounts,
}

impl<'a> CountingAccess<'a> {
    fn new(inner: &'a Datastore) -> Self {
        Self {
            inner,
            counts: CallCounts::default(),
        }
    }
}

impl<'a> AccessMethod for CountingAccess<'a> {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        self.counts.get_buckets.fetch_add(1, Ordering::Relaxed);
        self.inner.get_buckets().map_err(|e| format!("{e:?}"))
    }

    fn get_bucket(&self, bucket_id: &str) -> Result<Bucket, DatastoreError> {
        self.counts.get_bucket.fetch_add(1, Ordering::Relaxed);
        self.inner.get_bucket(bucket_id)
    }

    fn create_bucket(&self, bucket: &Bucket) -> Result<(), DatastoreError> {
        self.inner.create_bucket(bucket)?;
        self.inner.force_commit()
    }

    fn get_events(
        &self,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        self.counts.get_events.fetch_add(1, Ordering::Relaxed);
        if limit == Some(2000) {
            self.counts
                .get_events_limit_2000
                .fetch_add(1, Ordering::Relaxed);
        }
        let rows = self
            .inner
            .get_events(bucket_id, start, end, limit)
            .map_err(|e| format!("{e:?}"))?;
        self.counts
            .get_events_rows
            .fetch_add(rows.len(), Ordering::Relaxed);
        Ok(rows)
    }

    fn insert_events(&self, bucket_id: &str, events: Vec<Event>) -> Result<usize, String> {
        self.counts.insert_events.fetch_add(1, Ordering::Relaxed);
        let inserted = self
            .inner
            .insert_events(bucket_id, &events[..])
            .map_err(|e| format!("{e:?}"))?;
        self.inner.force_commit().map_err(|e| format!("{e:?}"))?;
        Ok(inserted.len())
    }

    fn get_event_count(&self, bucket_id: &str) -> Result<i64, String> {
        self.counts.get_event_count.fetch_add(1, Ordering::Relaxed);
        self.inner
            .get_event_count(bucket_id, None, None)
            .map_err(|e| format!("{e:?}"))
    }

    fn heartbeat(&self, bucket_id: &str, event: Event, duration: f64) -> Result<(), String> {
        self.counts.heartbeat.fetch_add(1, Ordering::Relaxed);
        self.inner
            .heartbeat(bucket_id, event, duration)
            .map_err(|e| format!("{e:?}"))?;
        self.inner.force_commit().map_err(|e| format!("{e:?}"))
    }

    fn delete_events_by_id(&self, bucket_id: &str, event_ids: Vec<i64>) -> Result<(), String> {
        self.counts
            .delete_events_by_id
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .delete_events_by_id(bucket_id, event_ids)
            .map_err(|e| format!("{e:?}"))?;
        self.inner.force_commit().map_err(|e| format!("{e:?}"))
    }
}

fn make_bucket(id: &str, hostname: &str) -> Bucket {
    Bucket {
        bid: None,
        id: id.to_string(),
        _type: "currentwindow".to_string(),
        client: "aw-watcher-window".to_string(),
        hostname: hostname.to_string(),
        created: None,
        data: serde_json::Map::new(),
        metadata: BucketMetadata::default(),
        events: None,
        last_updated: None,
    }
}

fn populate_multi_bucket(ds: &Datastore, num_buckets: usize, events_per_bucket: usize) {
    let base = Utc::now() - Duration::days(30);
    for b in 0..num_buckets {
        let id = format!("aw-watcher-window_host-{b}");
        ds.create_bucket(&make_bucket(&id, "test-host")).unwrap();
        let mut events = Vec::with_capacity(events_per_bucket);
        for i in 0..events_per_bucket {
            let mut data = serde_json::Map::new();
            data.insert("app".to_string(), json!(format!("app-{}", i % 20)));
            data.insert("title".to_string(), json!(format!("title-{i}")));
            events.push(Event {
                id: None,
                timestamp: base + Duration::seconds((i as i64) * 30),
                duration: Duration::seconds(25),
                data,
            });
        }
        ds.insert_events(&id, &events).unwrap();
    }
    ds.force_commit().unwrap();
}

#[test]
fn noop_sync_avoids_event_counts_and_boundary_lookback() {
    let src_ds = Datastore::new_in_memory(false);
    let dst_ds = Datastore::new_in_memory(false);
    populate_multi_bucket(&src_ds, 4, 25);

    let src = CountingAccess::new(&src_ds);
    let dst = CountingAccess::new(&dst_ds);
    let spec = SyncSpec::default();

    // Initial full pull
    let reports = sync_datastores(&src, &dst, false, None, &spec).unwrap();
    assert_eq!(reports.len(), 4);
    assert_eq!(reports.iter().map(|r| r.events_new).sum::<i64>(), 100);

    // No-op pull must not run full get_event_count scans, per-bucket get_bucket RPCs,
    // or the 2000-row BOUNDARY_DEDUP_LOOKBACK fetch.
    src.counts.reset();
    dst.counts.reset();
    let noop_reports = sync_datastores(&src, &dst, false, None, &spec).unwrap();
    assert_eq!(noop_reports.iter().map(|r| r.events_new).sum::<i64>(), 0);
    assert_eq!(
        src.counts.get_event_count.load(Ordering::Relaxed),
        0,
        "no-op pull should not call src.get_event_count()"
    );
    assert_eq!(
        dst.counts.get_event_count.load(Ordering::Relaxed),
        0,
        "no-op pull should not call dst.get_event_count()"
    );
    assert_eq!(
        dst.counts.get_bucket.load(Ordering::Relaxed),
        0,
        "no-op pull should use pre-fetched dest bucket map instead of per-bucket get_bucket()"
    );
    assert_eq!(
        dst.counts.get_events_limit_2000.load(Ordering::Relaxed),
        0,
        "no-op pull should skip BOUNDARY_DEDUP_LOOKBACK fetch when only the boundary event returns"
    );

    // No-op push has the same invariants.
    let push_dst_ds = Datastore::new_in_memory(false);
    let push_dst = CountingAccess::new(&push_dst_ds);
    sync_datastores(&src, &push_dst, true, Some("dev-1"), &spec).unwrap();
    src.counts.reset();
    push_dst.counts.reset();
    let noop_push = sync_datastores(&src, &push_dst, true, Some("dev-1"), &spec).unwrap();
    assert_eq!(noop_push.iter().map(|r| r.events_new).sum::<i64>(), 0);
    assert_eq!(src.counts.get_event_count.load(Ordering::Relaxed), 0);
    assert_eq!(push_dst.counts.get_event_count.load(Ordering::Relaxed), 0);
    assert_eq!(push_dst.counts.get_bucket.load(Ordering::Relaxed), 0);
    assert_eq!(
        push_dst
            .counts
            .get_events_limit_2000
            .load(Ordering::Relaxed),
        0
    );
}

#[test]
fn active_sync_tracks_exact_events_new_without_event_count_scans() {
    let src_ds = Datastore::new_in_memory(false);
    let dst_ds = Datastore::new_in_memory(false);
    let bucket_id = "aw-watcher-window_active";
    src_ds
        .create_bucket(&make_bucket(bucket_id, "host-a"))
        .unwrap();
    let t0 = Utc::now() - Duration::minutes(10);
    let mut d1 = serde_json::Map::new();
    d1.insert("app".to_string(), json!("Firefox"));
    let mut d2 = serde_json::Map::new();
    d2.insert("app".to_string(), json!("Terminal"));

    src_ds
        .insert_events(
            bucket_id,
            &[Event {
                id: None,
                timestamp: t0,
                duration: Duration::seconds(10),
                data: d1.clone(),
            }],
        )
        .unwrap();
    src_ds.force_commit().unwrap();

    let src = CountingAccess::new(&src_ds);
    let dst = CountingAccess::new(&dst_ds);
    let spec = SyncSpec::default();

    // Initial sync: 1 new event
    let r1 = sync_datastores(&src, &dst, true, Some("dev-a"), &spec).unwrap();
    assert_eq!(r1[0].events_new, 1);

    // Extend the open event via heartbeat (same data, adjacent): merges in place -> 0 new rows
    src_ds
        .heartbeat(
            bucket_id,
            Event {
                id: None,
                timestamp: t0 + Duration::seconds(10),
                duration: Duration::seconds(5),
                data: d1,
            },
            1.0,
        )
        .unwrap();
    src_ds.force_commit().unwrap();

    src.counts.reset();
    dst.counts.reset();
    let r2 = sync_datastores(&src, &dst, true, Some("dev-a"), &spec).unwrap();
    assert_eq!(
        r2[0].events_new, 0,
        "in-place heartbeat merge should report 0 new rows"
    );
    assert_eq!(dst.counts.get_event_count.load(Ordering::Relaxed), 0);
    assert_eq!(dst_ds.get_event_count(bucket_id, None, None).unwrap(), 1);

    // Append 2 brand-new distinct events -> 2 new rows
    src_ds
        .insert_events(
            bucket_id,
            &[
                Event {
                    id: None,
                    timestamp: t0 + Duration::seconds(30),
                    duration: Duration::seconds(10),
                    data: d2.clone(),
                },
                Event {
                    id: None,
                    timestamp: t0 + Duration::seconds(50),
                    duration: Duration::seconds(10),
                    data: d2,
                },
            ],
        )
        .unwrap();
    src_ds.force_commit().unwrap();

    src.counts.reset();
    dst.counts.reset();
    let r3 = sync_datastores(&src, &dst, true, Some("dev-a"), &spec).unwrap();
    assert_eq!(r3[0].events_new, 2);
    assert_eq!(dst.counts.get_event_count.load(Ordering::Relaxed), 0);
    assert_eq!(dst_ds.get_event_count(bucket_id, None, None).unwrap(), 3);
}

#[test]
#[ignore]
fn bench_noop_multi_bucket_sync() {
    let src_ds = Datastore::new_in_memory(false);
    let dst_ds = Datastore::new_in_memory(false);
    populate_multi_bucket(&src_ds, 10, 5_000);

    let src = CountingAccess::new(&src_ds);
    let dst = CountingAccess::new(&dst_ds);
    let spec = SyncSpec::default();

    // Initial full pull
    let reports = sync_datastores(&src, &dst, false, None, &spec).unwrap();
    assert_eq!(reports.len(), 10);
    assert_eq!(reports.iter().map(|r| r.events_new).sum::<i64>(), 50_000);

    // Measure no-op pull pass (all 10 buckets already synced)
    src.counts.reset();
    dst.counts.reset();
    let t0 = Instant::now();
    let noop_reports = sync_datastores(&src, &dst, false, None, &spec).unwrap();
    let elapsed_pull = t0.elapsed();
    assert_eq!(noop_reports.iter().map(|r| r.events_new).sum::<i64>(), 0);
    println!("NOOP PULL (10 buckets x 5k events): {:?}", elapsed_pull);
    println!("  src: {}", src.counts.summary());
    println!("  dst: {}", dst.counts.summary());

    // Measure no-op push pass
    let push_dst_ds = Datastore::new_in_memory(false);
    let push_dst = CountingAccess::new(&push_dst_ds);
    sync_datastores(&src, &push_dst, true, Some("dev-1"), &spec).unwrap();
    src.counts.reset();
    push_dst.counts.reset();
    let t1 = Instant::now();
    let noop_push = sync_datastores(&src, &push_dst, true, Some("dev-1"), &spec).unwrap();
    let elapsed_push = t1.elapsed();
    assert_eq!(noop_push.iter().map(|r| r.events_new).sum::<i64>(), 0);
    println!("NOOP PUSH (10 buckets x 5k events): {:?}", elapsed_push);
    println!("  src: {}", src.counts.summary());
    println!("  dst: {}", push_dst.counts.summary());
}
