/// Owner-originated event deletions.
///
/// `aw-sync/README.md` states "Event deletion is not synced." The edit
/// reconcile pass (#678) only walks identities that still exist on the source,
/// so a deleted source event has no representation at all and the destination
/// keeps its copy forever under the single-writer model.
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

use aw_datastore::Datastore;
use aw_models::{Bucket, Event};
use aw_sync::SyncSpec;

/// Deletion pruning is opt-in; these tests exercise the opted-in behaviour.
fn pruning_spec() -> SyncSpec {
    SyncSpec {
        prune_deletions: true,
        ..SyncSpec::default()
    }
}

fn memory_pair() -> (Datastore, Datastore) {
    (
        Datastore::new_in_memory(false),
        Datastore::new_in_memory(false),
    )
}

fn create_bucket(ds: &Datastore, id: &str, hostname: &str) -> String {
    let bucket_json = format!(
        r#"{{
            "id": "{id}",
            "type": "currentwindow",
            "hostname": "{hostname}",
            "client": "test"
        }}"#
    );
    let bucket: Bucket = serde_json::from_str(&bucket_json).unwrap();
    ds.create_bucket(&bucket).unwrap();
    ds.force_commit().unwrap();
    id.to_string()
}

fn event_at(ts: DateTime<Utc>, duration: Duration, title: &str) -> Event {
    let mut data = serde_json::Map::new();
    data.insert("app".to_string(), json!("VLC"));
    data.insert("title".to_string(), json!(title));
    Event {
        id: None,
        timestamp: ts,
        duration,
        data,
    }
}

fn titles(ds: &Datastore, bucket_id: &str) -> Vec<(DateTime<Utc>, String)> {
    let mut events = ds.get_events(bucket_id, None, None, None).unwrap();
    events.sort_by_key(|e| e.timestamp);
    events
        .into_iter()
        .map(|e| {
            let title = e
                .data
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            (e.timestamp, title)
        })
        .collect()
}

fn sync_push(src: &Datastore, dest: &Datastore) {
    aw_sync::sync_datastores(src, dest, true, Some("device-phone"), &pruning_spec())
        .expect("sync_push failed");
}

fn sync_pull(src: &Datastore, dest: &Datastore) {
    aw_sync::sync_datastores(src, dest, false, None, &pruning_spec()).expect("sync_pull failed");
}

/// Like `sync_push`, returning the per-bucket reports.
fn sync_push_reports(src: &Datastore, dest: &Datastore) -> Vec<aw_sync::BucketReport> {
    aw_sync::sync_datastores(src, dest, true, Some("device-phone"), &pruning_spec())
        .expect("sync_push failed")
}

/// Delete one event on the source, leaving the rest of the bucket intact.
fn delete_event_at(ds: &Datastore, bucket_id: &str, ts: DateTime<Utc>) {
    let events = ds.get_events(bucket_id, None, None, None).unwrap();
    let target = events
        .iter()
        .find(|e| e.timestamp == ts)
        .expect("event to delete");
    let id = target.id.expect("source event id");
    ds.delete_events_by_id(bucket_id, vec![id]).unwrap();
    ds.force_commit().unwrap();
}

#[test]
fn reused_hostname_bucket_does_not_prune_another_sources_history() {
    let first = Datastore::new_in_memory(false);
    let second = Datastore::new_in_memory(false);
    let dest = Datastore::new_in_memory(false);
    let bucket = "window".to_string();
    for (datastore, created) in [
        (&first, "2026-01-01T00:00:00Z"),
        (&second, "2026-01-02T00:00:00Z"),
    ] {
        let metadata: Bucket = serde_json::from_value(json!({
            "id": bucket,
            "type": "currentwindow",
            "hostname": "phone",
            "client": "test",
            "created": created,
        }))
        .unwrap();
        datastore.create_bucket(&metadata).unwrap();
    }
    // Different devices can publish the same bucket ID and hostname. Created
    // timestamps are copied to a new destination, not overwritten on reuse.
    assert_ne!(
        first.get_bucket(&bucket).unwrap().created,
        second.get_bucket(&bucket).unwrap().created
    );
    let t0 = Utc::now() - Duration::hours(2);
    first
        .insert_events(
            &bucket,
            &[
                event_at(t0, Duration::minutes(1), "first-old"),
                event_at(
                    t0 + Duration::minutes(20),
                    Duration::minutes(1),
                    "first-new",
                ),
            ],
        )
        .unwrap();
    second
        .insert_events(
            &bucket,
            &[
                event_at(
                    t0 + Duration::minutes(10),
                    Duration::minutes(1),
                    "second-old",
                ),
                event_at(
                    t0 + Duration::minutes(30),
                    Duration::minutes(1),
                    "second-new",
                ),
            ],
        )
        .unwrap();
    first.force_commit().unwrap();
    second.force_commit().unwrap();
    sync_pull(&first, &dest);
    let dest_bucket = "window-synced-from-phone";
    for _ in 0..2 {
        let before = titles(&dest, dest_bucket);
        let error =
            aw_sync::sync_datastores(&second, &dest, false, None, &pruning_spec()).unwrap_err();
        assert!(error.contains("creation provenance"));
        assert_eq!(
            titles(&dest, dest_bucket),
            before,
            "a collision must be refused before writes"
        );
        sync_pull(&first, &dest);
        let rows = titles(&dest, dest_bucket);
        assert!(
            rows.iter().any(|(_, title)| title == "first-old"),
            "hostname collision must not delete another device's old row"
        );
        assert!(
            rows.iter().any(|(_, title)| title == "first-new"),
            "hostname collision must not delete another device's cursor row"
        );
    }
}

