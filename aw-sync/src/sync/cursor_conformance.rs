//! Exercise the real cursor pull, not the public timestamp-only sync helper.
//! The oracle is the generated insert history, never a read from the source
//! or a call to the production privacy, reconciliation or fingerprint code.
use super::{create_datastore, open_or_create_cursor_ds, sync_datastores_with_cursor, SyncSpec};
use aw_models::{Bucket, Event};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use std::collections::BTreeMap;

const SRC: &str = "window";
const DEST: &str = "window-synced-from-peer";
// The first rule catches double filtering: redacted rows would disappear.
const RULES: &str = r#"[
    {"enabled":true,"field":"title","pattern":"^(omit|hidden)$","action":"drop"},
    {"enabled":true,"field":"title","pattern":"^secret","action":"redact","replacement":"hidden"}
]"#;

fn bucket(id: &str) -> Bucket {
    serde_json::from_value(json!({
        "id": id, "hostname": "peer", "type": "currentwindow", "client": "test"
    }))
    .unwrap()
}

fn event(seconds: i64, duration: i64, title: &str) -> Event {
    let epoch = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    Event {
        timestamp: epoch + Duration::seconds(seconds),
        duration: Duration::seconds(duration),
        data: serde_json::from_value(json!({"title": title})).unwrap(),
        id: None,
    }
}

// Compare multiplicities too: two distinct titles can redact to one fingerprint.
fn multiset(events: &[Event], project: bool) -> BTreeMap<(DateTime<Utc>, i64, String), usize> {
    let mut counts = BTreeMap::new();
    for e in events {
        let mut data = e.data.clone();
        if project {
            match data["title"].as_str().unwrap() {
                "omit" => continue,
                "secret-a" | "secret-b" => {
                    data.insert("title".into(), json!("hidden"));
                }
                _ => {}
            }
        }
        let key = (
            e.timestamp,
            e.duration.num_nanoseconds().unwrap(),
            serde_json::to_string(&data).unwrap(),
        );
        *counts.entry(key).or_default() += 1;
    }
    counts
}

#[test]
fn old_redacted_event_survives_new_same_timestamp_sibling() {
    let source = aw_datastore::Datastore::new_in_memory(false);
    let dest = aw_datastore::Datastore::new_in_memory(false);
    let cursors = aw_datastore::Datastore::new_in_memory(false);
    dest.set_key_value_and_commit("settings.privacy_filters", RULES)
        .unwrap();
    source.create_bucket(&bucket(SRC)).unwrap();
    let mut history = vec![event(0, 1, "secret-a"), event(30 * 86_400, 1, "recent")];
    source.insert_events(SRC, &history).unwrap();
    let pull = |expected: &[Event]| {
        sync_datastores_with_cursor(
            &source,
            &dest,
            false,
            None,
            &SyncSpec::default(),
            Some(&cursors),
            Some("peer"),
        )
        .unwrap();
        let actual = dest.get_events(DEST, None, None, None).unwrap();
        assert_eq!(multiset(&actual, false), multiset(expected, true));
    };
    pull(&history);
    // Only the sibling is above the cursor. The redacted row is too old
    // for the lookback pass to repair an erroneous deletion.
    let sibling = event(0, 2, "public");
    source
        .insert_events(SRC, std::slice::from_ref(&sibling))
        .unwrap();
    history.push(sibling);
    pull(&history);
    pull(&history);
    source.close();
    dest.close();
    cursors.close();
}

