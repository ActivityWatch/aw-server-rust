//! Its own test binary, since a logger can only be installed once per process.
use std::sync::Mutex;

use aw_models::Event;
use chrono::{DateTime, Duration};
use log::{Level, LevelFilter, Log, Metadata, Record};
use serde_json::json;

static LEVELS: Mutex<Vec<Level>> = Mutex::new(Vec::new());

struct Recorder;

impl Log for Recorder {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }
    fn log(&self, record: &Record) {
        LEVELS.lock().unwrap().push(record.level());
    }
    fn flush(&self) {}
}

/// Overlaps are resolved, and a stored one is met again by every query.
#[test]
fn test_flood_overlap_does_not_warn() {
    log::set_logger(&Recorder).unwrap();
    log::set_max_level(LevelFilter::Debug);

    let now = DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
        .unwrap()
        .to_utc();
    let event = |start, duration, status: &str| Event {
        id: None,
        timestamp: now + Duration::seconds(start),
        duration: Duration::seconds(duration),
        data: json!({ "status": status }).as_object().unwrap().clone(),
    };
    let flooded = aw_transform::flood(
        vec![
            event(0, 5, "afk"),
            event(0, 100, "afk"),
            event(50, 100, "not-afk"),
        ],
        Duration::seconds(5),
    );

    let durations: Vec<_> = flooded.iter().map(|e| e.duration.num_seconds()).collect();
    assert_eq!(durations, [50, 100]);
    assert_eq!(*LEVELS.lock().unwrap(), [Level::Debug, Level::Debug]);
}