#[test]
fn owner_deletion_inside_lookback_reaches_destination() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-deletion", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    let t1 = t0 + Duration::minutes(20);
    let t2 = t0 + Duration::minutes(40);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(19), "keep-me"),
            event_at(t1, Duration::minutes(19), "delete-me"),
            event_at(t2, Duration::minutes(19), "keep-me-too"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();

    sync_push(&src, &dest);
    assert_eq!(
        titles(&dest, &bucket).len(),
        3,
        "precondition: all three events reach the destination"
    );

    delete_event_at(&src, &bucket, t1);
    let reports = sync_push_reports(&src, &dest);
    // The report keeps the net contract and also exposes the gross removal, so
    // a client that clamps negative nets (aw-android) can still show it.
    assert_eq!(reports[0].events_new, -1);
    assert_eq!(reports[0].events_removed, 1);
    assert_eq!(
        reports[0].events_new + reports[0].events_removed,
        0,
        "gross insertions"
    );

    // Source of truth: the owner deleted this event. The single-writer model
    // makes the source authoritative for its own bucket, so the destination
    // must drop its copy.
    assert_eq!(
        titles(&dest, &bucket),
        vec![(t0, "keep-me".to_string()), (t2, "keep-me-too".to_string()),],
        "owner deletion must not leave the event on the destination"
    );
}

#[test]
fn deletion_of_the_latest_event_reaches_destination() {
    // The deleted event is also the destination's resume cursor in the first
    // sync, so this covers the reconcile-window boundary rather than an
    // interior row. Both sides return it unclipped: the window ends exactly at
    // its own end.
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-deletion-latest", "phone");
    let t0 = Utc::now() - Duration::minutes(40);
    let t1 = t0 + Duration::minutes(20);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(19), "keep-me"),
            event_at(t1, Duration::minutes(19), "delete-me"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);

    delete_event_at(&src, &bucket, t1);
    sync_push(&src, &dest);

    assert_eq!(
        titles(&dest, &bucket),
        vec![(t0, "keep-me".to_string())],
        "deleting the newest event must move the destination cursor back"
    );

    // Idempotent: nothing is re-copied on a following pass.
    sync_push(&src, &dest);
    assert_eq!(
        titles(&dest, &bucket),
        vec![(t0, "keep-me".to_string())],
        "a repeated pass must not resurrect or duplicate anything"
    );
}

#[test]
fn deletion_of_latest_zero_duration_event_reaches_destination() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-deletion-instant", "phone");
    let t0 = Utc::now() - Duration::minutes(40);
    let t1 = t0 + Duration::minutes(20);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(19), "keep-me"),
            event_at(t1, Duration::zero(), "delete-me"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    // A live instantaneous boundary event must survive a repeated pass too.
    sync_push(&src, &dest);
    assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));

    delete_event_at(&src, &bucket, t1);
    sync_push(&src, &dest);
    assert_eq!(
        titles(&dest, &bucket),
        vec![(t0, "keep-me".to_string())],
        "a deleted zero-duration event at the resume cursor must be removed"
    );
    sync_push(&src, &dest);
    assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
}

#[test]
fn deletion_of_one_timestamp_tied_identity_reaches_destination() {
    for deleted_duration in [Duration::zero(), Duration::seconds(60)] {
        let (src, dest) = memory_pair();
        let bucket = create_bucket(&src, "aw-watcher-android-deletion-tied", "phone");
        let t0 = Utc::now() - Duration::minutes(40);
        src.insert_events(
            &bucket,
            &[
                event_at(t0, Duration::zero(), "running"),
                event_at(t0, Duration::seconds(60), "finished"),
                event_at(t0 + Duration::seconds(120), Duration::seconds(60), "later"),
            ],
        )
        .unwrap();
        src.force_commit().unwrap();
        sync_push(&src, &dest);
        assert_eq!(titles(&dest, &bucket).len(), 3);

        let deleted = src
            .get_events(&bucket, None, None, None)
            .unwrap()
            .into_iter()
            .find(|event| event.timestamp == t0 && event.duration == deleted_duration)
            .unwrap();
        src.delete_events_by_id(&bucket, vec![deleted.id.unwrap()])
            .unwrap();
        src.force_commit().unwrap();

        for _ in 0..2 {
            sync_push(&src, &dest);
            assert_eq!(
                titles(&dest, &bucket),
                titles(&src, &bucket),
                "a live timestamp sibling must not preserve the deleted duration {deleted_duration}"
            );
        }
    }
}