#[test]
fn dropped_replacement_retires_old_copy_and_preserves_live_siblings() {
    for (age, keep_sibling) in [
        (0, false),
        (0, true),
        (30 * 86_400, false),
        (30 * 86_400, true),
    ] {
        let source = aw_datastore::Datastore::new_in_memory(false);
        let dest = aw_datastore::Datastore::new_in_memory(false);
        let cursors = aw_datastore::Datastore::new_in_memory(false);
        dest.set_key_value_and_commit("settings.privacy_filters", RULES)
            .unwrap();
        source.create_bucket(&bucket(SRC)).unwrap();
        let pull = || {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &SyncSpec::default(),
                Some(&cursors),
                Some("peer"),
            )
            .unwrap();
        };
        let original = event(0, 1, "public");
        let sibling = event(0, 1, "secret-a");
        let latest = event(age + 60, 1, "recent");
        let mut expected = vec![latest.clone()];
        if keep_sibling {
            expected.push(sibling);
        }
        let mut initial = expected.clone();
        initial.push(original);
        source.insert_events(SRC, &initial).unwrap();
        pull();
        let id = source
            .get_events(SRC, None, None, None)
            .unwrap()
            .into_iter()
            .find(|e| e.data["title"] == "public")
            .unwrap()
            .id
            .unwrap();
        source.delete_events_by_id(SRC, vec![id]).unwrap();
        source.insert_events(SRC, &[event(0, 1, "omit")]).unwrap();
        for _ in 0..2 {
            pull();
            let actual = dest.get_events(DEST, None, None, None).unwrap();
            assert_eq!(
                multiset(&actual, false),
                multiset(&expected, true),
                "age={age}, keep_sibling={keep_sibling}"
            );
        }
        source.close();
        dest.close();
        cursors.close();
    }
}

