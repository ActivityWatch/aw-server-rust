use std::cmp::{max, Reverse};
use std::collections::{BTreeSet, BinaryHeap};

use aw_models::Event;
use chrono::{DateTime, Duration, Utc};

use crate::sort_by_timestamp;

/// Removes events not intersecting with the provided filter_events
///
/// Usually used to filter buckets unaware if the user is making any activity with an bucket which
/// is aware if the user is at the computer or not.
/// For example the events from aw-watcher-window should be called with filter_period_intersect
/// with the "not-afk" events from aw-watcher-afk to give events with durations of only when the
/// user is at the computer.
///
/// # Example
/// ```ignore
/// events:        [a          ][b   ]
/// filter_events: [     ]  [      ]
/// output:        [a    ]  [a ][b ]
/// ```
pub fn filter_period_intersect(events: Vec<Event>, filter_events: Vec<Event>) -> Vec<Event> {
    // This is a port of aw-core's filter_period_intersect, and must stay in sync with it:
    //     https://github.com/ActivityWatch/aw-core/blob/master/aw_transform/filter_period_intersect.py
    //
    // Intervals are treated as closed when either of them has zero duration: a zero-duration event
    // lying within a filter event (boundaries included) is kept, and an event containing a
    // zero-duration filter event yields a zero-duration part at that point.
    //
    // Negative-duration events (invalid imports, clock jumps) are discarded on both sides, like in
    // `flood`: an interval that ends before it starts has no time to keep, and passing one through
    // would make later duration sums lose time.
    if events.is_empty() || filter_events.is_empty() {
        return Vec::new();
    }

    let mut events = sort_by_timestamp(events);
    events.retain(|e| e.duration >= Duration::zero());
    if events.is_empty() {
        return Vec::new();
    }

    let mut filters: Vec<(DateTime<Utc>, DateTime<Utc>)> = filter_events
        .into_iter()
        .filter(|e| e.duration >= Duration::zero())
        .map(|e| (e.timestamp, e.calculate_endtime()))
        .collect();
    if filters.is_empty() {
        return Vec::new();
    }
    // Stable sort preserves the relative order of equal-start filter events (e.g. a zero-duration
    // filter event followed by a longer one starting at the same timestamp).
    filters.sort_by_key(|&(start, _)| start);

    let mut filtered_events = Vec::with_capacity(events.len());
    let mut is_sorted = true;
    let push_event = |out: &mut Vec<Event>, is_sorted: &mut bool, e: Event| {
        if *is_sorted {
            if let Some(prev) = out.last() {
                if e.timestamp < prev.timestamp {
                    *is_sorted = false;
                }
            }
        }
        out.push(e);
    };

    // Filter events, in start order, that have started by the end of an event seen so far and
    // have not ended before the latest event start. Events are sorted by start, so a filter event
    // that ends before one event starts can't intersect any later event and is dropped for good.
    // Events may overlap, so a later event can start within a filter event that an earlier,
    // longer event has already been walked past: it scans `live`, not just the filters after it.
    // Pruning the whole set (rather than advancing a start index) keeps one long filter event
    // from pinning every short filter event behind it (#959). Ended filter events are found
    // through `ends`, a min-heap on end time, so each event pays only for the filter events it
    // actually visits plus those that just ended, not for every live one.
    let mut live: BTreeSet<usize> = BTreeSet::new();
    let mut ends: BinaryHeap<Reverse<(DateTime<Utc>, usize)>> = BinaryHeap::new();
    let mut next_filter = 0;
    'events: for mut event in events {
        let e_orig_start = event.timestamp;
        let e_end = event.calculate_endtime();
        while next_filter < filters.len() && filters[next_filter].0 <= e_end {
            live.insert(next_filter);
            ends.push(Reverse((filters[next_filter].1, next_filter)));
            next_filter += 1;
        }
        while let Some(&Reverse((f_end, k))) = ends.peek() {
            if f_end >= e_orig_start {
                break;
            }
            ends.pop();
            live.remove(&k);
        }
        // Start of the part of the event that has not been emitted yet, so that overlapping
        // filter events don't emit the same time twice.
        let mut emitted_until: Option<DateTime<Utc>> = None;
        // Defer emitting the last matched part so we can move `event` into it instead of cloning.
        let mut pending: Option<(DateTime<Utc>, Duration)> = None;
        for &k in &live {
            let (f_start, f_end) = filters[k];
            let e_start = match emitted_until {
                Some(t) => max(t, e_orig_start),
                None => e_orig_start,
            };
            match intersection(e_start, e_end, f_start, f_end) {
                Some((start, end)) => {
                    if let Some((p_start, p_dur)) = pending.take() {
                        let mut e = event.clone();
                        e.timestamp = p_start;
                        e.duration = p_dur;
                        push_event(&mut filtered_events, &mut is_sorted, e);
                    }
                    if e_end <= f_end {
                        event.timestamp = start;
                        event.duration = end - start;
                        push_event(&mut filtered_events, &mut is_sorted, event);
                        continue 'events;
                    }
                    pending = Some((start, end - start));
                    emitted_until = Some(end);
                }
                // Event ended before filter event started, and so before every later one
                None if e_end <= f_start => break,
                // Event started after filter event ended
                None => {}
            }
        }
        if let Some((p_start, p_dur)) = pending {
            event.timestamp = p_start;
            event.duration = p_dur;
            push_event(&mut filtered_events, &mut is_sorted, event);
        }
    }
    // Parts of overlapping events are emitted per event, so put them back in time order
    if is_sorted {
        filtered_events
    } else {
        sort_by_timestamp(filtered_events)
    }
}