#[test]
fn deletion_of_timestamp_sibling_at_resume_boundary_reaches_destination() {
    for reverse in [false, true] {
        let (src, dest) = memory_pair();
        let bucket = create_bucket(&src, "aw-watcher-android-deletion-boundary-tied", "phone");
        let t0 = Utc::now() - Duration::minutes(40);
        let mut events = vec![
            event_at(t0, Duration::zero(), "running"),
            event_at(t0, Duration::seconds(60), "finished"),
        ];
        if reverse {
            events.reverse();
        }
        src.insert_events(&bucket, &events).unwrap();
        src.force_commit().unwrap();
        sync_push(&src, &dest);
        assert_eq!(titles(&dest, &bucket).len(), 2);
        let deleted = src
            .get_events(&bucket, None, None, None)
            .unwrap()
            .into_iter()
            .find(|event| event.duration == Duration::seconds(60))
            .unwrap();
        src.delete_events_by_id(&bucket, vec![deleted.id.unwrap()])
            .unwrap();
        src.force_commit().unwrap();
        for _ in 0..2 {
            sync_push(&src, &dest);
            assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
        }
    }
}

#[test]
fn deletion_of_identical_payload_timestamp_sibling_at_boundary() {
    for reverse in [false, true] {
        let (src, dest) = memory_pair();
        let bucket = create_bucket(
            &src,
            "aw-watcher-android-deletion-identical-boundary",
            "phone",
        );
        let t0 = Utc::now() - Duration::minutes(40);
        let mut events = vec![
            event_at(t0, Duration::zero(), "same"),
            event_at(t0, Duration::seconds(60), "same"),
        ];
        if reverse {
            events.reverse();
        }
        src.insert_events(&bucket, &events).unwrap();
        src.force_commit().unwrap();
        sync_push(&src, &dest);
        assert_eq!(titles(&dest, &bucket).len(), 2);
        let deleted = src
            .get_events(&bucket, None, None, None)
            .unwrap()
            .into_iter()
            .find(|event| event.duration == Duration::seconds(60))
            .unwrap();
        src.delete_events_by_id(&bucket, vec![deleted.id.unwrap()])
            .unwrap();
        src.force_commit().unwrap();
        for _ in 0..2 {
            sync_push(&src, &dest);
            let remaining = dest.get_events(&bucket, None, None, None).unwrap();
            assert_eq!(
                remaining.len(),
                1,
                "a clipped fingerprint must not hide a deleted duration"
            );
            assert_eq!(remaining[0].duration, Duration::zero());
        }
    }
}

#[test]
fn deleting_same_identity_sibling_returns_successful_report() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-deletion-same-identity", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(1), "keep"),
            event_at(t0, Duration::minutes(1), "delete"),
            event_at(t0 + Duration::minutes(2), Duration::minutes(1), "later"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    let deleted = src
        .get_events(&bucket, None, None, None)
        .unwrap()
        .into_iter()
        .find(|event| event.data.get("title") == Some(&json!("delete")))
        .unwrap();
    src.delete_events_by_id(&bucket, vec![deleted.id.unwrap()])
        .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
    sync_push(&src, &dest);
    assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
}

#[test]
fn edited_start_clipped_event_is_not_deleted() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-edited-start-clip", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(1), "original"),
            event_at(t0 + Duration::minutes(2), Duration::minutes(1), "later"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    let spec = SyncSpec {
        start: Some(t0 + Duration::seconds(30)),
        ..pruning_spec()
    };
    aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
    assert_eq!(titles(&dest, &bucket).len(), 2);
    delete_event_at(&src, &bucket, t0);
    src.insert_events(&bucket, &[event_at(t0, Duration::minutes(1), "edited")])
        .unwrap();
    src.force_commit().unwrap();
    for _ in 0..2 {
        aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
        assert_eq!(
            titles(&dest, &bucket).len(),
            2,
            "a title edit must not delete a live clipped interval"
        );
        assert_eq!(titles(&dest, &bucket)[0].0, t0 + Duration::seconds(30));
    }
}

#[test]
fn shortened_start_clipped_event_is_not_deleted() {
    for edited_title in ["original", "edited"] {
        let (src, dest) = memory_pair();
        let bucket = create_bucket(&src, "aw-watcher-android-shortened-start-clip", "phone");
        let t0 = Utc::now() - Duration::hours(2);
        src.insert_events(
            &bucket,
            &[
                event_at(t0, Duration::seconds(60), "original"),
                event_at(t0 + Duration::seconds(120), Duration::seconds(60), "later"),
            ],
        )
        .unwrap();
        src.force_commit().unwrap();
        let spec = SyncSpec {
            start: Some(t0 + Duration::seconds(30)),
            ..pruning_spec()
        };
        aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
        assert_eq!(titles(&dest, &bucket).len(), 2);
        delete_event_at(&src, &bucket, t0);
        src.insert_events(
            &bucket,
            &[event_at(t0, Duration::seconds(50), edited_title)],
        )
        .unwrap();
        src.force_commit().unwrap();
        for _ in 0..2 {
            aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
            assert_eq!(
                titles(&dest, &bucket).len(),
                2,
                "shortening a live clipped interval must not delete its destination copy"
            );
            assert_eq!(titles(&dest, &bucket)[0].0, t0 + Duration::seconds(30));
        }
    }
}