#[test]
fn seeded_cursor_pulls_match_projected_source_multiset() {
    for seed in 1_u64..=16 {
        let mut state = seed;
        let mut draw = |n: u64| {
            // Fixed xorshift64 sequence so the failing seed reproduces on every target.
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let dir = tempfile::tempdir().unwrap();
        let db = |name: &str| dir.path().join(name);
        let source = create_datastore(&db("peer.db")).unwrap();
        source.create_bucket(&bucket(SRC)).unwrap();
        let checkpoint = db("cursors.db");
        let mut destination = db("local.db");
        let mut history = Vec::new();
        const MONTH: i64 = 30 * 86_400;
        for round in 0..6 {
            // Close and reopen the cursor and destination between passes. In
            // round 4 only the destination reverts to its round-0 snapshot.
            if round == 4 {
                destination = db("backup.db");
            }
            let dest = create_datastore(&destination).unwrap();
            if round == 4 {
                assert!(dest.get_event_count(DEST, None, None).unwrap() > 0);
            }
            let latest = event(MONTH + 60 * round, 1, "recent");
            if round == 0 {
                dest.set_key_value_and_commit("settings.privacy_filters", RULES)
                    .unwrap();
                // Upgrade: the newest row is already here, but no cursor exists.
                dest.create_bucket(&bucket(DEST)).unwrap();
                dest.insert_events(DEST, std::slice::from_ref(&latest))
                    .unwrap();
                dest.force_commit().unwrap();
            }
            let mut rows = vec![
                latest.clone(),
                event(0, 2, "secret-a"),
                event(0, 2, "secret-b"),
                event(1, 0, "omit"),
            ];
            for _ in 0..(2 + draw(7)) {
                if draw(4) == 0 {
                    rows.push(rows[draw(rows.len() as u64) as usize].clone());
                } else {
                    // Ties both inside and well outside the edit lookback.
                    let start = if draw(2) == 0 { 0 } else { MONTH - 60 };
                    let title = ["omit", "secret-a", "secret-b", "public"][draw(4) as usize];
                    rows.push(event(start + draw(6) as i64, draw(4) as i64, title));
                }
            }
            source.insert_events(SRC, &rows).unwrap();
            source.force_commit().unwrap();
            history.extend(rows);

            let pull = || {
                let cursors = open_or_create_cursor_ds(&checkpoint).unwrap();
                let result = sync_datastores_with_cursor(
                    &source,
                    &dest,
                    false,
                    None,
                    &SyncSpec::default(),
                    Some(&cursors),
                    Some("peer"),
                );
                cursors.close();
                result
            };
            // Reject the first page checkpoint after the destination write.
            // Retrying must not multiply identical or redacted copies.
            #[cfg(feature = "cli")]
            if round == 2 {
                let conn = rusqlite::Connection::open(&checkpoint).unwrap();
                conn.execute_batch(
                    "CREATE TRIGGER reject_progress BEFORE INSERT ON key_value
                     WHEN NEW.key LIKE 'sync.cursor.%'
                     BEGIN SELECT RAISE(ABORT, 'checkpoint fault'); END;",
                )
                .unwrap();
                let err = pull().unwrap_err();
                assert!(err.contains("checkpoint fault"), "seed={seed}: {err}");
                let partial = dest.get_events(DEST, None, None, None).unwrap();
                assert!(
                    partial.contains(&latest),
                    "seed={seed}: expected a durable first page"
                );
                conn.execute_batch("DROP TRIGGER reject_progress").unwrap();
            }
            for pass in 0..2 {
                pull()
                    .unwrap_or_else(|err| panic!("seed={seed}, round={round}, pass={pass}: {err}"));
                let actual = dest.get_events(DEST, None, None, None).unwrap();
                assert_eq!(
                    multiset(&actual, false),
                    multiset(&history, true),
                    "seed={seed}, round={round}, pass={pass}"
                );
            }
            dest.close();
            if round == 0 {
                // close() checkpoints the WAL before acknowledging.
                std::fs::copy(&destination, db("backup.db")).unwrap();
            }
        }
        source.close();
    }
}

#[test]
fn upgrade_rejoins_legacy_multipage_heartbeat_without_losing_real_siblings() {
    use super::{sync_datastores, BATCH_SIZE};
    use aw_datastore::Datastore;

    let month = 30 * 86_400;
    for (age, live_tail) in [(0, false), (month, false), (0, true), (month, true)] {
        let source = Datastore::new_in_memory(false);
        let dest = Datastore::new_in_memory(false);
        let cursors = Datastore::new_in_memory(false);
        source.create_bucket(&bucket(SRC)).unwrap();
        let spec = SyncSpec::default();
        let legacy = || sync_datastores(&source, &dest, false, None, &spec).unwrap();
        source.insert_events(SRC, &[event(0, 10, "work")]).unwrap();
        legacy();
        // Catch up via the real old multi-page path. It cannot heartbeat the
        // clipped tail onto its head after it has already written newer pages.
        source.heartbeat(SRC, event(10, 10, "work"), 1.0).unwrap();
        let newer: Vec<_> = (0..=BATCH_SIZE)
            .map(|i| event(age + 60 + i as i64, 1, "later"))
            .collect();
        source.insert_events(SRC, &newer).unwrap();
        legacy();
        let split = dest.get_events(DEST, None, None, None).unwrap();
        assert!(
            split.contains(&event(0, 10, "work")) && split.contains(&event(10, 10, "work")),
            "{split:?}"
        );
        // An unrelated overlapping source event must survive too.
        source.insert_events(SRC, &[event(13, 3, "work")]).unwrap();
        if live_tail {
            // The very same interval can now be an independent source event.
            // Recovering the full heartbeat must not discard this occurrence.
            source.insert_events(SRC, &[event(10, 10, "work")]).unwrap();
        }
        let expected = source.get_events(SRC, None, None, None).unwrap();
        assert!(expected.contains(&event(0, 20, "work")));
        for _ in 0..2 {
            sync_datastores_with_cursor(
                &source,
                &dest,
                false,
                None,
                &spec,
                Some(&cursors),
                Some("peer"),
            )
            .unwrap();
            let actual = dest.get_events(DEST, None, None, None).unwrap();
            assert_eq!(
                multiset(&actual, false),
                multiset(&expected, false),
                "age={age}, live_tail={live_tail}"
            );
        }
        source.close();
        dest.close();
        cursors.close();
    }
}
