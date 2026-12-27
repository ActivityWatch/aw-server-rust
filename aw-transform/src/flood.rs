use std::cmp::{max, min};
use std::collections::BinaryHeap;

use aw_models::Event;
use chrono::{DateTime, Duration, Utc};

/// Fills short gaps between events and merges nearby events with the same data.
///
/// This is a port of aw-core's `flood()` and must stay in sync with it, since the Python and Rust
/// servers are expected to return the same results for the same query:
///     https://github.com/ActivityWatch/aw-core/blob/master/aw_transform/flood.py
///
/// "Flooding" performs two similar, but slightly different tasks:
///  - Flooding: removes gaps of at most `pulsetime` between events with different data, by
///    extending both events to the middle of the gap.
///  - Merging: merges overlapping events, and events separated by a gap of at most `pulsetime`,
///    that have the same data.
///
/// Events are processed in (timestamp, duration) order. The output never contains overlapping
/// events: where events with different data overlap, the later event takes precedence (see
/// ActivityWatch/activitywatch#1369), and what is left of the earlier one after it is kept.
/// Time that any event covers is never treated as a gap. Negative-duration
/// events are discarded before pairing so invalid imports cannot gain activity time. Zero-duration
/// markers inside an earlier event are skipped before pairing so they cannot take its time or
/// block a short gap. Standalone and endpoint markers can still bridge nearby events.
///
/// # Example
///
/// Example with forward-fill:
///
/// ```ignore
/// pulsetime: 1 second (one space)
/// input:  [a] [b] [c]
/// output: [a ][b ][c]
/// ```
///
/// Example with forward-fill and event merging:
///
/// ```ignore
/// pulsetime: 1 second (one space)
/// input:  [a] [a] [b ][b]
/// output: [a    ] [b    ]
/// ```
pub fn flood(events: Vec<Event>, pulsetime: Duration) -> Vec<Event> {
    let mut events = events;
    // Sort by (timestamp, duration) so shorter same-timestamp events come first.
    events.sort_by_key(|e| (e.timestamp, e.duration));
    let zero = Duration::zero();
    // Skip zero markers inside time that an earlier event covers. An outer event comes back once a
    // nested one has ended, so its whole span counts.
    //
    // Events that overlap directly or through others form a cluster. Split outer events around
    // nested ones here, before any gap is filled: time that an outer event covers is not a gap,
    // even if it lies between two nested events.
    let mut visible_events: Vec<Event> = Vec::with_capacity(events.len());
    let mut cluster: Vec<Event> = Vec::new();
    let mut covered_until = None;
    for event in events {
        if event.duration < zero {
            continue;
        }
        if event.duration == zero && covered_until.is_some_and(|end| event.timestamp < end) {
            continue;
        }
        if covered_until.is_some_and(|end| event.timestamp >= end) {
            resolve_nested(&mut cluster, &mut visible_events);
        }
        covered_until = max(covered_until, Some(event.calculate_endtime()));
        cluster.push(event);
    }
    resolve_nested(&mut cluster, &mut visible_events);
    let mut events = visible_events;

    // If negative gaps are smaller than this, prune them to become zero
    let negative_gap_trim_thres = Duration::milliseconds(100);

    // Overlaps are logged at debug level: they are resolved here, and a stored one comes back in
    // every query that covers it, so a warning floods the log.
    let mut logged_negative_gap_safe = false;
    let mut logged_negative_gap_unsafe = false;

    // Pairwise pass: each event is compared with the next one, which may be modified before it is
    // compared with its own successor.
    for i in 1..events.len() {
        let (head, tail) = events.split_at_mut(i);
        let e1 = &mut head[i - 1];
        let e2 = &mut tail[0];

        let e1_end = e1.calculate_endtime();
        let e2_end = e2.calculate_endtime();
        let gap = e2.timestamp - e1_end;

        if gap < zero && e1.data == e2.data {
            // Events with negative gap but same data can safely be merged
            if !logged_negative_gap_safe {
                debug!("Gap was of negative duration ({}s), but could be safely merged. This message will only show once per batch.", gap);
                logged_negative_gap_safe = true;
            }
            let start = min(e1.timestamp, e2.timestamp);
            let end = max(e1_end, e2_end);
            e1.timestamp = start;
            e1.duration = end - start;
            e2.timestamp = end;
            e2.duration = zero;
        } else if gap < -negative_gap_trim_thres {
            // Events with negative gap but differing data cannot be merged here, they are
            // resolved by the normalization pass below.
            if !logged_negative_gap_unsafe {
                debug!("Gap was of negative duration and could NOT be safely merged ({}s). This message will only show once per batch.", gap);
                logged_negative_gap_unsafe = true;
            }
        } else if gap > -negative_gap_trim_thres && gap <= pulsetime {
            if e1.data == e2.data {
                // Keep the longer event and extend it over the gap and the other event.
                if e1.duration >= e2.duration {
                    e1.duration = e2_end - e1.timestamp;
                    e2.timestamp = e2_end;
                    e2.duration = zero;
                } else {
                    e2.timestamp = e1.timestamp;
                    e2.duration = e2_end - e2.timestamp;
                    e1.duration = zero;
                }
            } else {
                // The gap is an interval of uncertainty: without evidence that either neighbour
                // owns more of it, split it at the midpoint.
                let midpoint = e1_end + gap / 2;
                e1.duration = midpoint - e1.timestamp;
                e2.timestamp = midpoint;
                e2.duration = e2_end - midpoint;
            }
        }
        // else: nothing to do, events not near each other
    }

    // The pairwise pass can modify an event after it was compared with its predecessor, and does
    // not resolve overlapping events with different data. Normalize the result so that it never
    // contains overlapping events, and adjacent same-data events are merged.
    events.retain(|e| e.duration > zero);
    normalize(events)
}