#[test]
fn deletion_older_than_lookback_is_not_propagated() {
    // Documents the memory bound: same contract as edits older than 7 days.
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-deletion-old", "phone");
    let t_old = Utc::now() - Duration::days(10);
    let t_new = Utc::now() - Duration::minutes(5);
    src.insert_events(
        &bucket,
        &[
            event_at(t_old, Duration::minutes(19), "old-but-synced"),
            event_at(t_new, Duration::minutes(5), "recent window"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);

    delete_event_at(&src, &bucket, t_old);
    sync_push(&src, &dest);

    assert_eq!(
        titles(&dest, &bucket),
        vec![
            (t_old, "old-but-synced".to_string()),
            (t_new, "recent window".to_string()),
        ],
        "deletions outside the lookback window stay on the documented limitation"
    );
}

#[test]
fn deletion_of_event_overlapping_lookback_reaches_destination() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-deletion-overlap", "phone");
    let resume = Utc::now();
    let old_start = resume - Duration::days(8);
    src.insert_events(
        &bucket,
        &[
            event_at(old_start, Duration::days(2), "overlaps-window"),
            event_at(
                resume - Duration::minutes(5),
                Duration::minutes(5),
                "recent",
            ),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    assert_eq!(titles(&dest, &bucket).len(), 2);
    delete_event_at(&src, &bucket, old_start);
    sync_push(&src, &dest);
    assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
}

#[test]
fn emptied_source_window_does_not_delete_destination_history() {
    // Absence is only evidence of a deletion when the source still shows
    // contemporaneous data. A reset/emptied source datastore must not be read
    // as "the owner deleted everything".
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-deletion-reset", "phone");
    let t0 = Utc::now() - Duration::minutes(40);
    let t1 = t0 + Duration::minutes(20);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(19), "keep-me"),
            event_at(t1, Duration::minutes(19), "keep-me-too"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);

    let ids: Vec<i64> = src
        .get_events(&bucket, None, None, None)
        .unwrap()
        .into_iter()
        .filter_map(|e| e.id)
        .collect();
    src.delete_events_by_id(&bucket, ids).unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);

    assert_eq!(
        titles(&dest, &bucket).len(),
        2,
        "an empty source window is not proof of deletion"
    );
}

#[test]
fn deletion_propagates_through_staging_to_a_third_device() {
    // The desktop pulls from the staging directory, not from the phone. A
    // deletion that stops at the first hop would leave the event on the
    // desktop, and a later desktop push could hand the stale copy back.
    let phone = Datastore::new_in_memory(false);
    let staging = Datastore::new_in_memory(false);
    let desktop = Datastore::new_in_memory(false);
    let bucket = create_bucket(&phone, "aw-watcher-android-deletion-hop", "phone");
    let desktop_bucket = format!("{bucket}-synced-from-phone");

    let t0 = Utc::now() - Duration::hours(2);
    let t1 = t0 + Duration::minutes(20);
    phone
        .insert_events(
            &bucket,
            &[
                event_at(t0, Duration::minutes(19), "keep-me"),
                event_at(t1, Duration::minutes(19), "delete-me"),
            ],
        )
        .unwrap();
    phone.force_commit().unwrap();

    sync_push(&phone, &staging);
    sync_pull(&staging, &desktop);
    assert_eq!(
        titles(&desktop, &desktop_bucket).len(),
        2,
        "precondition: both events reach the second hop"
    );

    delete_event_at(&phone, &bucket, t1);
    sync_push(&phone, &staging);
    sync_pull(&staging, &desktop);

    assert_eq!(
        titles(&desktop, &desktop_bucket),
        vec![(t0, "keep-me".to_string())],
        "the deletion must survive the staging hop"
    );
}

#[test]
fn historical_edit_recovers_after_sync_between_delete_and_insert() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-interrupted-edit", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    let edited_at = t0 + Duration::minutes(20);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(1), "older"),
            event_at(edited_at, Duration::minutes(1), "original"),
            event_at(t0 + Duration::minutes(40), Duration::minutes(1), "newest"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);

    // WebUI edits delete then insert. Sync can observe the committed gap.
    delete_event_at(&src, &bucket, edited_at);
    sync_push(&src, &dest);
    assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
    src.insert_events(
        &bucket,
        &[event_at(edited_at, Duration::minutes(1), "edited")],
    )
    .unwrap();
    src.force_commit().unwrap();
    for _ in 0..2 {
        sync_push(&src, &dest);
        assert_eq!(
            titles(&dest, &bucket),
            titles(&src, &bucket),
            "the replacement below the resume cursor must be recovered without duplicates"
        );
    }
}

