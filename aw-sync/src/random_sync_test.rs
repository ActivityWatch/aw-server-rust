//! Random histories: new events, edits, writes that fail halfway and syncs, using fixed RNG seeds.
//! After every round both sides must hold the same events, and one more pass must write nothing.
//!
//! This is fuzz coverage, not deterministic replay: production HashMap iteration can change write
//! order, which changes where an injected failure lands and can change subsequent history edits.
//! A seed alone therefore need not reproduce a failure. The first failure prints the steps saved
//! from that actual run. `AW_SYNC_RANDOM_RUNS=1500` runs more seeds per mode.
use crate::{sync_datastores, AccessMethod, SyncSpec};
use aw_datastore::{Datastore, DatastoreError};
use aw_models::{Bucket, Event};
use chrono::{DateTime, Duration, Utc};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};

const SRC: &str = "w-peer";
const DST: &str = "w-peer-synced-from-peer";

/// Seeds per mode (32 modes).
const RUNS: u64 = 8;

struct Rng(u64);
impl Rng {
    fn n(&mut self, max: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % max
    }
    fn p(&mut self, percent: u64) -> bool {
        self.n(100) < percent
    }
}

fn floor_ms(t: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(t.timestamp_millis()).unwrap()
}

#[derive(Debug)]
struct Side {
    store: Datastore,
    floor: bool,
    /// Let this many writes through, then fail one.
    fail_in: Cell<Option<u64>>,
    /// How many events of the failing write are stored anyway.
    partial: Cell<u64>,
    writes: Cell<u64>,
    log: RefCell<Vec<String>>,
}
impl Side {
    /// `floor`: cut starts to whole milliseconds, as a Python aw-server does.
    fn new(floor: bool) -> Self {
        Side {
            store: Datastore::new_in_memory(false),
            floor,
            fail_in: Cell::new(None),
            partial: Cell::new(0),
            writes: Cell::new(0),
            log: RefCell::new(vec![]),
        }
    }
    fn input(&self, mut e: Event) -> Event {
        if self.floor {
            e.timestamp = floor_ms(e.timestamp);
        }
        e
    }
    fn hit(&self) -> bool {
        self.writes.set(self.writes.get() + 1);
        match self.fail_in.get() {
            Some(0) => {
                self.fail_in.set(None);
                true
            }
            Some(n) => {
                self.fail_in.set(Some(n - 1));
                false
            }
            None => false,
        }
    }
    fn bounds(
        &self,
        s: Option<DateTime<Utc>>,
        e: Option<DateTime<Utc>>,
    ) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        if !self.floor {
            return (s, e);
        }
        (
            s.map(floor_ms),
            e.map(|e| {
                if floor_ms(e) == e {
                    e
                } else {
                    floor_ms(e) + Duration::milliseconds(1)
                }
            }),
        )
    }
}
impl AccessMethod for Side {
    fn get_buckets(&self) -> Result<HashMap<String, Bucket>, String> {
        AccessMethod::get_buckets(&self.store)
    }
    fn get_bucket(&self, b: &str) -> Result<Bucket, DatastoreError> {
        self.store.get_bucket(b)
    }
    fn create_bucket(&self, b: &Bucket) -> Result<(), DatastoreError> {
        AccessMethod::create_bucket(&self.store, b)
    }
    fn get_events(
        &self,
        b: &str,
        s: Option<DateTime<Utc>>,
        e: Option<DateTime<Utc>>,
        l: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        let (s, e) = self.bounds(s, e);
        AccessMethod::get_events(&self.store, b, s, e, l)
    }
    fn get_event(&self, b: &str, id: i64) -> Result<Event, String> {
        AccessMethod::get_event(&self.store, b, id)
    }
    fn get_sync_state(&self, k: &str) -> Result<serde_json::Value, String> {
        AccessMethod::get_sync_state(&self.store, k)
    }
    fn set_sync_state(&self, k: &str, v: &serde_json::Value) -> Result<(), String> {
        AccessMethod::set_sync_state(&self.store, k, v)
    }
    fn insert_events(&self, b: &str, ev: Vec<Event>) -> Result<(), String> {
        let ev: Vec<_> = ev.into_iter().map(|e| self.input(e)).collect();
        if self.hit() {
            let k = (self.partial.get() as usize).min(ev.len());
            self.log
                .borrow_mut()
                .push(format!("insert {} of {} then FAIL", k, ev.len()));
            if k > 0 {
                AccessMethod::insert_events(&self.store, b, ev[..k].to_vec())?;
            }
            return Err("injected".into());
        }
        for e in &ev {
            self.log.borrow_mut().push(format!("insert {}", show(e)));
        }
        AccessMethod::insert_events(&self.store, b, ev)
    }
    fn get_event_count(&self, b: &str) -> Result<i64, String> {
        AccessMethod::get_event_count(&self.store, b)
    }
    fn heartbeat(&self, b: &str, e: Event, d: f64) -> Result<(), String> {
        let e = self.input(e);
        self.log
            .borrow_mut()
            .push(format!("heartbeat {}", show(&e)));
        if self.hit() {
            if self.partial.get() > 0 {
                AccessMethod::heartbeat(&self.store, b, e, d)?;
            }
            return Err("injected".into());
        }
        AccessMethod::heartbeat(&self.store, b, e, d)
    }
    fn delete_events_by_id(&self, b: &str, ids: Vec<i64>) -> Result<(), String> {
        self.log.borrow_mut().push(format!("delete {ids:?}"));
        if self.hit() {
            return Err("injected".into());
        }
        AccessMethod::delete_events_by_id(&self.store, b, ids)
    }
}