/// Moves a cluster of overlapping events to `out`, with its outer events split around nested ones.
fn resolve_nested(cluster: &mut Vec<Event>, out: &mut Vec<Event>) {
    if has_nested_event(cluster) {
        out.append(&mut normalize(std::mem::take(cluster)));
    } else {
        out.append(cluster);
    }
}

/// Whether an event with differing data ends before an earlier one does.
///
/// A difference below a millisecond doesn't count, as in aw-core.
fn has_nested_event(events: &[Event]) -> bool {
    let tolerance = Duration::milliseconds(1);
    let mut outer: Option<(&Event, DateTime<Utc>)> = None;
    for event in events {
        let end = event.calculate_endtime();
        match outer {
            Some((outer_event, outer_end)) if end < outer_end => {
                if outer_end - end >= tolerance && outer_event.data != event.data {
                    return true;
                }
            }
            _ => outer = Some((event, end)),
        }
    }
    false
}

/// Resolves overlaps: at each point in time the last event in the list that covers it wins, so the
/// rest of an outer event comes back once a nested one has ended. Touching pieces with the same
/// data are joined. All events must have a positive duration.
fn normalize(events: Vec<Event>) -> Vec<Event> {
    // (start, end, index)
    let mut spans: Vec<(DateTime<Utc>, DateTime<Utc>, usize)> = events
        .iter()
        .enumerate()
        .map(|(i, e)| (e.timestamp, e.calculate_endtime(), i))
        .collect();
    spans.sort_by_key(|&(start, _, i)| (start, i));

    let mut boundaries: Vec<DateTime<Utc>> = spans.iter().flat_map(|s| [s.0, s.1]).collect();
    boundaries.sort_unstable();
    boundaries.dedup();

    // (start, end, index of the event that wins)
    let mut pieces: Vec<(DateTime<Utc>, DateTime<Utc>, usize)> = Vec::with_capacity(events.len());
    // Started events by index. One that has ended is removed when it comes to the top.
    let mut active: BinaryHeap<(usize, DateTime<Utc>)> = BinaryHeap::new();
    let mut upcoming = spans.into_iter().peekable();
    for bounds in boundaries.windows(2) {
        let (start, end) = (bounds[0], bounds[1]);
        while let Some((_, event_end, i)) = upcoming.next_if(|s| s.0 <= start) {
            active.push((i, event_end));
        }
        while active.peek().is_some_and(|&(_, e)| e <= start) {
            active.pop();
        }
        let Some(&(winner, _)) = active.peek() else {
            continue;
        };
        match pieces.last_mut() {
            Some(last)
                if last.1 == start
                    && (last.2 == winner || events[last.2].data == events[winner].data) =>
            {
                last.1 = end;
            }
            _ => pieces.push((start, end, winner)),
        }
    }

    let mut remaining = vec![0usize; events.len()];
    for piece in &pieces {
        remaining[piece.2] += 1;
    }
    let mut events: Vec<Option<Event>> = events.into_iter().map(Some).collect();
    pieces
        .into_iter()
        .filter_map(|(start, end, i)| {
            remaining[i] -= 1;
            // Only an event that was split is copied.
            let mut event = if remaining[i] == 0 {
                events[i].take()?
            } else {
                events[i].clone()?
            };
            event.timestamp = start;
            event.duration = end - start;
            Some(event)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use chrono::DateTime;
    use chrono::Duration;
    use serde_json::json;

    use aw_models::Event;

    use super::flood;

    #[test]
    fn test_flood_merge() {
        // Test merging of events with the same data
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"test": json!(1)},
        };
        let e2 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:03Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"test": json!(1)},
        };
        let e_expected = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(4),
            data: json_map! {"test": json!(1)},
        };
        let res = flood(vec![e1, e2], Duration::seconds(5));
        assert_eq!(1, res.len());
        assert_eq!(&res[0], &e_expected);
    }

    #[test]
    fn test_flood_meet_in_middle() {
        // Test flood gap between two different events which should meet in the middle
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"test": json!(1)},
        };
        let e2 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:03Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"test": json!(2)},
        };
        let e1_expected = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(2),
            data: json_map! {"test": json!(1)},
        };
        let e2_expected = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:02Z").unwrap(),
            duration: Duration::seconds(2),
            data: json_map! {"test": json!(2)},
        };
        let res = flood(vec![e1, e2], Duration::seconds(5));
        assert_eq!(2, res.len());
        assert_eq!(&res[0], &e1_expected);
        assert_eq!(&res[1], &e2_expected);
    }

    #[test]
    fn test_flood_partial_overlap() {
        // Tests flooding an identical event contained within another event
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(10),
            data: json_map! {"type": "a"},
        };
        let e2 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:05Z").unwrap(),
            duration: Duration::seconds(10),
            data: json_map! {"type": "a"},
        };
        let e1_expected = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(15),
            data: json_map! {"type": "a"},
        };
        let res = flood(vec![e1, e2], Duration::seconds(5));
        assert_eq!(1, res.len());
        assert_eq!(&res[0], &e1_expected);
    }

    #[test]
    fn test_flood_containing() {
        // Tests flooding an identical event contained within another event
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(10),
            data: json_map! {"type": "a"},
        };
        let e2 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(5),
            data: json_map! {"type": "a"},
        };
        let res = flood(vec![e1.clone(), e2], Duration::seconds(5));
        assert_eq!(1, res.len());
        assert_eq!(&res[0], &e1);
    }

    #[test]
    fn test_flood_containing_diff() {
        // An event with different data contained within another event takes precedence while it
        // lasts, so that the result has no overlap (ActivityWatch/activitywatch#1369), and the
        // rest of the outer event comes after it.
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(10),
            data: json_map! {"type": "a"},
        };
        let e2 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(5),
            data: json_map! {"type": "b"},
        };
        let res = flood(vec![e1.clone(), e2.clone()], Duration::seconds(5));
        assert_eq!(3, res.len());
        let mut e1_head = e1.clone();
        e1_head.duration = Duration::seconds(1);
        let mut e1_tail = e1;
        e1_tail.timestamp = e2.calculate_endtime();
        e1_tail.duration = Duration::seconds(4);
        assert_eq!(&res[0], &e1_head);
        assert_eq!(&res[1], &e2);
        assert_eq!(&res[2], &e1_tail);
    }

    #[test]
    fn test_flood_same_timestamp() {
        // e1, stay same
        // e2, base merge (longest duration, this should be the duration selected)
        // e3, merge with e2
        // e4, stay same
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"status": "afk"},
        };
        let e2 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(5),
            data: json_map! {"status": "not-afk"},
        };
        let e3 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"status": "not-afk"},
        };
        let e4 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:06Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"status": "afk"},
        };
        let res = flood(
            vec![e1.clone(), e2.clone(), e3, e4.clone()],
            Duration::seconds(5),
        );
        assert_eq!(3, res.len());
        assert_eq!(&res[0], &e1);
        assert_eq!(&res[1], &e2);
        assert_eq!(&res[2], &e4);
    }

    #[test]
    fn test_flood_same_timestamp_duplicates() {
        // e1, stay same
        // e2, base merge
        // e3, merge with e2
        // e4, merge with e2 (longest duration, this should be the duration selected)
        // e5, stay same
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:00Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"status": "afk"},
        };
        let e2 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(5),
            data: json_map! {"status": "not-afk"},
        };
        let e3 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"status": "not-afk"},
        };
        let e4 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(10),
            data: json_map! {"status": "not-afk"},
        };
        let e5 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:11Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"status": "afk"},
        };
        let res = flood(
            vec![e1.clone(), e2, e3, e4.clone(), e5.clone()],
            Duration::seconds(5),
        );
        assert_eq!(3, res.len());
        assert_eq!(&res[0], &e1);
        assert_eq!(&res[1], &e4);
        assert_eq!(&res[2], &e5);
    }

    /// Event starting `start` seconds after 10:00:00Z, lasting `duration` seconds, with data
    /// `{"app": app}`.
    fn ev(start: f64, duration: f64, app: &str) -> Event {
        let base: DateTime<chrono::Utc> = DateTime::from_str("2026-01-01T10:00:00Z").unwrap();
        Event {
            id: None,
            timestamp: base + Duration::milliseconds((start * 1000.0) as i64),
            duration: Duration::milliseconds((duration * 1000.0) as i64),
            data: json_map! {"app": json!(app)},
        }
    }

    fn assert_no_overlap(events: &[Event]) {
        for pair in events.windows(2) {
            assert!(
                pair[0].calculate_endtime() <= pair[1].timestamp,
                "{:?} overlaps {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    // The following tests are the repros from ActivityWatch/aw-server-rust#746, where Rust and
    // aw-core disagreed. Expected results are aw-core's.

    #[test]
    fn test_flood_overlap_diff_data() {
        // activitywatch#1369: overlapping events with different data must not count time twice
        let res = flood(
            vec![ev(0., 10., "x"), ev(9., 10., "y")],
            Duration::seconds(5),
        );
        assert_eq!(res, vec![ev(0., 9., "x"), ev(9., 10., "y")]);
    }

    #[test]
    fn test_flood_doubly_nested() {
        let res = flood(
            vec![ev(0., 600., "a"), ev(100., 300., "b"), ev(200., 50., "c")],
            Duration::seconds(5),
        );
        assert_eq!(
            res,
            vec![
                ev(0., 100., "a"),
                ev(100., 100., "b"),
                ev(200., 50., "c"),
                ev(250., 150., "b"),
                ev(400., 200., "a"),
            ]
        );
    }

    #[test]
    fn test_flood_fills_gap_after_resumed_outer_event() {
        let pt = Duration::seconds(5);
        let res = flood(
            vec![ev(0., 600., "a"), ev(100., 100., "b"), ev(603., 1., "d")],
            pt,
        );
        assert_eq!(
            res,
            vec![
                ev(0., 100., "a"),
                ev(100., 100., "b"),
                ev(200., 401.5, "a"),
                ev(601.5, 2.5, "d"),
            ]
        );
        assert_eq!(flood(res.clone(), pt), res);
    }

    #[test]
    fn test_flood_drops_zero_duration() {
        let res = flood(
            vec![ev(0., 0., "x"), ev(60., 10., "y")],
            Duration::seconds(5),
        );
        assert_eq!(res, vec![ev(60., 10., "y")]);
    }

    #[test]
    fn test_flood_zero_duration_does_not_block_neighbour_gap() {
        // ActivityWatch/aw-core#201: a duration-0 marker between neighbours must
        // not prevent filling a pulsetime-sized gap. Reporter fixture, default
        // pulsetime=5. Times are seconds from 2000-01-01 (ev() epoch).
        let pt = Duration::seconds(5);
        let without_marker = flood(vec![ev(9., 1., "b"), ev(9., 7., "c"), ev(18., 1., "a")], pt);
        let with_marker = flood(
            vec![
                ev(9., 1., "b"),
                ev(9., 7., "c"),
                ev(12., 0., "marker"),
                ev(18., 1., "a"),
            ],
            pt,
        );
        let expected = vec![ev(9., 8., "c"), ev(17., 2., "a")];
        assert_eq!(without_marker, expected);
        assert_eq!(with_marker, expected);
        assert_eq!(flood(with_marker.clone(), pt), with_marker);
    }

    #[test]
    fn test_flood_zero_marker_inside_equal_data_merged_span() {
        let pt = Duration::seconds(5);
        let expected = vec![ev(0., 12.5, "a"), ev(12.5, 3.5, "b")];
        for overlapping in [
            vec![ev(0., 10., "a"), ev(5., 1., "a")],
            vec![ev(0., 10., "a"), ev(5., 1., "a"), ev(7., 0.5, "a")],
        ] {
            let mut without_marker = overlapping.clone();
            without_marker.push(ev(15., 1., "b"));
            assert_eq!(flood(without_marker, pt), expected);

            let mut with_marker = overlapping;
            with_marker.extend([ev(8., 0., "marker"), ev(15., 1., "b")]);
            let res = flood(with_marker, pt);
            assert_eq!(res, expected);
            assert_eq!(flood(res.clone(), pt), res);
        }
    }

    #[test]
    fn test_flood_negative_duration_does_not_bridge_gap() {
        let pt = Duration::seconds(5);
        let expected = vec![ev(0., 1., "a"), ev(7., 1., "b")];
        let res = flood(
            vec![ev(0., 1., "a"), ev(3., -1., "invalid"), ev(7., 1., "b")],
            pt,
        );
        assert_eq!(res, expected);
        assert_eq!(flood(res.clone(), pt), res);
        assert!(flood(vec![ev(3., -1., "invalid")], pt).is_empty());
    }

    #[test]
    fn test_flood_preserves_standalone_zero_duration_bridge() {
        let res = flood(
            vec![ev(0., 1., "a"), ev(5., 0., "marker"), ev(10., 1., "b")],
            Duration::seconds(5),
        );
        assert_eq!(
            res,
            vec![ev(0., 3., "a"), ev(3., 4.5, "marker"), ev(7.5, 3.5, "b")]
        );
        assert_eq!(
            res.iter().map(|e| e.duration).sum::<Duration>(),
            Duration::seconds(11)
        );
    }

    #[test]
    fn test_flood_zero_marker_in_the_rest_of_an_outer_event_is_skipped() {
        let res = flood(
            vec![
                ev(0., 10., "a"),
                ev(5., 1., "nested"),
                ev(8., 0., "marker"),
                ev(12., 1., "b"),
            ],
            Duration::seconds(5),
        );
        assert_eq!(
            res,
            vec![
                ev(0., 5., "a"),
                ev(5., 1., "nested"),
                ev(6., 5., "a"),
                ev(11., 2., "b")
            ]
        );
    }

    #[test]
    fn test_flood_zero_marker_at_endpoint_still_bridges() {
        let res = flood(
            vec![ev(0., 1., "a"), ev(1., 0., "marker"), ev(6., 1., "b")],
            Duration::seconds(5),
        );
        assert_eq!(
            res,
            vec![ev(0., 1., "a"), ev(1., 2.5, "marker"), ev(3.5, 3.5, "b")]
        );
    }

    #[test]
    fn test_flood_gap_after_nested_event_is_covered_by_the_outer_one() {
        // ActivityWatch/aw-core#241: "a" covers 7-10, so "nested" must not take it
        let res = flood(
            vec![ev(0., 10., "a"), ev(5., 2., "nested"), ev(12., 1., "b")],
            Duration::seconds(5),
        );
        assert_eq!(
            res,
            vec![
                ev(0., 5., "a"),
                ev(5., 2., "nested"),
                ev(7., 4., "a"),
                ev(11., 2., "b")
            ]
        );
    }

    #[test]
    fn test_flood_time_covered_by_an_outer_event_is_not_a_gap() {
        // ActivityWatch/aw-core#241: "a" covers 200-204, so "b" and "c" must not share it
        let pt = Duration::seconds(5);
        let res = flood(
            vec![ev(0., 600., "a"), ev(100., 100., "b"), ev(204., 96., "c")],
            pt,
        );
        assert_eq!(
            res,
            vec![
                ev(0., 100., "a"),
                ev(100., 100., "b"),
                ev(200., 4., "a"),
                ev(204., 96., "c"),
                ev(300., 300., "a"),
            ]
        );
        assert_eq!(flood(res.clone(), pt), res);
    }

    #[test]
    fn test_flood_equal_nested_events_do_not_erase_the_outer_event_between_them() {
        // ActivityWatch/aw-core#241: "b" for 1 s every 5 s is 10 s of "b", not 46 s
        let mut events = vec![ev(0., 60., "a")];
        events.extend((1..=10).map(|i| ev(i as f64 * 5., 1., "b")));
        let res = flood(events, Duration::seconds(5));
        let b = ev(0., 0., "b").data;
        let (in_b, in_a): (Vec<_>, Vec<_>) = res.iter().partition(|e| e.data == b);
        let total = |events: Vec<&Event>| events.iter().map(|e| e.duration).sum::<Duration>();
        assert_eq!(total(in_a), Duration::seconds(50));
        assert_eq!(total(in_b), Duration::seconds(10));
    }

    #[test]
    fn test_flood_covered_time_goes_to_the_last_event_that_covers_it() {
        // Compare with a second-by-second model. Filling gaps may only add time that no event
        // covers.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        for _ in 0..1000 {
            let n = 1 + next(9) as usize;
            let mut events: Vec<Event> = (0..n)
                .map(|_| {
                    let app = ["a", "b", "c"][next(3) as usize];
                    ev(next(60) as f64, next(20) as f64, app)
                })
                .collect();
            events.sort_by_key(|e| (e.timestamp, e.duration));
            let res = flood(events.clone(), Duration::seconds(5));
            assert_no_overlap(&res);
            for second in 0..80 {
                let t = ev(second as f64 + 0.5, 0., "").timestamp;
                let covers = |e: &&Event| e.timestamp <= t && t < e.calculate_endtime();
                if let Some(expected) = events.iter().rfind(covers) {
                    let got = res.iter().find(covers).map(|e| &e.data);
                    assert_eq!(got, Some(&expected.data), "{second} in {events:?}");
                }
            }
        }
    }

    #[test]
    fn test_flood_gap_equal_to_pulsetime() {
        // A gap of exactly pulsetime is filled, meeting in the middle
        let res = flood(
            vec![ev(0., 10., "x"), ev(15., 10., "y")],
            Duration::seconds(5),
        );
        assert_eq!(res, vec![ev(0., 12.5, "x"), ev(12.5, 12.5, "y")]);

        // A gap just above pulsetime is left alone
        let events = vec![ev(0., 10., "x"), ev(15.001, 10., "y")];
        assert_eq!(flood(events.clone(), Duration::seconds(5)), events);
    }

    #[test]
    fn test_flood_adjacent_same_data() {
        let res = flood(
            vec![ev(0., 10., "x"), ev(10., 10., "x")],
            Duration::seconds(5),
        );
        assert_eq!(res, vec![ev(0., 20., "x")]);
    }

    #[test]
    fn test_flood_merge_chains() {
        // Chains of same-data events merge into one event, whether adjacent or within pulsetime
        let pt = Duration::seconds(5);
        let adjacent = vec![ev(0., 10., "x"), ev(10., 10., "x"), ev(20., 10., "x")];
        assert_eq!(flood(adjacent, pt), vec![ev(0., 30., "x")]);

        let gaps = vec![ev(0., 10., "x"), ev(12., 1., "x"), ev(14., 1., "x")];
        assert_eq!(flood(gaps, pt), vec![ev(0., 15., "x")]);

        let then_other = vec![ev(0., 10., "x"), ev(12., 1., "x"), ev(14., 1., "y")];
        assert_eq!(
            flood(then_other, pt),
            vec![ev(0., 13.5, "x"), ev(13.5, 1.5, "y")]
        );
    }

    #[test]
    fn test_flood_merges_adjacent_randomized() {
        let mut seed: u64 = 0x6a09_e667_f3bc_c908;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        for _ in 0..500 {
            let n = next(12) as usize;
            let events: Vec<Event> = (0..n)
                .map(|_| {
                    let app = ["a", "b"][next(2) as usize];
                    ev(next(60) as f64, next(15) as f64, app)
                })
                .collect();
            let once = flood(events.clone(), Duration::seconds(5));
            // No two adjacent same-data events are left unmerged
            for pair in once.windows(2) {
                assert!(
                    pair[0].data != pair[1].data || pair[0].calculate_endtime() < pair[1].timestamp,
                    "{events:?} -> {once:?}"
                );
            }
        }
    }

    #[test]
    fn test_flood_pulsetime() {
        let events = vec![ev(0., 10., "x"), ev(20., 10., "y")];
        assert_eq!(flood(events.clone(), Duration::seconds(5)), events);
        assert_eq!(
            flood(events, Duration::seconds(10)),
            vec![ev(0., 15., "x"), ev(15., 15., "y")]
        );
    }

    #[test]
    fn test_flood_small_negative_gap_diff_data() {
        // Overlaps smaller than 100ms between differing events are split in the middle
        let res = flood(
            vec![ev(0., 10., "x"), ev(9.95, 10., "y")],
            Duration::seconds(5),
        );
        assert_eq!(res, vec![ev(0., 9.975, "x"), ev(9.975, 9.975, "y")]);
    }

    #[test]
    fn test_flood_later_event_wins() {
        // A later event overlapping several earlier ones truncates or removes them all
        let res = flood(
            vec![ev(0., 10., "x"), ev(2., 10., "y"), ev(2., 20., "z")],
            Duration::seconds(5),
        );
        assert_no_overlap(&res);
        assert_eq!(res, vec![ev(0., 2., "x"), ev(2., 20., "z")]);
    }

    #[test]
    fn test_flood_no_overlap_randomized() {
        // Deterministic pseudo-random inputs; the output must be sorted and free of overlap.
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        for _ in 0..500 {
            let n = next(12) as usize;
            let events: Vec<Event> = (0..n)
                .map(|_| {
                    let app = ["a", "b", "c"][next(3) as usize];
                    ev(next(60) as f64, next(15) as f64, app)
                })
                .collect();
            let res = flood(events, Duration::seconds(5));
            assert_no_overlap(&res);
            assert_eq!(flood(res.clone(), Duration::seconds(5)), res);
            assert!(res.iter().all(|e| e.duration > Duration::zero()));
        }
    }
}