#[test]
fn historical_repair_respects_start_date_and_clipped_copies() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-repair-start", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(1), "outside import"),
            event_at(t0 + Duration::minutes(10), Duration::minutes(2), "clipped"),
            event_at(t0 + Duration::minutes(40), Duration::minutes(1), "newest"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    let spec = SyncSpec {
        start: Some(t0 + Duration::minutes(11)),
        ..pruning_spec()
    };
    aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
    let before = titles(&dest, &bucket);
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].0, spec.start.unwrap());
    for _ in 0..2 {
        aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
        assert_eq!(titles(&dest, &bucket), before);
    }
}

#[test]
fn interrupted_historical_edit_recovers_through_staging() {
    let (phone, staging) = memory_pair();
    let desktop = Datastore::new_in_memory(false);
    let bucket = create_bucket(&phone, "aw-watcher-android-edit-gap-hop", "phone");
    let desktop_bucket = format!("{bucket}-synced-from-phone");
    let t0 = Utc::now() - Duration::hours(2);
    let edited_at = t0 + Duration::minutes(20);
    phone
        .insert_events(
            &bucket,
            &[
                event_at(t0, Duration::minutes(1), "older"),
                event_at(edited_at, Duration::minutes(1), "original"),
                event_at(t0 + Duration::minutes(40), Duration::minutes(1), "newest"),
            ],
        )
        .unwrap();
    phone.force_commit().unwrap();
    sync_push(&phone, &staging);
    sync_pull(&staging, &desktop);
    delete_event_at(&phone, &bucket, edited_at);
    sync_push(&phone, &staging);
    sync_pull(&staging, &desktop);
    assert_eq!(titles(&desktop, &desktop_bucket), titles(&phone, &bucket));
    phone
        .insert_events(
            &bucket,
            &[event_at(edited_at, Duration::minutes(1), "edited")],
        )
        .unwrap();
    phone.force_commit().unwrap();
    for _ in 0..2 {
        sync_push(&phone, &staging);
        sync_pull(&staging, &desktop);
        assert_eq!(titles(&staging, &bucket), titles(&phone, &bucket));
        assert_eq!(titles(&desktop, &desktop_bucket), titles(&phone, &bucket));
    }
}

#[test]
fn adjacent_event_deletion_reaches_destination() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-adjacent-delete", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    let deleted_at = t0 + Duration::minutes(1);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(1), "before"),
            event_at(deleted_at, Duration::minutes(1), "deleted"),
            event_at(t0 + Duration::minutes(2), Duration::minutes(1), "after"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    delete_event_at(&src, &bucket, deleted_at);
    for _ in 0..2 {
        sync_push(&src, &dest);
        assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
    }
}

#[test]
fn adjacent_historical_edit_recovers_through_staging() {
    let (phone, staging) = memory_pair();
    let desktop = Datastore::new_in_memory(false);
    let bucket = create_bucket(&phone, "aw-watcher-android-adjacent-edit", "phone");
    let desktop_bucket = format!("{bucket}-synced-from-phone");
    let t0 = Utc::now() - Duration::hours(2);
    let edited_at = t0 + Duration::minutes(2);
    phone
        .insert_events(
            &bucket,
            &[
                event_at(t0, Duration::minutes(1), "before"),
                event_at(edited_at, Duration::minutes(1), "original"),
                event_at(t0 + Duration::minutes(3), Duration::minutes(1), "after"),
            ],
        )
        .unwrap();
    phone.force_commit().unwrap();
    sync_push(&phone, &staging);
    sync_pull(&staging, &desktop);
    delete_event_at(&phone, &bucket, edited_at);
    sync_push(&phone, &staging);
    sync_pull(&staging, &desktop);
    assert_eq!(titles(&staging, &bucket), titles(&phone, &bucket));
    assert_eq!(titles(&desktop, &desktop_bucket), titles(&phone, &bucket));
    phone
        .insert_events(
            &bucket,
            &[event_at(edited_at, Duration::minutes(1), "edited")],
        )
        .unwrap();
    phone.force_commit().unwrap();
    for _ in 0..2 {
        sync_push(&phone, &staging);
        sync_pull(&staging, &desktop);
        assert_eq!(titles(&staging, &bucket), titles(&phone, &bucket));
        assert_eq!(titles(&desktop, &desktop_bucket), titles(&phone, &bucket));
    }
}

#[test]
fn endpoint_zero_duration_clipped_copy_survives_source_title_edit() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-endpoint-clip", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    let end = t0 + Duration::minutes(1);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::minutes(1), "original"),
            event_at(t0 + Duration::minutes(2), Duration::minutes(1), "later"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    let spec = SyncSpec {
        start: Some(end),
        ..pruning_spec()
    };
    aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
    let before = dest.get_events(&bucket, None, None, None).unwrap();
    assert_eq!(before.len(), 2);
    assert!(before
        .iter()
        .any(|event| event.timestamp == end && event.duration == Duration::zero()));
    delete_event_at(&src, &bucket, t0);
    src.insert_events(&bucket, &[event_at(t0, Duration::minutes(1), "edited")])
        .unwrap();
    src.force_commit().unwrap();
    for _ in 0..2 {
        // Without an import floor, only the endpoint geometry prevents both
        // pruning the live clip and duplicating it with the full source row.
        sync_push(&src, &dest);
        let after = dest.get_events(&bucket, None, None, None).unwrap();
        assert_eq!(after, before);
    }
}