fn t0() -> DateTime<Utc> {
    "2026-11-29T14:00:00Z".parse().unwrap()
}
fn show(e: &Event) -> String {
    format!(
        "+{}us/{}us {} id={:?}",
        (e.timestamp - t0()).num_microseconds().unwrap(),
        e.duration.num_microseconds().unwrap(),
        e.data["t"].as_str().unwrap(),
        e.id
    )
}
fn key(e: &Event, floor: bool) -> (i64, i64, String) {
    let t = if floor {
        floor_ms(e.timestamp)
    } else {
        e.timestamp
    };
    (
        (t - t0()).num_microseconds().unwrap(),
        e.duration.num_microseconds().unwrap(),
        e.data["t"].as_str().unwrap().into(),
    )
}
fn bag(ev: &[Event], floor: bool) -> BTreeMap<(i64, i64, String), i64> {
    let mut m = BTreeMap::new();
    for e in ev {
        *m.entry(key(e, floor)).or_insert(0) += 1;
    }
    m
}
fn ev(us: i64, dur: i64, t: &str) -> Event {
    let mut d = serde_json::Map::new();
    d.insert("t".into(), t.into());
    Event::new(
        t0() + Duration::microseconds(us),
        Duration::microseconds(dur),
        d,
    )
}

#[derive(Clone, Copy, Debug)]
struct Mode {
    /// Events with the same or nearly the same start.
    ties: bool,
    overlap: bool,
    /// The destination / the source stores starts like a Python aw-server.
    python_dest: bool,
    python_source: bool,
    /// Writes to the destination fail.
    faults: bool,
    /// The source changes between two tries of a failed pass.
    grow: bool,
    /// The destination already holds doubled and cut-off rows. Only missing events count then:
    /// old surplus rows are left alone on purpose.
    dirty: bool,
}

