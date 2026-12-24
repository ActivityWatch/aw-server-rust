use aw_datastore::Datastore;
use aw_server::{config::AWConfig, endpoints};
use rocket::http::{ContentType, Header, Status};
use rocket::local::blocking::Client;
use serde_json::{json, Value};
use std::sync::{Mutex, Once};

/// Warnings logged by any test in this binary, so a test can check what the
/// server said about the events it left out.
static LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        LOGS.lock().unwrap().push(record.args().to_string());
    }
    fn flush(&self) {}
}

fn capture_logs() {
    static INIT: Once = Once::new();
    // Before Rocket starts, which would otherwise install its own logger.
    INIT.call_once(|| {
        log::set_logger(&Capture).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
}

fn client() -> Client {
    capture_logs();
    let state = endpoints::ServerState::new(
        Datastore::new_in_memory(false),
        endpoints::AssetResolver::new(None),
        "test".to_string(),
    );
    Client::tracked(endpoints::build_rocket(state, AWConfig::default())).unwrap()
}

fn host() -> Header<'static> {
    Header::new("Host", "127.0.0.1:5600")
}

fn bucket() -> Value {
    json!({
        "id": "negative-duration", "type": "test", "client": "test", "hostname": "test",
        "events": [{"timestamp": "2026-01-01T00:00:05Z", "duration": -2, "data": {}}]
    })
}

fn assert_no_negative_events(client: &Client) {
    let response = client
        .get("/api/0/buckets/negative-duration/events")
        .header(host())
        .dispatch();
    if response.status() == Status::NotFound {
        return;
    }
    assert_eq!(response.status(), Status::Ok);
    let events: Value = response.into_json().unwrap();
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["duration"].as_f64().unwrap() >= 0.0),
        "negative event persisted: {events}"
    );
}

#[test]
fn new_bucket_import_does_not_persist_negative_duration() {
    let client = client();
    let response = client
        .post("/api/0/import")
        .header(ContentType::JSON)
        .header(host())
        .body(json!({"buckets": {"negative-duration": bucket()}}).to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_no_negative_events(&client);
}

#[test]
fn existing_bucket_import_does_not_persist_negative_duration() {
    let client = client();
    let mut metadata = bucket();
    metadata.as_object_mut().unwrap().remove("events");
    let response = client
        .post("/api/0/buckets/negative-duration")
        .header(ContentType::JSON)
        .header(host())
        .body(metadata.to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    let response = client
        .post("/api/0/import")
        .header(ContentType::JSON)
        .header(host())
        .body(json!({"buckets": {"negative-duration": bucket()}}).to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_no_negative_events(&client);
}

#[test]
fn bucket_create_does_not_persist_negative_duration() {
    let client = client();
    let response = client
        .post("/api/0/buckets/negative-duration")
        .header(ContentType::JSON)
        .header(host())
        .body(bucket().to_string())
        .dispatch();
    assert_eq!(response.status(), Status::BadRequest);
    assert_no_negative_events(&client);
}

#[test]
fn recreating_existing_bucket_with_negative_event_still_answers_304() {
    let client = client();
    let mut metadata = bucket();
    metadata.as_object_mut().unwrap().remove("events");
    let response = client
        .post("/api/0/buckets/negative-duration")
        .header(ContentType::JSON)
        .header(host())
        .body(metadata.to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    // Same body shape a watcher re-sends on startup, now carrying a bad event.
    let response = client
        .post("/api/0/buckets/negative-duration")
        .header(ContentType::JSON)
        .header(host())
        .body(bucket().to_string())
        .dispatch();
    assert_eq!(response.status(), Status::NotModified);
    assert_no_negative_events(&client);
}

#[test]
fn import_leaves_out_negative_events_and_logs_how_many() {
    let client = client();
    let backup = json!({
        "id": "three-events", "type": "test", "client": "test", "hostname": "test",
        "events": [
            {"timestamp": "2026-01-01T00:00:00Z", "duration": 2, "data": {"n": 1}},
            {"timestamp": "2026-01-01T00:00:05Z", "duration": -2, "data": {"n": 2}},
            {"timestamp": "2026-01-01T00:00:10Z", "duration": 3, "data": {"n": 3}}
        ]
    });
    let response = client
        .post("/api/0/import")
        .header(ContentType::JSON)
        .header(host())
        .body(json!({"buckets": {"three-events": backup}}).to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);

    let response = client
        .get("/api/0/buckets/three-events/events")
        .header(host())
        .dispatch();
    let events: Value = response.into_json().unwrap();
    let mut kept: Vec<i64> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["data"]["n"].as_i64().unwrap())
        .collect();
    kept.sort();
    assert_eq!(kept, vec![1, 3], "{events}");

    let logs = LOGS.lock().unwrap();
    assert!(
        logs.iter().any(|line| line
            == "Import left out 1 event(s) with a negative duration in bucket \"three-events\""),
        "{logs:?}"
    );
}

#[test]
fn zero_duration_events_are_still_imported() {
    let client = client();
    let mut zero = bucket();
    zero["events"][0]["duration"] = json!(0);
    let response = client
        .post("/api/0/import")
        .header(ContentType::JSON)
        .header(host())
        .body(json!({"buckets": {"negative-duration": zero}}).to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);

    let response = client
        .get("/api/0/buckets/negative-duration/events")
        .header(host())
        .dispatch();
    let events: Value = response.into_json().unwrap();
    assert_eq!(events.as_array().unwrap().len(), 1, "{events}");
    assert_eq!(events[0]["duration"].as_f64(), Some(0.0));
}

#[test]
fn error_reports_sub_millisecond_durations() {
    let client = client();
    let mut tiny = bucket();
    tiny["events"][0]["duration"] = json!(-0.0004);
    let response = client
        .post("/api/0/buckets/negative-duration")
        .header(ContentType::JSON)
        .header(host())
        .body(tiny.to_string())
        .dispatch();
    assert_eq!(response.status(), Status::BadRequest);
    let body: Value = response.into_json().unwrap();
    let message = body["message"].as_str().unwrap();
    assert!(message.ends_with("got -0.0004s"), "{message}");
}