#[test]
fn historical_repair_does_not_duplicate_heartbeat_merged_rows() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-merged-repair", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    // The incremental copy goes through heartbeat(), which merges adjacent
    // identical rows into one destination interval. The middle source row then
    // has no matching identity, end fingerprint or destination start, but the
    // merged interval still covers it.
    for minute in 0..3 {
        src.insert_events(
            &bucket,
            &[event_at(
                t0 + Duration::minutes(minute),
                Duration::minutes(1),
                "same",
            )],
        )
        .unwrap();
        src.force_commit().unwrap();
        sync_push(&src, &dest);
    }
    let total = |ds: &Datastore| -> Duration {
        ds.get_events(&bucket, None, None, None)
            .unwrap()
            .iter()
            .fold(Duration::zero(), |sum, e| sum + e.duration)
    };
    assert_eq!(total(&dest), Duration::minutes(3));
    for _ in 0..2 {
        sync_push(&src, &dest);
        assert_eq!(total(&dest), Duration::minutes(3));
    }
}

#[test]
fn historical_edit_inside_heartbeat_merged_row_does_not_duplicate_activity() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-merged-edit", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    for minute in 0..3 {
        src.insert_events(
            &bucket,
            &[event_at(
                t0 + Duration::minutes(minute),
                Duration::minutes(1),
                "same",
            )],
        )
        .unwrap();
        src.force_commit().unwrap();
        sync_push(&src, &dest);
    }
    let before = dest.get_events(&bucket, None, None, None).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].duration, Duration::minutes(3));
    delete_event_at(&src, &bucket, t0 + Duration::minutes(1));
    src.insert_events(
        &bucket,
        &[event_at(
            t0 + Duration::minutes(1),
            Duration::minutes(1),
            "edited",
        )],
    )
    .unwrap();
    src.force_commit().unwrap();
    for _ in 0..3 {
        sync_push(&src, &dest);
        // Without split provenance, keep the coalesced interval rather than
        // double-counting a replacement with a different payload inside it.
        assert_eq!(dest.get_events(&bucket, None, None, None).unwrap(), before);
    }
}

#[test]
fn deletion_of_end_clipped_duration_sibling_preserves_the_live_original() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-end-clipped-siblings", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::seconds(100), "same"),
            event_at(t0, Duration::seconds(200), "same"),
            event_at(
                t0 + Duration::seconds(50),
                Duration::seconds(10),
                "later-start",
            ),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    let deleted = src
        .get_events(&bucket, None, None, None)
        .unwrap()
        .into_iter()
        .find(|event| event.duration == Duration::seconds(100))
        .unwrap()
        .id
        .unwrap();
    src.delete_events_by_id(&bucket, vec![deleted]).unwrap();
    src.force_commit().unwrap();
    for _ in 0..3 {
        sync_push(&src, &dest);
        let events = dest.get_events(&bucket, None, None, None).unwrap();
        let same: Vec<_> = events
            .iter()
            .filter(|event| event.data["title"] == "same")
            .collect();
        assert_eq!(
            same.len(),
            1,
            "deleted sibling or clipped duplicate survived: {events:?}"
        );
        assert_eq!(same[0].timestamp, t0);
        assert_eq!(same[0].duration, Duration::seconds(200));
    }
}