/// Ok, or what went wrong. `steps` gets what was done, for the report: the order of writes can
/// differ between two runs of a seed, so a second run may not show the same failure.
fn run(seed: u64, m: Mode, steps: &mut Vec<String>) -> Result<(), String> {
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let src = Side::new(m.python_source);
    let dst = Side::new(m.python_dest);
    let b: Bucket = serde_json::from_value(
        serde_json::json!({"id": SRC, "type": "currentwindow", "hostname": "peer", "client": "x"}),
    )
    .unwrap();
    src.store.create_bucket(&b).unwrap();
    let titles = ["a", "b", "c"];
    // Nonzero durations end 3 us off the 10 us start grid, avoiding exact adjacency there.
    // Point events can still meet tied starts; Python millisecond flooring and damage below
    // can also introduce adjacency. This is not a no-adjacency precondition.
    let dur = |r: &mut Rng| match r.n(4) {
        0 => 0,
        1 => r.n(300) as i64 * 10 + 3,
        _ => r.n(120_000_000) as i64 / 10 * 10 + 3,
    };
    let mut last_start = 0i64;
    let mut max_end = 0i64;
    for round in 0..4 {
        if round > 0 {
            let mut all = AccessMethod::get_events(&src.store, SRC, None, None, None).unwrap();
            for _ in 0..r.n(3) {
                if all.is_empty() {
                    break;
                }
                // mostly the newest ones, as in real life
                let i = if r.p(60) {
                    r.n(3.min(all.len() as u64))
                } else {
                    r.n(all.len() as u64)
                } as usize;
                let mut e = all.remove(i);
                let what = r.n(3);
                if what != 0 {
                    e.data.insert("t".into(), titles[r.n(3) as usize].into());
                }
                if what != 1 {
                    e.duration = Duration::microseconds(dur(&mut r));
                }
                steps.push(format!("  edit   {}", show(&e)));
                AccessMethod::insert_events(&src.store, SRC, vec![e]).unwrap();
            }
            for e in AccessMethod::get_events(&src.store, SRC, None, None, None).unwrap() {
                max_end = max_end.max(key(&e, false).0 + key(&e, false).1);
            }
        }
        let mut new = vec![];
        for i in 0..r.n(14) + u64::from(round == 0) {
            let start = if m.ties && !(new.is_empty() && round > 0) && r.p(40) {
                last_start + r.n(2) as i64 * r.n(40) as i64 * 10
            } else if m.overlap && i > 0 {
                last_start + r.n(60_000_000) as i64 / 10 * 10
            } else {
                max_end.max(last_start) / 10 * 10 + 2_000 + r.n(60_000_000) as i64 / 10 * 10
            };
            let e = ev(start, dur(&mut r), titles[r.n(3) as usize]);
            last_start = start;
            max_end = max_end.max(start + key(&e, false).1);
            steps.push(format!("  new    {}", show(&e)));
            new.push(e);
        }
        let new: Vec<_> = new.into_iter().map(|e| src.input(e)).collect();
        AccessMethod::insert_events(&src.store, SRC, new).unwrap();
        let mut tries = 0;
        if m.dirty && round > 0 {
            let all = AccessMethod::get_events(&dst.store, DST, None, None, None).unwrap();
            for _ in 0..1 + r.n(3) {
                if all.is_empty() {
                    break;
                }
                let mut e = all[r.n(all.len() as u64) as usize].clone();
                match r.n(3) {
                    0 => {
                        e.id = None;
                    } // the same row twice
                    1 => {
                        e.id = None;
                        e.duration = e.duration / 2;
                    } // a cut-off copy beside it
                    _ => {
                        e.duration = e.duration / 2;
                    } // the row itself cut off
                }
                steps.push(format!("  damage {}", show(&e)));
                AccessMethod::insert_events(&dst.store, DST, vec![dst.input(e)]).unwrap();
            }
        }
        if m.faults && r.p(70) {
            dst.fail_in.set(Some(r.n(4)));
            dst.partial.set(r.n(7));
        }
        loop {
            tries += 1;
            dst.log.borrow_mut().clear();
            let res = sync_datastores(&src, &dst, false, None, &SyncSpec::default());
            steps.push(format!(
                "sync round {round} try {tries}: {:?}",
                res.as_ref().map(|_| ()).map_err(|e| e.to_string())
            ));
            steps.extend(dst.log.borrow().iter().map(|l| format!("    {l}")));
            if res.is_ok() {
                break;
            }
            if m.grow {
                // the source goes on while the target was away
                let mut all = AccessMethod::get_events(&src.store, SRC, None, None, None).unwrap();
                let i = r.n(3.min(all.len() as u64)) as usize;
                let mut e = all.remove(i);
                e.duration = Duration::microseconds(dur(&mut r));
                if r.p(30) {
                    e.data.insert("t".into(), titles[r.n(3) as usize].into());
                }
                steps.push(format!("  edit   {}", show(&e)));
                max_end = max_end.max(key(&e, false).0 + key(&e, false).1);
                AccessMethod::insert_events(&src.store, SRC, vec![e]).unwrap();
                for _ in 0..r.n(8) {
                    let start = max_end.max(last_start) / 10 * 10
                        + 2_000
                        + r.n(60_000_000) as i64 / 10 * 10;
                    let e = src.input(ev(start, dur(&mut r), titles[r.n(3) as usize]));
                    last_start = start;
                    max_end = max_end.max(start + key(&e, false).1);
                    steps.push(format!("  new    {}", show(&e)));
                    AccessMethod::insert_events(&src.store, SRC, vec![e]).unwrap();
                }
                if r.p(40) {
                    dst.fail_in.set(Some(r.n(4)));
                    dst.partial.set(r.n(7));
                }
            }
            if tries > 12 {
                return Err(format!("STUCK {}", res.err().unwrap()));
            }
        }
        dst.fail_in.set(None);
        let s = AccessMethod::get_events(&src.store, SRC, None, None, None).unwrap();
        let d = AccessMethod::get_events(&dst.store, DST, None, None, None).unwrap();
        let (bs, bd) = (bag(&s, m.python_dest), bag(&d, m.python_dest));
        let lost: i64 = bs
            .iter()
            .map(|(k, n)| (n - bd.get(k).unwrap_or(&0)).max(0))
            .sum();
        if (!m.dirty && bs != bd) || lost > 0 {
            let missing: i64 = bs
                .iter()
                .map(|(k, n)| (n - bd.get(k).unwrap_or(&0)).max(0))
                .sum();
            let extra: i64 = bd
                .iter()
                .map(|(k, n)| (n - bs.get(k).unwrap_or(&0)).max(0))
                .sum();
            for (name, rows, other) in [("SOURCE", &bs, &bd), ("DEST", &bd, &bs)] {
                steps.push(name.into());
                steps.extend(rows.iter().map(|(k, n)| {
                    let mark = if other.get(k) == Some(n) {
                        ""
                    } else {
                        "   <--"
                    };
                    format!("   {k:?} x{n}{mark}")
                }));
            }
            let kind = if s.len() > d.len() {
                "ROWS LOST"
            } else if s.len() < d.len() {
                "ROWS EXTRA"
            } else {
                "ROWS DIFFER"
            };
            return Err(format!(
                "{kind} round={round} tries={tries} missing={missing} extra={extra}"
            ));
        }
        let w = dst.writes.get();
        sync_datastores(&src, &dst, false, None, &SyncSpec::default())
            .map_err(|e| format!("IDLE ERR {e}"))?;
        if dst.writes.get() != w {
            return Err(format!("IDLE WRITES round={round}"));
        }
    }
    Ok(())
}

#[test]
fn random_histories_arrive_complete() {
    let runs = std::env::var("AW_SYNC_RANDOM_RUNS").map_or(RUNS, |v| {
        v.parse()
            .expect("AW_SYNC_RANDOM_RUNS must be a whole number")
    });
    assert!(runs > 0, "AW_SYNC_RANDOM_RUNS=0 would test nothing");
    let flags = [false, true];
    let mut failed = vec![];
    // (grow, python_source, dirty)
    for (grow, python_source, dirty) in [
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
    ] {
        for (ties, overlap, python_dest) in flags
            .into_iter()
            .flat_map(|t| flags.into_iter().map(move |o| (t, o)))
            .flat_map(|(t, o)| flags.into_iter().map(move |p| (t, o, p)))
        {
            let mode = Mode {
                ties,
                overlap,
                python_dest,
                python_source,
                faults: !dirty,
                grow,
                dirty,
            };
            // The first bad seed of a mode is enough.
            for seed in 1..=runs {
                let mut steps = vec![];
                if let Err(e) = run(seed, mode, &mut steps) {
                    if failed.is_empty() {
                        println!("steps of seed {seed}, {mode:?}:\n{}", steps.join("\n"));
                    }
                    failed.push((mode, seed, e));
                    break;
                }
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