/// Intersection of the intervals `a` and `b`, with the semantics of `Timeslot.intersection` from
/// the `timeslot` Python package used by aw-core.
fn intersection(
    a_start: DateTime<Utc>,
    a_end: DateTime<Utc>,
    b_start: DateTime<Utc>,
    b_end: DateTime<Utc>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    if a_start <= b_start && b_end <= a_end {
        // b is within a
        Some((b_start, b_end))
    } else if a_start <= b_start && b_start < a_end {
        // End of a intersects start of b
        Some((b_start, a_end))
    } else if a_start < b_end && b_end <= a_end {
        // Start of a intersects end of b
        Some((a_start, b_end))
    } else if b_start <= a_start && a_end <= b_end {
        // a is within b
        Some((a_start, a_end))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use chrono::DateTime;
    use chrono::Duration;
    use chrono::Utc;
    use serde_json::json;

    use aw_models::Event;

    use super::filter_period_intersect;

    #[test]
    fn test_filter_period_intersect() {
        let e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"test": json!(1)},
        };
        let mut e2 = e1.clone();
        e2.timestamp = DateTime::from_str("2000-01-01T00:00:02Z").unwrap();
        let mut e3 = e1.clone();
        e3.timestamp = DateTime::from_str("2000-01-01T00:00:03Z").unwrap();
        let mut e4 = e1.clone();
        e4.timestamp = DateTime::from_str("2000-01-01T00:00:04Z").unwrap();
        let mut e5 = e1.clone();
        e5.timestamp = DateTime::from_str("2000-01-01T00:00:05Z").unwrap();

        let filter_event = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:02.5Z").unwrap(),
            duration: Duration::seconds(2),
            data: json_map! {"test": json!(1)},
        };

        let filtered_events =
            filter_period_intersect(vec![e1, e2, e3, e4, e5], vec![filter_event.clone()]);
        assert_eq!(filtered_events.len(), 3);
        assert_eq!(filtered_events[0].duration, Duration::milliseconds(500));
        assert_eq!(filtered_events[1].duration, Duration::milliseconds(1000));
        assert_eq!(filtered_events[2].duration, Duration::milliseconds(500));

        let dt: DateTime<Utc> = DateTime::from_str("2000-01-01T00:00:02.500Z").unwrap();
        assert_eq!(filtered_events[0].timestamp, dt);
        let dt: DateTime<Utc> = DateTime::from_str("2000-01-01T00:00:03.000Z").unwrap();
        assert_eq!(filtered_events[1].timestamp, dt);
        let dt: DateTime<Utc> = DateTime::from_str("2000-01-01T00:00:04.000Z").unwrap();
        assert_eq!(filtered_events[2].timestamp, dt);

        let timestamp_01s = DateTime::from_str("2000-01-01T00:00:01Z").unwrap();
        let e = Event {
            id: None,
            timestamp: timestamp_01s,
            duration: Duration::seconds(1),
            data: json_map! {"test": json!(1)},
        };
        let mut f2 = filter_event.clone();
        f2.timestamp = DateTime::from_str("2000-01-01T00:00:00Z").unwrap();
        f2.duration = Duration::milliseconds(1500);
        let res = filter_period_intersect(vec![e.clone()], vec![f2]);
        assert_eq!(res[0].timestamp, timestamp_01s);
        assert_eq!(res[0].duration, Duration::milliseconds(500));

        let timestamp_01_5s = DateTime::from_str("2000-01-01T00:00:01.5Z").unwrap();
        let mut f3 = filter_event.clone();
        f3.timestamp = timestamp_01_5s;
        f3.duration = Duration::milliseconds(1000);
        let res = filter_period_intersect(vec![e.clone()], vec![f3]);
        assert_eq!(res[0].timestamp, timestamp_01_5s);
        assert_eq!(res[0].duration, Duration::milliseconds(500));

        let mut f4 = filter_event.clone();
        f4.timestamp = DateTime::from_str("2000-01-01T00:00:01.5Z").unwrap();
        f4.duration = Duration::milliseconds(100);
        let res = filter_period_intersect(vec![e.clone()], vec![f4]);
        assert_eq!(res[0].timestamp, timestamp_01_5s);
        assert_eq!(res[0].duration, Duration::milliseconds(100));

        let mut f5 = filter_event.clone();
        f5.timestamp = DateTime::from_str("2000-01-01T00:00:00Z").unwrap();
        f5.duration = Duration::seconds(10);
        let res = filter_period_intersect(vec![e.clone()], vec![f5]);
        assert_eq!(res[0].timestamp, timestamp_01s);
        assert_eq!(res[0].duration, Duration::milliseconds(1000));
    }

    /// Event starting `start` seconds after 10:00:00Z, lasting `duration` seconds.
    fn ev(start: i64, duration: i64, app: &str) -> Event {
        let base: DateTime<Utc> = DateTime::from_str("2026-01-01T10:00:00Z").unwrap();
        Event {
            id: None,
            timestamp: base + Duration::seconds(start),
            duration: Duration::seconds(duration),
            data: json_map! {"app": json!(app)},
        }
    }

    #[test]
    fn test_filter_period_intersect_zero_duration() {
        // Repro from ActivityWatch/aw-server-rust#747
        let res = filter_period_intersect(vec![ev(5, 0, "x")], vec![ev(0, 10, "")]);
        assert_eq!(res, vec![ev(5, 0, "x")]);

        // Boundaries are included, like in aw-core
        let res = filter_period_intersect(vec![ev(0, 0, "x")], vec![ev(0, 10, "")]);
        assert_eq!(res, vec![ev(0, 0, "x")]);
        let res = filter_period_intersect(vec![ev(10, 0, "x")], vec![ev(0, 10, "")]);
        assert_eq!(res, vec![ev(10, 0, "x")]);

        // Outside of and between filter events they are dropped
        let res = filter_period_intersect(
            vec![ev(0, 0, "a"), ev(15, 0, "b"), ev(30, 0, "c")],
            vec![ev(5, 5, ""), ev(20, 5, "")],
        );
        assert_eq!(res, vec![]);

        // At the boundary of two adjacent filter events they are emitted once
        let res =
            filter_period_intersect(vec![ev(10, 0, "x")], vec![ev(0, 10, ""), ev(10, 10, "")]);
        assert_eq!(res, vec![ev(10, 0, "x")]);

        // Mixed with events that have a duration
        let res = filter_period_intersect(
            vec![
                ev(0, 3, "a"),
                ev(4, 0, "b"),
                ev(5, 5, "a"),
                ev(12, 0, "c"),
                ev(20, 0, "d"),
            ],
            vec![ev(2, 4, ""), ev(8, 4, "")],
        );
        assert_eq!(
            res,
            vec![
                ev(2, 1, "a"),
                ev(4, 0, "b"),
                ev(5, 1, "a"),
                ev(8, 2, "a"),
                ev(12, 0, "c")
            ]
        );
    }

    #[test]
    fn test_filter_period_intersect_zero_duration_filter() {
        // Like aw-core, an event containing a zero-duration filter event yields a zero-duration
        // part at that point.
        let res = filter_period_intersect(vec![ev(0, 1, "x")], vec![ev(0, 0, ""), ev(0, 10, "")]);
        assert_eq!(res, vec![ev(0, 0, "x"), ev(0, 1, "x")]);

        let res = filter_period_intersect(vec![ev(0, 10, "x")], vec![ev(5, 0, "")]);
        assert_eq!(res, vec![ev(5, 0, "x")]);
    }

    #[test]
    fn test_filter_period_intersect_overlapping_filters() {
        // Time covered by several filter events is emitted once
        let res = filter_period_intersect(vec![ev(0, 10, "x")], vec![ev(0, 6, ""), ev(4, 4, "")]);
        assert_eq!(res, vec![ev(0, 6, "x"), ev(6, 2, "x")]);

        // A filter event contained in an earlier one adds nothing, also when they end at the
        // same time
        for filter in [ev(2, 2, ""), ev(2, 4, "")] {
            let res = filter_period_intersect(vec![ev(0, 10, "x")], vec![ev(0, 6, ""), filter]);
            assert_eq!(res, vec![ev(0, 6, "x")]);
        }

        // A zero-duration filter event within time that was already emitted adds nothing
        let res = filter_period_intersect(
            vec![ev(0, 10, "x")],
            vec![ev(0, 6, ""), ev(4, 4, ""), ev(5, 0, "")],
        );
        assert_eq!(res, vec![ev(0, 6, "x"), ev(6, 2, "x")]);
    }

    #[test]
    fn test_filter_period_intersect_keeps_event_inside_a_longer_one() {
        // b lies within a, and a runs past the end of the filter event b lies in
        let res = filter_period_intersect(
            vec![ev(0, 10, "a"), ev(1, 1, "b")],
            vec![ev(0, 5, ""), ev(6, 2, "")],
        );
        assert_eq!(res, vec![ev(0, 5, "a"), ev(1, 1, "b"), ev(6, 2, "a")]);

        // b starts in the filter event a was walked past, and continues past it
        let ms = |start: i64, duration: i64, app: &str| {
            let mut e = ev(0, 0, app);
            e.timestamp += Duration::milliseconds(start);
            e.duration = Duration::milliseconds(duration);
            e
        };
        let res = filter_period_intersect(
            vec![ms(0, 10_500, "a"), ms(10_000, 10_000, "b")],
            vec![ms(0, 10_200, ""), ms(15_000, 15_000, "")],
        );
        assert_eq!(
            res,
            vec![
                ms(0, 10_200, "a"),
                ms(10_000, 200, "b"),
                ms(15_000, 5_000, "b")
            ]
        );

        // Unsorted overlapping events, like concat() of two buckets
        let res = filter_period_intersect(
            vec![
                ev(0, 4, "a"),
                ev(10, 10, "a"),
                ev(2, 10, "b"),
                ev(13, 1, "b"),
            ],
            vec![ev(1, 2, ""), ev(5, 6, ""), ev(12, 3, "")],
        );
        assert_eq!(
            res,
            vec![
                ev(1, 2, "a"),
                ev(2, 1, "b"),
                ev(5, 6, "b"),
                ev(10, 1, "a"),
                ev(12, 3, "a"),
                ev(13, 1, "b"),
            ]
        );

        // A filter event ending exactly where a later event starts is not reused for it, while
        // a zero-duration event at that point is still kept
        let res = filter_period_intersect(
            vec![ev(0, 10, "a"), ev(5, 3, "c"), ev(5, 0, "b")],
            vec![ev(0, 5, ""), ev(6, 1, "")],
        );
        assert_eq!(
            res,
            vec![ev(0, 5, "a"), ev(5, 0, "b"), ev(6, 1, "a"), ev(6, 1, "c")]
        );
    }

    #[test]
    fn test_filter_period_intersect_randomized() {
        // Deterministic pseudo-random non-overlapping events (with some zero-duration ones) and
        // non-overlapping filter events, like window and not-afk events.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        let sequence = |n: u64, min_duration: u64, next: &mut dyn FnMut(u64) -> u64| {
            let mut t = 0;
            let mut events = Vec::new();
            for k in 0..n {
                t += next(4) as i64;
                let d = if next(4) == 0 {
                    0
                } else {
                    (min_duration + next(6)) as i64
                };
                events.push(ev(t, d, &k.to_string()));
                t += d;
            }
            events
        };
        for _ in 0..2000 {
            let n_events = next(8);
            let n_filters = next(5);
            let events = sequence(n_events, 0, &mut next);
            let filters: Vec<Event> = sequence(n_filters, 1, &mut next)
                .into_iter()
                .filter(|f| f.duration > Duration::zero())
                .collect();
            let res = filter_period_intersect(events.clone(), filters.clone());

            let ctx = format!("events: {events:?}\nfilters: {filters:?}\nresult: {res:?}");
            assert!(
                res.windows(2)
                    .all(|w| w[0].calculate_endtime() <= w[1].timestamp),
                "{ctx}"
            );
            // Every part lies within its event and within a filter event
            for r in &res {
                assert!(
                    events.iter().any(|e| e.data == r.data
                        && e.timestamp <= r.timestamp
                        && r.calculate_endtime() <= e.calculate_endtime()),
                    "{ctx}"
                );
                assert!(
                    filters.iter().any(|f| f.timestamp <= r.timestamp
                        && r.calculate_endtime() <= f.calculate_endtime()),
                    "{ctx}"
                );
            }
            // The total duration is the total overlap between events and filter events
            let overlap: Duration = events
                .iter()
                .flat_map(|e| filters.iter().map(move |f| (e, f)))
                .map(|(e, f)| {
                    let start = e.timestamp.max(f.timestamp);
                    let end = e.calculate_endtime().min(f.calculate_endtime());
                    (end - start).max(Duration::zero())
                })
                .sum();
            let total: Duration = res.iter().map(|e| e.duration).sum();
            assert_eq!(total, overlap, "{ctx}");
            // Zero-duration events are kept once if they lie within a filter event
            for e in events.iter().filter(|e| e.duration == Duration::zero()) {
                let inside = filters
                    .iter()
                    .any(|f| f.timestamp <= e.timestamp && e.timestamp <= f.calculate_endtime());
                let count = res.iter().filter(|r| *r == e).count();
                assert_eq!(count, usize::from(inside), "{e:?}\n{ctx}");
            }
        }
    }

    #[test]
    fn test_filter_period_intersect_drops_negative_duration() {
        // ActivityWatch/aw-server-rust#908: a negative-duration event used to be returned unchanged.
        let res = filter_period_intersect(vec![ev(5, -3, "x")], vec![ev(0, 10, "")]);
        assert_eq!(res, vec![]);

        // A negative-duration filter event used to yield a negative-duration part.
        let res = filter_period_intersect(vec![ev(0, 10, "x")], vec![ev(5, -3, "")]);
        assert_eq!(res, vec![]);

        // Valid neighbours are unaffected.
        let res = filter_period_intersect(
            vec![ev(0, 2, "a"), ev(5, -3, "bad"), ev(8, 1, "b")],
            vec![ev(0, 10, "")],
        );
        assert_eq!(res, vec![ev(0, 2, "a"), ev(8, 1, "b")]);
        assert!(res.iter().all(|e| e.duration >= Duration::zero()));
    }

    #[test]
    fn test_filter_period_intersect_long_filter_does_not_pin_short_ones() {
        // ActivityWatch/aw-server-rust#959: one long filter event kept every short filter event
        // behind it in the scan, so each event rescanned them all (quadratic). The short filter
        // events end before any event starts; only the long one intersects.
        let n = 40_000;
        let mut filters = vec![ev(0, 1000, "")];
        filters.extend((0..n).map(|_| ev(1, 0, "")));
        let events: Vec<Event> = (0..n).map(|_| ev(999, 2, "x")).collect();
        let started = std::time::Instant::now();
        let res = filter_period_intersect(events, filters);
        assert_eq!(res.len(), n as usize);
        assert!(res.iter().all(|e| *e == ev(999, 1, "x")));
        // Quadratic takes ~24 s in a release build at this size (minutes in debug); linear takes
        // well under a second in release and a few in debug.
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn test_filter_period_intersect_long_event_does_not_rescan_later_filters() {
        // One event spanning everything admits every filter event at once; each short event after
        // it must stop at the first live filter instead of walking the ones far ahead of it.
        let n: i64 = 40_000;
        let mut events = vec![ev(0, 4 * n, "long")];
        events.extend((1..=n).map(|k| ev(k, 1, "short")));
        let mut filters = vec![ev(0, n + 1, "")];
        filters.extend((0..n).map(|k| ev(2 * n + 2 * k, 1, "")));
        let started = std::time::Instant::now();
        let res = filter_period_intersect(events, filters);
        // The long event yields one part per filter event, each short event one part.
        assert_eq!(res.len(), (1 + n + n) as usize);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn test_filter_period_intersect_move_and_multi_split_preserves_data() {
        // Exercises every emission path:
        // - 0 matches (dropped)
        // - 1 match with e_end <= f_end (moved directly)
        // - 1 match with e_end > f_end (moved via pending after loop)
        // - 3 matches (first two cloned from pending, last moved)
        // - overlapping event causing out-of-order emission (triggers final sort)
        let res = filter_period_intersect(
            vec![
                ev(0, 2, "dropped"),
                ev(5, 3, "single-inside"),
                ev(9, 4, "single-overhang"),
                ev(14, 20, "multi-split"),
                ev(16, 1, "nested-inside-multi"),
            ],
            vec![ev(4, 6, ""), ev(15, 3, ""), ev(20, 4, ""), ev(28, 3, "")],
        );
        assert_eq!(
            res,
            vec![
                ev(5, 3, "single-inside"),
                ev(9, 1, "single-overhang"),
                ev(15, 3, "multi-split"),
                ev(16, 1, "nested-inside-multi"),
                ev(20, 4, "multi-split"),
                ev(28, 3, "multi-split"),
            ]
        );
    }
}