#[test]
fn hydrated_long_interval_deletion_still_overlaps_lookback() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-hydrated-lookback", "phone");
    let resume = Utc::now() - Duration::hours(2);
    let start = resume - Duration::days(8);
    src.insert_events(
        &bucket,
        &[
            event_at(start, Duration::days(9), "long"),
            event_at(
                resume - Duration::minutes(1),
                Duration::minutes(1),
                "cursor",
            ),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    delete_event_at(&src, &bucket, start);
    for _ in 0..3 {
        sync_push(&src, &dest);
        assert_eq!(
            titles(&dest, &bucket),
            vec![(resume - Duration::minutes(1), "cursor".to_string())]
        );
    }
}

#[test]
fn shortening_a_straddling_interval_out_of_the_lookback_keeps_its_activity() {
    // A duration edit can move a straddling row's end before `lookback_start`.
    // The source window then omits it while the destination still overlaps,
    // which must not read as an owner deletion of the still-live prefix.
    let (src, dest) = memory_pair();
    let bucket = create_bucket(
        &src,
        "aw-watcher-android-shortened-out-of-lookback",
        "phone",
    );
    let resume = Utc::now() - Duration::hours(2);
    let start = resume - Duration::days(8);
    let cursor = resume - Duration::minutes(1);
    src.insert_events(
        &bucket,
        &[
            event_at(start, Duration::days(9), "long"),
            event_at(cursor, Duration::minutes(1), "cursor"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    delete_event_at(&src, &bucket, start);
    src.insert_events(&bucket, &[event_at(start, Duration::hours(12), "long")])
        .unwrap();
    src.force_commit().unwrap();
    let geometry = |ds: &Datastore| {
        let mut events = ds.get_events(&bucket, None, None, None).unwrap();
        events.sort_by_key(|e| e.timestamp);
        events
            .into_iter()
            .map(|e| (e.timestamp, e.duration, e.data["title"].clone()))
            .collect::<Vec<_>>()
    };
    for _ in 0..3 {
        sync_push(&src, &dest);
        assert_eq!(geometry(&dest), geometry(&src));
    }
}

#[test]
fn deleted_straddler_with_adjacent_predecessor_still_reaches_destination() {
    // The straddler probe sees an adjacent predecessor as a zero-duration row
    // at the deleted row's start; that must not count as a shortened edit.
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-straddler-predecessor", "phone");
    let resume = Utc::now() - Duration::hours(2);
    let start = resume - Duration::days(8);
    src.insert_events(
        &bucket,
        &[
            event_at(start - Duration::hours(1), Duration::hours(1), "before"),
            event_at(start, Duration::days(9), "long"),
            event_at(
                resume - Duration::minutes(1),
                Duration::minutes(1),
                "cursor",
            ),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    delete_event_at(&src, &bucket, start);
    for _ in 0..2 {
        sync_push(&src, &dest);
        assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
    }
}

#[test]
fn deleted_straddler_does_not_duplicate_an_edited_overlapping_predecessor() {
    // Range clipping moves a predecessor that crosses the straddler's start to
    // that start. Its edited payload must not be copied as a "replacement".
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-straddler-overlap", "phone");
    let resume = Utc::now() - Duration::hours(2);
    let start = resume - Duration::days(8);
    let before = start - Duration::hours(1);
    src.insert_events(
        &bucket,
        &[
            event_at(before, Duration::hours(2), "before"),
            event_at(start, Duration::days(9), "long"),
            event_at(
                resume - Duration::minutes(1),
                Duration::minutes(1),
                "cursor",
            ),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    delete_event_at(&src, &bucket, start);
    delete_event_at(&src, &bucket, before);
    src.insert_events(&bucket, &[event_at(before, Duration::hours(2), "edited")])
        .unwrap();
    src.force_commit().unwrap();
    for _ in 0..2 {
        sync_push(&src, &dest);
        // The predecessor edit is older than the lookback, so its old title
        // stays (documented limitation); it must not be copied a second time.
        assert_eq!(
            titles(&dest, &bucket),
            vec![
                (before, "before".to_string()),
                (resume - Duration::minutes(1), "cursor".to_string()),
            ]
        );
    }
}

#[test]
fn straddler_shortened_to_zero_duration_keeps_the_instant() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-straddler-zero", "phone");
    let resume = Utc::now() - Duration::hours(2);
    let start = resume - Duration::days(8);
    src.insert_events(
        &bucket,
        &[
            event_at(start, Duration::days(9), "long"),
            event_at(
                resume - Duration::minutes(1),
                Duration::minutes(1),
                "cursor",
            ),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    delete_event_at(&src, &bucket, start);
    src.insert_events(&bucket, &[event_at(start, Duration::zero(), "long")])
        .unwrap();
    src.force_commit().unwrap();
    for _ in 0..2 {
        sync_push(&src, &dest);
        assert_eq!(titles(&dest, &bucket), titles(&src, &bucket));
    }
}

#[test]
fn deleting_cursor_imports_crossing_replacement_without_losing_its_prefix() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-cursor-replacement", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::seconds(5), "keep"),
            event_at(t0 + Duration::seconds(10), Duration::seconds(10), "old"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    delete_event_at(&src, &bucket, t0 + Duration::seconds(10));
    src.insert_events(
        &bucket,
        &[event_at(
            t0 + Duration::seconds(15),
            Duration::seconds(10),
            "replacement",
        )],
    )
    .unwrap();
    src.force_commit().unwrap();
    for _ in 0..3 {
        sync_push(&src, &dest);
        let rows = dest.get_events(&bucket, None, None, None).unwrap();
        assert_eq!(rows.len(), 2);
        let replacement = rows
            .iter()
            .find(|row| row.data["title"] == "replacement")
            .unwrap();
        assert_eq!(replacement.timestamp, t0 + Duration::seconds(15));
        assert_eq!(replacement.duration, Duration::seconds(10));
    }
}

#[test]
fn deleting_merged_prefix_preserves_surviving_source_activity() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-merged-prefix-deletion", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    for minute in 0..3 {
        src.insert_events(
            &bucket,
            &[event_at(
                t0 + Duration::minutes(minute),
                Duration::minutes(1),
                "same",
            )],
        )
        .unwrap();
        src.force_commit().unwrap();
        sync_push(&src, &dest);
    }
    src.insert_events(
        &bucket,
        &[event_at(
            t0 + Duration::minutes(5),
            Duration::minutes(1),
            "cursor",
        )],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    let before = dest.get_events(&bucket, None, None, None).unwrap();
    assert_eq!(before.len(), 2);
    delete_event_at(&src, &bucket, t0);
    delete_event_at(&src, &bucket, t0 + Duration::minutes(2));
    src.insert_events(
        &bucket,
        &[event_at(
            t0 + Duration::minutes(2),
            Duration::minutes(1),
            "edited",
        )],
    )
    .unwrap();
    src.force_commit().unwrap();
    for _ in 0..3 {
        sync_push(&src, &dest);
        // Split provenance is unavailable: retaining stale merged activity is
        // preferable to deleting the two surviving minutes along with its prefix.
        assert_eq!(dest.get_events(&bucket, None, None, None).unwrap(), before);
    }
}

#[test]
fn fully_edited_merged_survivors_are_not_lost_before_backlog_advances_window() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-merged-all-edited", "phone");
    let t0 = Utc::now() - Duration::days(12);
    for minute in 0..3 {
        src.insert_events(
            &bucket,
            &[event_at(
                t0 + Duration::minutes(minute),
                Duration::minutes(1),
                "same",
            )],
        )
        .unwrap();
        src.force_commit().unwrap();
        sync_push(&src, &dest);
    }
    src.insert_events(
        &bucket,
        &[event_at(
            t0 + Duration::minutes(5),
            Duration::minutes(1),
            "cursor",
        )],
    )
    .unwrap();
    src.force_commit().unwrap();
    sync_push(&src, &dest);
    for minute in 0..3 {
        delete_event_at(&src, &bucket, t0 + Duration::minutes(minute));
    }
    src.insert_events(
        &bucket,
        &[
            event_at(t0 + Duration::minutes(1), Duration::minutes(1), "B"),
            event_at(t0 + Duration::minutes(2), Duration::minutes(1), "C"),
            event_at(t0 + Duration::days(10), Duration::minutes(1), "backlog"),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    for _ in 0..3 {
        sync_push(&src, &dest);
        let rows = dest.get_events(&bucket, None, None, None).unwrap();
        assert!(
            rows.iter()
                .any(|row| row.timestamp == t0 && row.duration == Duration::minutes(3)),
            "merged copy must retain surviving activity: {rows:?}"
        );
    }
}

#[test]
fn import_floor_clipped_straddler_shortening_preserves_live_suffix() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-floor-straddler", "phone");
    let t0 = Utc::now() - Duration::days(12);
    src.insert_events(
        &bucket,
        &[
            event_at(t0, Duration::days(8), "long"),
            event_at(
                t0 + Duration::days(10) - Duration::minutes(1),
                Duration::minutes(1),
                "cursor",
            ),
        ],
    )
    .unwrap();
    src.force_commit().unwrap();
    let spec = SyncSpec {
        start: Some(t0 + Duration::days(1)),
        ..pruning_spec()
    };
    aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
    delete_event_at(&src, &bucket, t0);
    src.insert_events(&bucket, &[event_at(t0, Duration::days(2), "long")])
        .unwrap();
    src.force_commit().unwrap();
    for _ in 0..3 {
        aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &spec).unwrap();
        let rows = dest.get_events(&bucket, None, None, None).unwrap();
        let row = rows
            .iter()
            .find(|row| row.data["title"] == "long")
            .expect("live suffix missing");
        assert_eq!(row.timestamp, t0 + Duration::days(1));
        assert_eq!(row.duration, Duration::days(1));
        assert_eq!(rows.len(), 2);
    }
}

/// A source restored from an older nonempty backup keeps its bucket creation
/// provenance and still has events in the window, so absence cannot tell it
/// from deliberate deletions. By default the destination keeps its rows.
#[test]
fn default_sync_keeps_rows_a_rolled_back_source_lacks() {
    let (src, dest) = memory_pair();
    let bucket = create_bucket(&src, "aw-watcher-android-rollback", "phone");
    let t0 = Utc::now() - Duration::hours(2);
    let old = [
        event_at(t0, Duration::minutes(1), "before-backup"),
        event_at(t0 + Duration::minutes(10), Duration::minutes(1), "newer-1"),
        event_at(t0 + Duration::minutes(20), Duration::minutes(1), "newer-2"),
    ];
    src.insert_events(&bucket, &old).unwrap();
    src.force_commit().unwrap();
    let default_spec = SyncSpec::default();
    aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &default_spec).unwrap();
    assert_eq!(titles(&dest, &bucket).len(), 3);

    // Roll the source back: the newer activity is gone from it, not deleted.
    delete_event_at(&src, &bucket, t0 + Duration::minutes(10));
    delete_event_at(&src, &bucket, t0 + Duration::minutes(20));
    for _ in 0..2 {
        aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &default_spec).unwrap();
        assert_eq!(
            titles(&dest, &bucket).len(),
            3,
            "default sync must not prune on absence alone"
        );
    }

    // Opting in accepts that limitation and mirrors the deletions.
    aw_sync::sync_datastores(&src, &dest, true, Some("device-phone"), &pruning_spec()).unwrap();
    assert_eq!(titles(&dest, &bucket).len(), 1);
}
