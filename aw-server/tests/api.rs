extern crate log;

extern crate rocket;

extern crate aw_datastore;
extern crate aw_server;

#[cfg(test)]
mod api_tests {
    use std::collections::HashMap;

    use rocket::http::{ContentType, Header, Status};
    use serde_json::{json, Value};

    use aw_server::config;
    use aw_server::endpoints;

    use aw_models::{Bucket, BucketsExport};
    use rocket::local::blocking::Client;

    fn setup_testserver() -> rocket::Rocket<rocket::Build> {
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let aw_config = config::AWConfig::default();
        endpoints::build_rocket(state, aw_config)
    }

    #[test]
    fn concurrent_identical_heartbeats_do_not_duplicate_stored_events() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (sender, receiver) = mpsc::channel();
        // A synchronous handler can block both Tokio workers and runtime drop.
        // Keep the watchdog outside that runtime; never join a stuck worker.
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(|| {
                // Rocket's async_test uses one worker. Heartbeat dispatch is
                // synchronous, so use two workers for parallel endpoint execution.
                let runtime = rocket::tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(concurrent_identical_heartbeats());
                drop(runtime);
            });
            let _ = sender.send(result);
        });
        match receiver.recv_timeout(Duration::from_secs(90)) {
            Ok(Ok(())) => {}
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(error) => panic!("concurrent heartbeat test did not finish within 90s: {error}"),
        }
    }

    async fn concurrent_identical_heartbeats() {
        use std::sync::Arc;
        use std::time::Duration;

        use rocket::local::asynchronous::Client as AsyncClient;
        use rocket::tokio::{sync::Barrier, task::JoinSet, time::timeout};

        let client = Arc::new(AsyncClient::untracked(setup_testserver()).await.unwrap());
        const WRITERS: usize = 8;
        // Fresh buckets cover racing first inserts as well as later merges.
        // Rotate and reverse request durations deterministically. The barrier
        // releases requests together without imposing a global dispatch lock.
        for round in 0..16 {
            let bucket = format!("heartbeat-race-{round}");
            let response = client
                .post(format!("/api/0/buckets/{bucket}"))
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(json!({"type": "test", "client": "test", "hostname": "test"}).to_string())
                .dispatch()
                .await;
            assert_eq!(response.status(), Status::Ok);
            // Alternate cold buckets and buckets with an existing last event.
            if round % 2 == 1 {
                let response = client
                    .post(format!("/api/0/buckets/{bucket}/heartbeat?pulsetime=10"))
                    .header(ContentType::JSON)
                    .header(Header::new("Host", "127.0.0.1:5600"))
                    .body(
                        json!({
                            "timestamp": "2026-01-05T09:00:00Z", "duration": 0,
                            "data": {"app": "Code", "title": "concurrent-heartbeat"}
                        })
                        .to_string(),
                    )
                    .dispatch()
                    .await;
                assert_eq!(response.status(), Status::Ok);
            }
            let durations: Vec<_> = (0..WRITERS)
                .map(|i| {
                    let rotated = (i + round) % WRITERS;
                    if round % 2 == 0 {
                        rotated
                    } else {
                        WRITERS - rotated - 1
                    }
                })
                .collect();
            let schedule = format!("round={round}, request durations={durations:?}");
            let barrier = Arc::new(Barrier::new(WRITERS));
            let mut tasks = JoinSet::new();
            for (request, duration) in durations.into_iter().enumerate() {
                let client = Arc::clone(&client);
                let barrier = Arc::clone(&barrier);
                let endpoint = format!("/api/0/buckets/{bucket}/heartbeat?pulsetime=10");
                tasks.spawn(async move {
                    let payload = json!({
                        "timestamp": "2026-01-05T09:00:00Z", "duration": duration,
                        "data": {"app": "Code", "title": "concurrent-heartbeat"}
                    });
                    barrier.wait().await;
                    let response = client
                        .post(endpoint)
                        .header(ContentType::JSON)
                        .header(Header::new("Host", "127.0.0.1:5600"))
                        .body(payload.to_string())
                        .dispatch()
                        .await;
                    (request, response.status(), response.into_string().await)
                });
            }
            timeout(Duration::from_secs(30), async {
                while let Some(result) = tasks.join_next().await {
                    let (request, status, body) = result.expect(&schedule);
                    assert_eq!(
                        status,
                        Status::Ok,
                        "{schedule}, request={request}, body={body:?}"
                    );
                }
            })
            .await
            .unwrap_or_else(|_| panic!("heartbeat requests timed out: {schedule}"));

            let response = client
                .get(format!("/api/0/buckets/{bucket}/events?limit=-1"))
                .header(Header::new("Host", "127.0.0.1:5600"))
                .dispatch()
                .await;
            assert_eq!(response.status(), Status::Ok, "{schedule}");
            let body = response.into_string().await.unwrap();
            let events: Vec<Value> = serde_json::from_str(&body).unwrap();
            // All requests have the same timestamp and data, so any second
            // stored event is a duplicate pair. Keep the production write lock:
            // this guards the observable endpoint contract under racing callers,
            // not a claim to reproduce the historical bug behind that lock.
            assert_eq!(
                events.len(),
                1,
                "duplicate stored events: {schedule}, {body}"
            );
            assert_eq!(
                events[0]["duration"].as_f64(),
                Some((WRITERS - 1) as f64),
                "a racing shorter heartbeat lost the longest duration: {schedule}, {body}"
            );
        }
    }

    #[test]
    fn export_includes_pending_writes_and_preserves_headers_and_missing_bucket_errors() {
        let server = setup_testserver();
        let datastore = server
            .state::<endpoints::ServerState>()
            .unwrap()
            .datastore
            .clone();
        let bucket: Bucket = serde_json::from_value(json!({
            "id": "live", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        datastore.create_bucket(&bucket).unwrap();
        let event = aw_models::Event::default();
        let inserted = datastore.insert_events("live", &[event]).unwrap();
        // No force_commit: exports must see writes acknowledged by the worker.
        let client = Client::untracked(server).unwrap();
        for path in ["/api/0/export", "/api/0/buckets/live/export"] {
            let response = client
                .get(path)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .dispatch();
            assert_eq!(response.status(), Status::Ok);
            assert_eq!(response.content_type(), Some(ContentType::JSON));
            assert_eq!(
                response.headers().get_one("Content-Disposition"),
                Some("attachment; filename=\"aw-bucket-export_live.json\"")
            );
            let body: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
            assert_eq!(
                body["buckets"]["live"]["events"],
                serde_json::to_value(&inserted).unwrap()
            );
        }
        let response = client
            .get("/api/0/buckets/missing/export")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(response.status(), Status::NotFound);
        let body: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
        assert!(body["message"].as_str().unwrap().contains("does not exist"));
    }

    #[test]
    fn json_exports_take_a_date_range() {
        let server = setup_testserver();
        let datastore = server
            .state::<endpoints::ServerState>()
            .unwrap()
            .datastore
            .clone();
        let bucket: Bucket = serde_json::from_value(json!({
            "id": "days", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        datastore.create_bucket(&bucket).unwrap();
        // One hour a day on 3, 4 and 5 November, plus one running over midnight into the 4th.
        let events: Vec<aw_models::Event> = [
            ("2026-11-03T09:00:00Z", 3600.0, "monday"),
            ("2026-11-03T23:30:00Z", 3600.0, "midnight"),
            ("2026-11-04T09:00:00Z", 3600.0, "tuesday"),
            ("2026-11-05T09:00:00Z", 3600.0, "wednesday"),
        ]
        .iter()
        .map(|(timestamp, duration, title)| {
            serde_json::from_value(
                json!({"timestamp": timestamp, "duration": duration, "data": {"title": title}}),
            )
            .unwrap()
        })
        .collect();
        datastore.insert_events("days", &events).unwrap();
        let client = Client::untracked(server).unwrap();
        let export = |path: &str| {
            let response = client
                .get(path)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .dispatch();
            let status = response.status();
            let body: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
            (status, body)
        };
        let titles = |body: &Value| -> Vec<String> {
            let mut titles: Vec<String> = body["buckets"]["days"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["data"]["title"].as_str().unwrap().to_owned())
                .collect();
            titles.sort();
            titles
        };

        let range = "start=2026-11-04T00:00:00Z&end=2026-11-05T00:00:00Z";
        for path in [
            format!("/api/0/buckets/days/export?{range}"),
            format!("/api/0/export?{range}"),
        ] {
            let (status, body) = export(&path);
            assert_eq!(status, Status::Ok, "{path}");
            assert_eq!(titles(&body), ["midnight", "tuesday"], "{path}");
            // The event running over midnight is cut at the start of the range.
            let midnight = body["buckets"]["days"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["data"]["title"] == "midnight")
                .unwrap()
                .clone();
            assert_eq!(midnight["timestamp"], "2026-11-04T00:00:00Z");
            assert_eq!(midnight["duration"], 1800.0);
        }

        // Without a range, the whole bucket, as before.
        let (_, body) = export("/api/0/buckets/days/export");
        assert_eq!(
            titles(&body),
            ["midnight", "monday", "tuesday", "wednesday"]
        );
        // One side only.
        let (_, body) = export("/api/0/buckets/days/export?start=2026-11-05T00:00:00Z");
        assert_eq!(titles(&body), ["wednesday"]);

        for bad in [
            "start=yesterday",
            "end=2026-11-05",
            "start=3000-01-01T00:00:00Z",
        ] {
            for path in [
                format!("/api/0/buckets/days/export?{bad}"),
                format!("/api/0/export?{bad}"),
            ] {
                let (status, body) = export(&path);
                assert_eq!(status, Status::BadRequest, "{path}");
                assert!(body["message"].is_string(), "{path}");
            }
        }
    }

    #[test]
    fn export_all_empty_uses_plural_filename_and_opens_before_body() {
        let server = setup_testserver();
        let client = Client::untracked(server).unwrap();
        let response = client
            .get("/api/0/export")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(response.status(), Status::Ok);
        assert_eq!(response.content_type(), Some(ContentType::JSON));
        assert_eq!(
            response.headers().get_one("Content-Disposition"),
            Some("attachment; filename=\"aw-buckets-export.json\"")
        );
        let body: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
        assert_eq!(body["buckets"], json!({}));
    }

    #[test]
    fn unread_export_body_does_not_block_datastore() {
        let server = setup_testserver();
        let datastore = server
            .state::<endpoints::ServerState>()
            .unwrap()
            .datastore
            .clone();
        let bucket: Bucket = serde_json::from_value(json!({
            "id": "big", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        datastore.create_bucket(&bucket).unwrap();
        let mut event = aw_models::Event::default();
        event
            .data
            .insert("blob".into(), json!("x".repeat(128 * 1024)));
        datastore.insert_events("big", &[event]).unwrap();

        let client = Client::untracked(server).unwrap();
        let response = client
            .get("/api/0/buckets/big/export")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(response.status(), Status::Ok);

        // Let Command::Export start. A client-paced pipe would fill here and
        // stall the worker; staging to a tempfile must not.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (tx, rx) = std::sync::mpsc::channel();
        let ds = datastore.clone();
        std::thread::spawn(move || {
            let _ = tx.send(ds.get_buckets());
        });
        rx.recv_timeout(std::time::Duration::from_secs(3))
            .expect("datastore worker blocked by unread export body")
            .unwrap();

        let body: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
        assert_eq!(
            body["buckets"]["big"]["events"][0]["data"]["blob"]
                .as_str()
                .unwrap()
                .len(),
            128 * 1024
        );
    }

    #[test]
    fn csv_export_returns_csv_with_correct_headers_and_missing_bucket_errors() {
        let server = setup_testserver();
        let datastore = server
            .state::<endpoints::ServerState>()
            .unwrap()
            .datastore
            .clone();
        let bucket: Bucket = serde_json::from_value(json!({
            "id": "testbucket", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        datastore.create_bucket(&bucket).unwrap();
        let mut event = aw_models::Event {
            duration: chrono::Duration::nanoseconds(1_500_000),
            ..Default::default()
        };
        event.data.insert("app".into(), json!("firefox"));
        event
            .data
            .insert("title".into(), json!("A \"quoted\" title"));
        event.data.insert("formula".into(), json!("=cmd|calc"));
        let inserted = datastore.insert_events("testbucket", &[event]).unwrap();

        let client = Client::untracked(server).unwrap();
        let response = client
            .get("/api/0/buckets/testbucket/export/csv")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(response.status(), Status::Ok);
        assert_eq!(
            response.content_type(),
            Some(ContentType::new("text", "csv"))
        );
        assert_eq!(
            response.headers().get_one("Content-Disposition"),
            Some("attachment; filename=\"aw-events-export-testbucket.csv\"")
        );
        let body = response.into_string().unwrap();
        // Header row
        assert!(body.starts_with("id,timestamp,duration,"), "header: {body}");
        // Quoted field for title with embedded double-quote
        assert!(
            body.contains("\"A \"\"quoted\"\" title\""),
            "quoting: {body}"
        );
        // Sub-millisecond duration is not truncated to 0.001000000
        assert!(body.contains("0.001500000"), "duration: {body}");
        // Spreadsheet formula prefixes are neutralized
        assert!(body.contains("'=cmd|calc"), "formula: {body}");
        // Event id present
        let event_id = inserted[0].id.unwrap().to_string();
        assert!(body.contains(&event_id), "id in body: {body}");

        // Missing bucket → 404 with JSON body
        let response = client
            .get("/api/0/buckets/nosuchbucket/export/csv")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(response.status(), Status::NotFound);
        let body: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
        assert!(body["message"].as_str().unwrap().contains("does not exist"));
    }

    #[test]
    fn test_bucket() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Get empty list of buckets
        let mut res = client
            .get("/api/0/buckets/")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let buckets: HashMap<String, Bucket> =
            serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(buckets.len(), 0);

        // Try to fetch non-existing bucket
        res = client
            .get("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotFound);

        // Create bucket
        res = client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "id",
                "type": "type",
                "client": "client",
                "hostname": "hostname"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Try to create bucket which already exists
        res = client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "id",
                "type": "type",
                "client": "client",
                "hostname": "hostname"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotModified);
        // A 304 response cannot carry a body (RFC 9110, section 15.4.5).
        // Rocket 0.5.4 drops it before it reaches the client.
        assert_eq!(res.into_string().unwrap_or_default(), "");

        // Get list of buckets (1 bucket)
        res = client
            .get("/api/0/buckets/")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let buckets: HashMap<String, Bucket> =
            serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(buckets.len(), 1);
        let bucket = buckets.get("id").unwrap();
        assert_eq!(bucket.id, "id");
        assert_eq!(bucket._type, "type");
        assert_eq!(bucket.client, "client");
        assert_eq!(bucket.hostname, "hostname");
        assert!(bucket.events.is_none());
        assert_eq!(bucket.metadata.start, None);
        assert_eq!(bucket.metadata.end, None);

        // Get newly created bucket
        res = client
            .get("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        // Validate output
        let bucket: Bucket = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(bucket.id, "id");
        assert_eq!(bucket._type, "type");
        assert_eq!(bucket.client, "client");
        assert_eq!(bucket.hostname, "hostname");
        assert!(bucket.events.is_none());
        assert_eq!(bucket.metadata.start, None);
        assert_eq!(bucket.metadata.end, None);

        // Get non-existing bucket
        res = client
            .get("/api/0/buckets/invalid_bucket")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotFound);

        // Delete bucket
        res = client
            .delete("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Try (and fail) to get deleted bucket
        res = client
            .get("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotFound);

        // Get empty list of buckets
        let res = client
            .get("/api/0/buckets/")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let buckets: HashMap<String, Bucket> =
            serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(buckets.len(), 0);
    }

    #[test]
    fn test_bucket_hostname_validation() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // A client-supplied hostname containing whitespace is rejected
        let res = client
            .post("/api/0/buckets/spacey")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "spacey",
                "type": "type",
                "client": "client",
                "hostname": "my phone"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);
        assert_eq!(
            res.into_string().unwrap(),
            r#"{"message":"Invalid hostname \"my phone\": hostname may not contain whitespace"}"#
        );

        // The rejected bucket was not created
        let res = client
            .get("/api/0/buckets/spacey")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotFound);

        // An already-existing bucket keeps the established "already exists" response
        // even if the re-create payload carries a whitespace hostname. Watchers
        // idempotently re-create their bucket on startup, so a legacy bucket stored
        // under a spacey hostname must not start hard-failing every boot.
        let res = client
            .post("/api/0/buckets/existing")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "existing",
                "type": "type",
                "client": "client",
                "hostname": "hostname"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let res = client
            .post("/api/0/buckets/existing")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "existing",
                "type": "type",
                "client": "client",
                "hostname": "my phone"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotModified);

        // The "!local" sentinel bypasses validation (resolved server-side)
        let res = client
            .post("/api/0/buckets/localbucket")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "localbucket",
                "type": "type",
                "client": "client",
                "hostname": "!local"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
    }
    #[test]
    fn test_bulk_delete_events() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        let res = client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"id":"id","type":"type","client":"client","hostname":"hostname"}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Five non-mergeable events, ids 1..=5
        let events: Vec<String> = (1..=5)
            .map(|i| {
                format!(
                    r#"{{"timestamp":"2018-01-01T01:01:0{i}Z","duration":0.5,"data":{{"n":{i}}}}}"#
                )
            })
            .collect();
        let res = client
            .post("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(format!("[{}]", events.join(",")))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Mixed known, unknown and duplicate ids: only the 3 distinct existing ones count
        let res = client
            .post("/api/0/buckets/id/events/delete")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"ids":[1,3,3,5,999]}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(res.into_string().unwrap(), "3");

        let res = client
            .get("/api/0/buckets/id/events/count")
            .header(host.clone())
            .dispatch();
        assert_eq!(res.into_string().unwrap(), "2");

        // Empty list is a no-op
        let res = client
            .post("/api/0/buckets/id/events/delete")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"ids":[]}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(res.into_string().unwrap(), "0");

        // Unknown bucket is a 404
        let res = client
            .post("/api/0/buckets/nope/events/delete")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"ids":[1]}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotFound);

        // Oversized id lists are rejected before any work is done
        let huge: Vec<String> = (0..10_001).map(|i| i.to_string()).collect();
        let res = client
            .post("/api/0/buckets/id/events/delete")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(format!(r#"{{"ids":[{}]}}"#, huge.join(",")))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::PayloadTooLarge);
    }

    #[test]
    fn test_events() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Create bucket
        let res = client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "id",
                "type": "type",
                "client": "client",
                "hostname": "hostname"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Insert a single event
        let res = client
            .post("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"[{
                "timestamp": "2018-01-01T01:01:01Z",
                "duration": 1.0,
                "data": {}
            }]"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(
            res.into_string().unwrap(),
            r#"[{"id":1,"timestamp":"2018-01-01T01:01:01Z","duration":1.0,"data":{}}]"#
        );

        // Get inserted event
        let res = client
            .get("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(
            res.into_string().unwrap(),
            r#"[{"id":1,"timestamp":"2018-01-01T01:01:01Z","duration":1.0,"data":{}}]"#
        );

        // Heartbeat
        let res = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=2")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "timestamp": "2018-01-01T01:01:02Z",
                "duration": 1.0,
                "data": {}
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        // After the fix for #559, the heartbeat response includes the DB event ID
        assert_eq!(
            res.into_string().unwrap(),
            r#"{"id":1,"timestamp":"2018-01-01T01:01:01Z","duration":2.0,"data":{}}"#
        );

        // Get heartbeat event
        let res = client
            .get("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(
            res.into_string().unwrap(),
            r#"[{"id":1,"timestamp":"2018-01-01T01:01:01Z","duration":2.0,"data":{}}]"#
        );

        // Delete event
        client
            .delete("/api/0/buckets/id/events/1")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();

        // Get deleted event
        let res = client
            .get("/api/0/buckets/id/events/1")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotFound);

        // Get eventcount
        let res = client
            .get("/api/0/buckets/id/events/count")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(res.into_string().unwrap(), "0");

        // Get eventcount with an invalid time filter
        let res = client
            .get("/api/0/buckets/id/events/count?start=not-a-date")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);

        // Out-of-range dates are rejected rather than reaching the datastore
        for path in [
            "/api/0/buckets/id/events/count?start=9999-01-01T00:00:00Z",
            "/api/0/buckets/id/events?end=1000-01-01T00:00:00Z",
        ] {
            let res = client
                .get(path)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .dispatch();
            assert_eq!(res.status(), rocket::http::Status::BadRequest, "{path}");
        }

        // The datastore still answers afterwards
        let res = client
            .get("/api/0/buckets/id/events/count")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Delete bucket
        let res = client
            .delete("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
    }

    #[test]
    fn test_negative_duration_rejected() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Create bucket
        client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(r#"{"id":"id","type":"test","client":"test","hostname":"127.0.0.1"}"#)
            .dispatch();

        // Insert event with negative duration — must be rejected with 400
        let res = client
            .post("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(r#"[{"timestamp":"2018-01-01T01:01:01Z","duration":-5.0,"data":{}}]"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);
        // Confirm the rejected event was NOT stored
        let count_res = client
            .get("/api/0/buckets/id/events/count")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(count_res.into_string().unwrap(), "0");

        // Zero duration is allowed
        let res = client
            .post("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(r#"[{"timestamp":"2018-01-01T01:01:01Z","duration":0.0,"data":{}}]"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let stored_events = || {
            client
                .get("/api/0/buckets/id/events")
                .header(Header::new("Host", "127.0.0.1:5600"))
                .dispatch()
                .into_json::<serde_json::Value>()
                .unwrap()
        };
        let events_before = stored_events();

        // Heartbeat with negative pulsetime — must be rejected with 400
        let res = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=-1")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(r#"{"timestamp":"2018-01-01T01:01:01Z","duration":1.0,"data":{}}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);
        // Confirm the rejected heartbeat did not alter stored events
        let count_res = client
            .get("/api/0/buckets/id/events/count")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(count_res.into_string().unwrap(), "1");
        assert_eq!(stored_events(), events_before);

        // Heartbeat with zero pulsetime is allowed
        let res = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=0")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(r#"{"timestamp":"2018-01-01T01:01:01Z","duration":1.0,"data":{}}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let events_before = stored_events();
        let count_before = client
            .get("/api/0/buckets/id/events/count")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch()
            .into_string()
            .unwrap();

        // Heartbeat with negative duration — rejected like POST /events
        let res = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=10")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(r#"{"timestamp":"2018-01-01T01:01:02Z","duration":-5.0,"data":{}}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);

        assert_eq!(stored_events(), events_before);

        // Sub-millisecond negative durations must remain visible in the error.
        for duration in ["-0.0005", "-0.000000001"] {
            let res = client
                .post("/api/0/buckets/id/heartbeat?pulsetime=10")
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(format!(
                    r#"{{"timestamp":"2018-01-01T01:01:02Z","duration":{duration},"data":{{}}}}"#
                ))
                .dispatch();
            assert_eq!(res.status(), rocket::http::Status::BadRequest);
            let error = res.into_string().unwrap();
            assert!(error.contains(&format!("got {duration}s")), "{error}");
            assert_eq!(stored_events(), events_before);
        }

        // Non-finite pulsetime — rejected
        for pt in ["NaN", "inf"] {
            let res = client
                .post(format!("/api/0/buckets/id/heartbeat?pulsetime={pt}"))
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(r#"{"timestamp":"2018-01-01T01:01:03Z","duration":1.0,"data":{}}"#)
                .dispatch();
            assert_eq!(
                res.status(),
                rocket::http::Status::BadRequest,
                "pulsetime={pt}"
            );
            assert_eq!(stored_events(), events_before, "pulsetime={pt}");
        }
        let count_res = client
            .get("/api/0/buckets/id/events/count")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(count_res.into_string().unwrap(), count_before);
    }

    #[test]
    fn test_out_of_range_timestamp_rejected() {
        // Events are stored as nanoseconds since the epoch (1677-2262). An event
        // outside that range used to panic the datastore worker, after which
        // every request failed until the server was restarted.
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = || Header::new("Host", "127.0.0.1:5600");
        let count = |client: &Client| {
            client
                .get("/api/0/buckets/id/events/count")
                .header(host())
                .dispatch()
                .into_string()
                .unwrap()
        };

        client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"id":"id","type":"test","client":"test","hostname":"127.0.0.1"}"#)
            .dispatch();

        // A start past 2262, and a valid start whose end is past 2262. The
        // batch also holds a valid event: nothing in it may be stored.
        for body in [
            r#"[{"timestamp":"2018-01-01T00:00:00Z","duration":1.0,"data":{}},
                {"timestamp":"3000-01-01T00:00:00Z","duration":1.0,"data":{}}]"#,
            r#"[{"timestamp":"2262-04-01T00:00:00Z","duration":3000000.0,"data":{}}]"#,
        ] {
            let res = client
                .post("/api/0/buckets/id/events")
                .header(ContentType::JSON)
                .header(host())
                .body(body)
                .dispatch();
            assert_eq!(res.status(), rocket::http::Status::BadRequest, "{body}");
        }
        assert_eq!(count(&client), "0");

        let res = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=10")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"timestamp":"3000-01-01T00:00:00Z","duration":0.0,"data":{}}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);

        // Importing a new bucket with such an event fails without creating it.
        let res = client
            .post("/api/0/import")
            .header(ContentType::JSON)
            .header(host())
            .body(
                r#"{"buckets": {"imported": {"id": "imported", "type": "t", "client": "c",
                    "hostname": "h", "events": [
                        {"timestamp": "3000-01-01T00:00:00Z", "duration": 1.0, "data": {}}
                    ]}}}"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);
        let res = client
            .get("/api/0/buckets/imported")
            .header(host())
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::NotFound);

        // The datastore is still alive and accepts valid events.
        let res = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=10")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"timestamp":"2018-01-01T00:00:00Z","duration":0.0,"data":{}}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(count(&client), "1");
    }

    #[test]
    fn test_far_future_event_returns_400_without_poisoning_the_write_lock() {
        // #873: a timestamp far enough in the future that `timestamp + duration`
        // overflows chrono's representable range used to panic inside the
        // `write_lock` critical section. That poisoned the Mutex, so every later
        // write returned 500 until the server restarted. Both write endpoints must
        // reject such an event with 400 and leave the lock usable.
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = || Header::new("Host", "127.0.0.1:5600");
        let count = |client: &Client| {
            client
                .get("/api/0/buckets/id/events/count")
                .header(host())
                .dispatch()
                .into_string()
                .unwrap()
        };

        client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"id":"id","type":"test","client":"test","hostname":"127.0.0.1"}"#)
            .dispatch();

        // `duration` is ~285 years, so the end overflows even a far-future start.
        let far_future_heartbeat = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=1")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"timestamp":"+262000-01-01T00:00:00Z","duration":9000000000,"data":{}}"#)
            .dispatch();
        assert_eq!(
            far_future_heartbeat.status(),
            rocket::http::Status::BadRequest
        );
        assert_eq!(count(&client), "0");

        let far_future_events = client
            .post("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"[{"timestamp":"+262000-01-01T00:00:00Z","duration":9000000000,"data":{}}]"#)
            .dispatch();
        assert_eq!(far_future_events.status(), rocket::http::Status::BadRequest);
        assert_eq!(count(&client), "0");

        // The write lock is not poisoned: an ordinary heartbeat still succeeds.
        let ok = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=10")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"timestamp":"2018-01-01T00:00:00Z","duration":1.0,"data":{}}"#)
            .dispatch();
        assert_eq!(ok.status(), rocket::http::Status::Ok);
        assert_eq!(count(&client), "1");
    }

    #[test]
    fn test_poisoned_write_lock_still_accepts_writes() {
        // Defense in depth for #873: the write lock guards only request ordering
        // and protects no invariant, so a panic while any handler holds it must
        // not leave it poisoned and turn every later write into a 500.
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.write_lock.lock().unwrap();
            panic!("simulated handler panic while holding the write lock");
        }));
        assert!(poisoned.is_err());
        assert!(state.write_lock.is_poisoned());

        let client = Client::untracked(endpoints::build_rocket(state, config::AWConfig::default()))
            .expect("valid instance");
        let host = || Header::new("Host", "127.0.0.1:5600");
        client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"id":"id","type":"test","client":"test","hostname":"127.0.0.1"}"#)
            .dispatch();
        let res = client
            .post("/api/0/buckets/id/heartbeat?pulsetime=10")
            .header(ContentType::JSON)
            .header(host())
            .body(r#"{"timestamp":"2018-01-01T00:00:00Z","duration":1.0,"data":{}}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
    }

    /// A half-copied export used to keep the server busy forever.
    #[test]
    fn test_import_of_a_broken_file_is_refused() {
        let client = Client::untracked(setup_testserver()).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");
        let export = json!({"buckets": {"imported": {
            "id": "imported", "type": "test", "client": "test", "hostname": "test",
            "events": [
                {"timestamp": "2026-01-01T00:00:00Z", "duration": 1, "data": {"title": "a"}},
                {"timestamp": "2026-01-01T00:01:00Z", "duration": 1, "data": {"title": "b"}}
            ]
        }}})
        .to_string();
        let import_field = |field: &str, file: &str| {
            let response = client
                .post("/api/0/import")
                .header(
                    "multipart/form-data; boundary=X"
                        .parse::<ContentType>()
                        .unwrap(),
                )
                .header(host.clone())
                .body(format!(
                    "--X\r\nContent-Disposition: form-data; name=\"{field}\"; \
                     filename=\"export.json\"\r\nContent-Type: application/json\r\n\r\n\
                     {file}\r\n--X--\r\n"
                ))
                .dispatch();
            (
                response.status(),
                response.into_string().unwrap_or_default(),
            )
        };

        let import = |file: &str| import_field("buckets.json", file);

        // The file is fine here, so the message must not blame it
        let (status, body) = import_field("other", &export);
        assert_eq!(status, Status::UnprocessableEntity);
        assert!(body.contains("Could not read the import form"), "{body}");
        assert!(body.contains("buckets"), "{body}");

        for file in [
            &export[..export.len() / 2],
            // Cut inside the events array, where the parser loop used to spin
            &export[..export.find("\"duration\"").unwrap()],
            "a,b",
        ] {
            let (status, body) = import(file);
            assert_eq!(status, Status::UnprocessableEntity, "{file}");
            assert!(body.contains("not a valid ActivityWatch export"), "{body}");
            let response = client
                .get("/api/0/buckets/imported")
                .header(host.clone())
                .dispatch();
            assert_eq!(response.status(), Status::NotFound);
        }
        assert_eq!(import(&export).0, Status::Ok);
    }

    #[test]
    fn test_import_existing_bucket_rejects_out_of_range_event_times() {
        let client = Client::untracked(setup_testserver()).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");
        let response = client
            .post("/api/0/buckets/existing")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"type":"test","client":"test","hostname":"test"}"#)
            .dispatch();
        assert_eq!(response.status(), Status::Ok);

        for timestamp in ["3000-01-01T00:00:00Z", "+262142-12-31T23:59:59Z"] {
            let response = client
                .post("/api/0/import")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(
                    json!({"buckets": {"existing": {
                        "id": "existing", "type": "test", "client": "test",
                        "hostname": "test", "events": [{
                            "timestamp": timestamp, "duration": 2, "data": {}
                        }]
                    }}})
                    .to_string(),
                )
                .dispatch();
            assert_eq!(response.status(), Status::BadRequest, "{timestamp}");
            let response = client
                .get("/api/0/buckets/existing/events")
                .header(host.clone())
                .dispatch();
            assert_eq!(response.status(), Status::Ok);
            assert_eq!(response.into_json::<Value>().unwrap(), json!([]));
        }
    }

    #[test]
    fn test_import_does_not_overwrite_events_with_the_same_id() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        // An existing bucket whose first event gets id 1
        let res = client
            .post("/api/0/buckets/existing")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"id":"existing","type":"type","client":"client","hostname":"hostname"}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let res = client
            .post("/api/0/buckets/existing/events")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"[{"timestamp":"2000-01-01T00:00:00Z","duration":1.0,"data":{"keep":"me"}}]"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Import a bucket exported elsewhere whose event also has id 1, both into a new
        // bucket and merged into an existing one
        for bucket in ["imported", "existing"] {
            let res = client
                .post("/api/0/import")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(format!(
                    r#"{{"buckets": {{"{bucket}": {{"id": "{bucket}", "type": "type",
                        "client": "client", "hostname": "hostname",
                        "events": [{{"id": 1, "timestamp": "2001-01-01T00:00:00Z",
                            "duration": 2.0, "data": {{"from": "export"}}}}]}}}}}}"#
                ))
                .dispatch();
            assert_eq!(
                res.status(),
                rocket::http::Status::Ok,
                "import into {bucket}"
            );
        }

        let events = |bucket: &str| -> Vec<serde_json::Value> {
            let res = client
                .get(format!("/api/0/buckets/{bucket}/events"))
                .header(host.clone())
                .dispatch();
            serde_json::from_str(&res.into_string().unwrap()).unwrap()
        };
        // The original event survived, and the existing bucket gained the merged one
        let existing = events("existing");
        assert_eq!(existing.len(), 2, "{existing:?}");
        assert!(
            existing.iter().any(|e| e["data"]["keep"] == "me"),
            "{existing:?}"
        );
        // The new bucket got the imported event under a fresh id
        let imported = events("imported");
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0]["data"]["from"], "export");
        assert_ne!(imported[0]["id"], 1);
    }

    #[test]
    fn test_reimport_updated_export_replaces_event_in_place() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        let import = |duration: f64, id: &str, data: &str| {
            let res = client
                .post("/api/0/import")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(format!(
                    r#"{{"buckets": {{"b": {{"id": "b", "type": "type", "client": "client",
                        "hostname": "hostname", "events": [{{"id": {id},
                        "timestamp": "2001-01-01T00:00:00Z", "duration": {duration},
                        "data": {{{data}}}}}]}}}}}}"#
                ))
                .dispatch();
            assert_eq!(res.status(), rocket::http::Status::Ok);
        };
        let events = || -> Vec<serde_json::Value> {
            let res = client
                .get("/api/0/buckets/b/events")
                .header(host.clone())
                .dispatch();
            serde_json::from_str(&res.into_string().unwrap()).unwrap()
        };

        import(1.0, "1", r#""a": "b""#);
        let first = events();
        assert_eq!(first.len(), 1);
        let id = first[0]["id"].to_string();

        // Same export re-imported: idempotent
        import(1.0, &id, r#""a": "b""#);
        assert_eq!(events().len(), 1);

        // Updated export (event extended): replaces the event instead of overlapping it
        import(5.0, &id, r#""a": "b""#);
        let updated = events();
        assert_eq!(updated.len(), 1, "{updated:?}");
        assert_eq!(updated[0]["duration"], 5.0);
        assert_eq!(updated[0]["id"].to_string(), id);

        // Older export of the same event must not shrink the longer local one
        import(1.0, &id, r#""a": "b""#);
        let after_old = events();
        assert_eq!(after_old.len(), 1, "{after_old:?}");
        assert_eq!(after_old[0]["duration"], 5.0);
        assert_eq!(after_old[0]["id"].to_string(), id);

        // Correction: same id+start, shorter duration, different data must replace
        import(2.0, &id, r#""a": "corrected""#);
        let corrected = events();
        assert_eq!(corrected.len(), 1, "{corrected:?}");
        assert_eq!(corrected[0]["duration"], 2.0);
        assert_eq!(corrected[0]["data"]["a"], "corrected");
        assert_eq!(corrected[0]["id"].to_string(), id);
    }

    /// An event a rule drops is never stored, so an unstorable time on it must
    /// not fail the import, whether the bucket is new or already there.
    #[test]
    fn test_import_ignores_bad_time_on_dropped_event() {
        let client = Client::untracked(setup_testserver()).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");
        let rules = json!([{
            "enabled": true, "field": "title", "pattern": "secret", "action": "drop"
        }]);
        assert_eq!(
            set_setting_request(&client, "privacy_filters", &rules),
            Status::Created
        );

        // The first import creates the bucket, the later ones merge into it.
        for (n, bad_time) in [
            "3000-01-01T00:00:00Z",
            "3000-01-01T00:00:00Z",
            "+262142-12-31T23:59:59Z",
        ]
        .into_iter()
        .enumerate()
        {
            let res = client
                .post("/api/0/import")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(
                    json!({"buckets": {"b": {
                        "id": "b", "type": "test", "client": "test", "hostname": "test",
                        "events": [
                            {"timestamp": bad_time, "duration": 2, "data": {"title": "secret"}},
                            {"timestamp": format!("2001-01-0{}T00:00:00Z", n + 1),
                             "duration": 1, "data": {"title": "readme"}}
                        ]
                    }}})
                    .to_string(),
                )
                .dispatch();
            assert_eq!(res.status(), Status::Ok, "import {n}");
            let res = client
                .get("/api/0/buckets/b/events")
                .header(host.clone())
                .dispatch();
            let events = res.into_json::<Value>().unwrap();
            assert_eq!(events.as_array().unwrap().len(), n + 1, "{events}");
        }
    }

    #[test]
    fn test_invalid_privacy_filters_are_refused() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        let rules = json!([{
            "enabled": true,
            "field": "title",
            "pattern": "secret",
            "action": "drop"
        }]);
        assert_eq!(
            set_setting_request(&client, "privacy_filters", &rules),
            rocket::http::Status::Created
        );

        let res = client
            .post("/api/0/settings/privacy_filters")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(
                r#"[{"enabled":true,"field":"title","pattern":"secret","action":"drop"},
                    {"enabled":true,"field":"title","pattern":"bank(?=ing)","action":"drop"}]"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);
        let body = res.into_string().unwrap();
        assert!(body.contains("Privacy filter rule 2"), "{body}");
        assert!(body.contains("invalid regex"), "{body}");

        let res = client
            .get("/api/0/settings/privacy_filters")
            .header(host)
            .dispatch();
        let stored: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(stored, rules);

        assert_eq!(
            set_setting_request(&client, "privacy_filters", &json!([])),
            rocket::http::Status::Created
        );
    }

    #[test]
    fn test_import_new_bucket_applies_privacy_filters() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        let rules = json!([{
            "enabled": true,
            "field": "title",
            "pattern": "(?i)secret",
            "action": "drop"
        }]);
        assert_eq!(
            set_setting_request(&client, "privacy_filters", &rules),
            rocket::http::Status::Created
        );

        let res = client
            .post("/api/0/import")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(
                r#"{"buckets":{"aw-watcher-window_test":{
                    "id":"aw-watcher-window_test","type":"currentwindow",
                    "client":"aw-watcher-window","hostname":"test",
                    "events":[
                        {"timestamp":"2001-01-01T00:00:00Z","duration":1.0,
                         "data":{"title":"my secret file","app":"Firefox"}},
                        {"timestamp":"2001-01-01T00:00:01Z","duration":1.0,
                         "data":{"title":"readme.md","app":"Firefox"}}
                    ]
                }}}"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let res = client
            .get("/api/0/buckets/aw-watcher-window_test/events")
            .header(host)
            .dispatch();
        let events: Vec<serde_json::Value> =
            serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["data"]["title"], "readme.md");
    }

    /// A rule written for the whole title, `^Private .*$`, has to work on a title
    /// that contains a line break (browser tabs, chat programs, editors).
    #[test]
    fn test_privacy_rules_see_past_a_line_break() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        let rules = json!([
            {"enabled": true, "field": "title", "pattern": "^Private .*$", "action": "drop"},
            {"enabled": true, "field": "title", "pattern": "^bank.*$", "action": "redact",
             "replacement": "REDACTED"}
        ]);
        assert_eq!(
            set_setting_request(&client, "privacy_filters", &rules),
            rocket::http::Status::Created
        );
        let res = client
            .post("/api/0/buckets/aw-watcher-window_lb")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"client":"aw-watcher-window","type":"currentwindow","hostname":"lb"}"#)
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let titles = [
            "Private notes\nsecond line",
            "Private notes\r\nsecond line",
            "bank\nstatement",
            "bank statement",
            "readme\nmd",
        ];
        for (i, title) in titles.iter().enumerate() {
            let res = client
                .post("/api/0/buckets/aw-watcher-window_lb/heartbeat?pulsetime=0")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(
                    json!({
                        "timestamp": format!("2001-01-01T00:00:0{i}Z"),
                        "duration": 1.0,
                        "data": {"title": title, "app": "Firefox"}
                    })
                    .to_string(),
                )
                .dispatch();
            assert_eq!(res.status(), rocket::http::Status::Ok, "{title:?}");
        }

        let res = client
            .get("/api/0/buckets/aw-watcher-window_lb/events")
            .header(host)
            .dispatch();
        let events: Vec<serde_json::Value> =
            serde_json::from_str(&res.into_string().unwrap()).unwrap();
        let mut stored: Vec<&str> = events
            .iter()
            .map(|e| e["data"]["title"].as_str().unwrap())
            .collect();
        stored.sort();
        // The two redacted titles are one event: same data, back to back.
        assert_eq!(stored, vec!["REDACTED", "readme\nmd"], "{events:?}");
    }

    /// Stored events are redacted, so dedup must compare the filtered form of the
    /// incoming raw event, or every re-import appends a copy (aw-server-rust#767).
    #[test]
    fn test_reimport_with_redact_rule_is_idempotent() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        let rules = json!([{
            "enabled": true,
            "field": "title",
            "pattern": "(?i)secret",
            "action": "redact",
            "replacement": "[redacted]"
        }]);
        assert_eq!(
            set_setting_request(&client, "privacy_filters", &rules),
            rocket::http::Status::Created
        );

        let import = || {
            let res = client
                .post("/api/0/import")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(
                    r#"{"buckets":{"redact-b":{
                        "id":"redact-b","type":"currentwindow",
                        "client":"aw-watcher-window","hostname":"test",
                        "events":[
                            {"id":42,"timestamp":"2001-01-01T00:00:00Z","duration":1.0,
                             "data":{"title":"my secret file","app":"Firefox"}},
                            {"id":43,"timestamp":"2001-01-01T00:00:01Z","duration":1.0,
                             "data":{"title":"readme.md","app":"Firefox"}}
                        ]
                    }}}"#,
                )
                .dispatch();
            assert_eq!(res.status(), rocket::http::Status::Ok);
        };
        let events = || -> Vec<serde_json::Value> {
            let res = client
                .get("/api/0/buckets/redact-b/events")
                .header(host.clone())
                .dispatch();
            serde_json::from_str(&res.into_string().unwrap()).unwrap()
        };

        // New bucket, then two merge-path re-imports of the same raw export
        import();
        assert_eq!(events().len(), 2);
        import();
        import();
        let after = events();
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(after.iter().any(|e| e["data"]["title"] == "[redacted]"));
    }

    /// A rule enabled *after* events were stored leaves those rows unredacted, so
    /// the incoming raw event's filtered form no longer matches them. Dedup must
    /// still recognize the raw identity as a duplicate, or a re-import appends a
    /// copy the pre-rule raw comparison used to skip.
    #[test]
    fn test_reimport_after_rule_enabled_is_idempotent() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        let import = |duration: &str, id: &str| {
            let res = client
                .post("/api/0/import")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(format!(
                    r#"{{"buckets":{{"stale-b":{{
                        "id":"stale-b","type":"currentwindow",
                        "client":"aw-watcher-window","hostname":"test",
                        "events":[
                            {{"id":{id},"timestamp":"2001-01-01T00:00:00Z","duration":{duration},
                             "data":{{"title":"my secret file","app":"Firefox"}}}}
                        ]
                    }}}}}}"#
                ))
                .dispatch();
            assert_eq!(res.status(), rocket::http::Status::Ok);
        };
        let events = || -> Vec<serde_json::Value> {
            let res = client
                .get("/api/0/buckets/stale-b/events")
                .header(host.clone())
                .dispatch();
            serde_json::from_str(&res.into_string().unwrap()).unwrap()
        };

        // Store raw (5.0s), then enable the rule: the stored row stays unredacted.
        import("5.0", "null");
        let stored = events();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0]["duration"], 5.0);

        let rules = json!([{
            "enabled": true,
            "field": "title",
            "pattern": "(?i)secret",
            "action": "redact",
            "replacement": "[redacted]"
        }]);
        assert_eq!(
            set_setting_request(&client, "privacy_filters", &rules),
            rocket::http::Status::Created
        );

        // Same raw export re-imported: the raw identity must still match.
        import("5.0", "null");
        let after = events();
        assert_eq!(after.len(), 1, "{after:?}");

        // Older/shorter export of the same id+start with the same raw data must
        // not shrink the longer unredacted local row (the filtered form differs).
        import("1.0", "1");
        let after_stale = events();
        assert_eq!(after_stale.len(), 1, "{after_stale:?}");
        assert_eq!(after_stale[0]["duration"], 5.0, "{after_stale:?}");
        assert_eq!(after_stale[0]["data"]["title"], "my secret file");
    }

    #[test]
    fn test_import_export() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Import bucket
        let res = client
            .post("/api/0/import")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{"buckets":
            {"id1": {
                "id": "id1",
                "type": "type",
                "client": "client",
                "hostname": "hostname",
                "events": [{
                    "timestamp":"2000-01-01T00:00:00Z",
                    "duration":1.0,
                    "data": {}
                }]
            }}}"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Import already existing bucket with a new event — should merge instead of fail
        let res = client
            .post("/api/0/import")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{"buckets":
            {"id1": {
                "id": "id1",
                "type": "type",
                "client": "client",
                "hostname": "hostname",
                "events": [{
                    "timestamp":"2000-01-02T00:00:00Z",
                    "duration":1.0,
                    "data": {}
                }]
            }}}"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Verify events were merged — bucket should now have 2 events
        let res = client
            .get("/api/0/buckets/id1/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let events: serde_json::Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(events.as_array().unwrap().len(), 2);

        // Re-import the first event again — should be idempotent (no duplicate created)
        let res = client
            .post("/api/0/import")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{"buckets":
            {"id1": {
                "id": "id1",
                "type": "type",
                "client": "client",
                "hostname": "hostname",
                "events": [{
                    "timestamp":"2000-01-01T00:00:00Z",
                    "duration":1.0,
                    "data": {}
                }]
            }}}"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Count should still be 2, not 3 — re-import is idempotent
        let res = client
            .get("/api/0/buckets/id1/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let events: serde_json::Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(
            events.as_array().unwrap().len(),
            2,
            "Re-importing the same event should be idempotent"
        );

        // Import a narrower event fully contained within an existing longer event.
        // This should be preserved as a distinct event, not dropped by clipped dedup.
        let res = client
            .post("/api/0/import")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{"buckets":
            {"id1": {
                "id": "id1",
                "type": "type",
                "client": "client",
                "hostname": "hostname",
                "events": [{
                    "timestamp":"2000-01-01T00:00:30Z",
                    "duration":30.0,
                    "data": {}
                }]
            }}}"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let res = client
            .get("/api/0/buckets/id1/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let events: serde_json::Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(
            events.as_array().unwrap().len(),
            3,
            "Contained event should not be dropped by clipped dedup"
        );

        // Export single created bucket
        let res = client
            .get("/api/0/buckets/id1/export")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let export: BucketsExport = serde_json::from_str(&res.into_string().unwrap()).unwrap();

        // Delete bucket so we can import it again
        let res = client
            .delete("/api/0/buckets/id1")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Import exported bucket again but with multipart/form-data
        let boundary_start = b"--a\r\n";
        let disposition = b"Content-Disposition: form-data; name=\"buckets.json\"\r\n";
        let content_type = b"Content-Type: application/json\r\n";
        let data_start = b"\r\n";
        let content = serde_json::to_vec(&export).unwrap();
        let boundary_end = b"\r\n--a--";
        let sum = [
            &boundary_start[..],
            &disposition[..],
            &content_type[..],
            &data_start[..],
            &content[..],
            &boundary_end[..],
        ]
        .concat();

        let res = client
            .post("/api/0/import")
            .header(Header::new(
                "Content-Type",
                "multipart/form-data; boundary=a",
            ))
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(&sum[..])
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Get created bucket
        let res = client
            .get("/api/0/buckets/id1")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        println!("{:?}", res.into_string());

        // Export all buckets
        let res = client
            .get("/api/0/export")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let export: BucketsExport = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        let mut buckets = export.buckets;
        assert_eq!(buckets.len(), 1);
        let b = buckets.remove("id1").unwrap();
        assert_eq!(
            b.events.unwrap().take_inner().len(),
            3,
            "Export should preserve the contained event added during merge testing"
        );

        assert_eq!(buckets.len(), 0);
    }

    /// File-backed server with the read-only query handle, as `main` builds it.
    fn setup_file_testserver(path: &str) -> rocket::Rocket<rocket::Build> {
        let datastore = aw_datastore::Datastore::new(path.to_string(), false);
        datastore.get_buckets().unwrap();
        let reader = aw_datastore::Datastore::open_reader(path.to_string()).unwrap();
        let state = endpoints::ServerState {
            reader: Some(reader),
            ..endpoints::ServerState::new(
                datastore,
                endpoints::AssetResolver::new(None),
                "test_id".to_string(),
            )
        };
        // Mirror main.rs: without this, the query cache does not track pending
        // writes and the reader serves stale data.
        state.query_cache.register_reader();
        endpoints::build_rocket(state, config::AWConfig::default())
    }

    /// Stops a launched server and its database worker, also when a test fails.
    struct StopOnDrop {
        shutdown: rocket::Shutdown,
        thread: Option<std::thread::JoinHandle<()>>,
        datastore: aw_datastore::Datastore,
    }

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.shutdown.clone().notify();
            let _ = self.thread.take().unwrap().join();
            self.datastore.close();
        }
    }

    /// An export that fails after the headers are sent used to look like a
    /// finished download of 0 bytes. Over a real connection: only there does it
    /// show whether the client is told.
    #[test]
    fn export_of_a_damaged_database_is_a_failed_download() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("damaged.sqlite");
        let path_str = path.to_str().unwrap();
        let datastore = aw_datastore::Datastore::new(path_str.to_string(), false);
        for id in ["damaged", "whole"] {
            let bucket: Bucket = serde_json::from_value(json!({
                "id": id, "type": "test", "client": "test", "hostname": "test"
            }))
            .unwrap();
            datastore.create_bucket(&bucket).unwrap();
            let events: Vec<_> = (0..200)
                .map(|i| {
                    let mut event = aw_models::Event {
                        timestamp: chrono::DateTime::from_timestamp(1_700_000_000 + i, 0).unwrap(),
                        ..Default::default()
                    };
                    event.data.insert("title".into(), json!("x".repeat(200)));
                    event
                })
                .collect();
            datastore.insert_events(id, &events).unwrap();
        }
        datastore.force_commit().unwrap();
        datastore.close();

        // Zero the page with the oldest events. The CSV export reads the newest
        // one before it answers, so this one also fails only after the headers.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let (offset, size): (u64, usize) = conn
            .query_row(
                "SELECT pgoffset, pgsize FROM dbstat
                 WHERE name = 'events' AND pagetype = 'leaf' ORDER BY path LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        drop(conn);
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&vec![0; size]).unwrap();
        drop(file);

        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let datastore = aw_datastore::Datastore::new(path_str.to_string(), false);
        let state = endpoints::ServerState::new(
            datastore.clone(),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let aw_config = config::AWConfig {
            port,
            ..Default::default()
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            rocket::execute(async move {
                let server = endpoints::build_rocket(state, aw_config)
                    .ignite()
                    .await
                    .unwrap();
                sender.send(server.shutdown()).unwrap();
                server.launch().await.unwrap();
            })
        });
        // Declared after `dir`, so the server has stopped before its files go.
        let _server = StopOnDrop {
            shutdown: receiver.recv().unwrap(),
            thread: Some(thread),
            datastore,
        };
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        let get = |path: &str| {
            http.get(format!("http://127.0.0.1:{port}/api/0/{path}"))
                .send()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while get("info").is_err() {
            assert!(std::time::Instant::now() < deadline, "server did not start");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        for path in [
            "export",
            "buckets/damaged/export",
            "buckets/damaged/export/csv",
        ] {
            let response = get(path).unwrap();
            assert_eq!(response.status().as_u16(), 200, "{path}");
            let body = response.bytes();
            // A timeout is an error too, but then the client was left waiting.
            assert!(
                matches!(&body, Err(err) if !err.is_timeout()),
                "{path} ended normally or hung: {body:?}"
            );
        }
        for path in ["buckets/whole/export", "buckets/whole/export/csv"] {
            let body = get(path).unwrap().text().unwrap();
            assert_eq!(body.matches(&"x".repeat(200)).count(), 200, "{path}");
        }
    }

    #[test]
    fn query_reader_sees_new_buckets_and_fresh_heartbeats() {
        let dir = tempfile::tempdir().unwrap();
        let path_str = dir
            .path()
            .join("reader.sqlite")
            .to_str()
            .unwrap()
            .to_string();
        let server = setup_file_testserver(&path_str);
        let client = Client::untracked(server).expect("valid instance");
        let host = Header::new("Host", "127.0.0.1:5600");

        // Bucket created through the API after the reader opened.
        let res = client
            .post("/api/0/buckets/readerbucket")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"id":"readerbucket","type":"type","client":"client","hostname":"hostname"}"#)
            .dispatch();
        assert_eq!(res.status(), Status::Ok);

        // A heartbeat just now is in the writer's uncommitted batch; a query
        // over a period reaching into the present must still see it.
        let now = chrono::Utc::now();
        let res = client
            .post("/api/0/buckets/readerbucket/heartbeat?pulsetime=5")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(format!(
                r#"{{"timestamp":"{}","duration":1,"data":{{"k":"v"}}}}"#,
                now.to_rfc3339()
            ))
            .dispatch();
        assert_eq!(res.status(), Status::Ok);

        let period = format!(
            "{}/{}",
            (now - chrono::Duration::minutes(1)).to_rfc3339(),
            (now + chrono::Duration::minutes(1)).to_rfc3339()
        );
        let res = client
            .post("/api/0/query?cache=false")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(format!(
                r#"{{"timeperiods":["{period}"],"query":["RETURN = query_bucket(\"readerbucket\");"]}}"#
            ))
            .dispatch();
        let status = res.status();
        let text = res.into_string().unwrap();
        assert_eq!(status, Status::Ok, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body[0].as_array().map(|a| a.len()), Some(1), "{body}");
        assert_eq!(body[0][0]["data"]["k"], "v");

        // An insert into the past is acknowledged before the writer commits;
        // a query over that period must flush first instead of reading (and
        // caching) the old state through the reader.
        let res = client
            .post("/api/0/buckets/readerbucket/events")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"[{"timestamp":"2000-01-01T12:00:00Z","duration":1,"data":{"k":"old"}}]"#)
            .dispatch();
        assert_eq!(res.status(), Status::Ok);
        let res = client
            .post("/api/0/query")
            .header(ContentType::JSON)
            .header(host.clone())
            .body(r#"{"timeperiods":["2000-01-01T00:00:00Z/2000-01-02T00:00:00Z"],"query":["RETURN = query_bucket(\"readerbucket\");"]}"#)
            .dispatch();
        let status = res.status();
        let text = res.into_string().unwrap();
        assert_eq!(status, Status::Ok, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body[0][0]["data"]["k"], "old", "{body}");

        // Deleted bucket: the reader must not keep resolving it.
        let res = client
            .delete("/api/0/buckets/readerbucket")
            .header(host.clone())
            .dispatch();
        assert_eq!(res.status(), Status::Ok);
        let res = client
            .post("/api/0/query?cache=false")
            .header(ContentType::JSON)
            .header(host)
            .body(format!(
                r#"{{"timeperiods":["{period}"],"query":["RETURN = query_bucket(\"readerbucket\");"]}}"#
            ))
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);
    }

    #[test]
    fn query_cache_skips_period_written_during_request() {
        use rocket::local::asynchronous::Client as AsyncClient;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("race.sqlite");
        let server = setup_file_testserver(path.to_str().unwrap());
        let cache = Arc::clone(
            &server
                .state::<endpoints::ServerState>()
                .unwrap()
                .query_cache,
        );
        let rt = Arc::new(
            rocket::tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap(),
        );
        let client = Arc::new(rt.block_on(AsyncClient::untracked(server)).unwrap());
        let host = Header::new("Host", "127.0.0.1:5600");
        let query = |periods: &[String]| {
            json!({
                "timeperiods": periods,
                "query": ["RETURN = query_bucket(\"racebucket\");"]
            })
            .to_string()
        };

        let status = rt.block_on(async {
            client
                .post("/api/0/buckets/racebucket")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(
                    r#"{"id":"racebucket","type":"type","client":"client","hostname":"hostname"}"#,
                )
                .dispatch()
                .await
                .status()
        });
        assert_eq!(status, Status::Ok);

        // Many finished days, so the request is still evaluating when the
        // write below lands in its last day.
        let start = chrono::DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z").unwrap();
        let days: Vec<String> = (0..3000)
            .map(|d| {
                let day = start + chrono::Duration::days(d);
                format!(
                    "{}/{}",
                    day.to_rfc3339(),
                    (day + chrono::Duration::days(1)).to_rfc3339()
                )
            })
            .collect();
        let last_day = days.last().unwrap().clone();
        let last_start = start + chrono::Duration::days(2999);

        let long_query = {
            let (rt, client, host, body) = (
                Arc::clone(&rt),
                Arc::clone(&client),
                host.clone(),
                query(&days),
            );
            std::thread::spawn(move || {
                rt.block_on(async {
                    let res = client
                        .post("/api/0/query")
                        .header(ContentType::JSON)
                        .header(host)
                        .body(body)
                        .dispatch()
                        .await;
                    (res.status(), res.into_string().await.unwrap())
                })
            })
        };
        // The first cache lookup happens after the request's pre-query flush.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while cache.stats().misses == 0 {
            assert!(
                !long_query.is_finished(),
                "query finished without a cache lookup: {:?}",
                long_query.join().unwrap()
            );
            assert!(
                std::time::Instant::now() < deadline,
                "query never reached the cache"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // Acknowledged, but not committed: the reader cannot see it yet.
        let status = rt.block_on(async {
            client
                .post("/api/0/buckets/racebucket/events")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(format!(
                    r#"[{{"timestamp":"{}","duration":60,"data":{{"k":"late"}}}}]"#,
                    (last_start + chrono::Duration::hours(12)).to_rfc3339()
                ))
                .dispatch()
                .await
                .status()
        });
        assert_eq!(status, Status::Ok);
        // The write is invalidated by now. If the last day had not been looked
        // up yet, its result is stored after the write: the case under test.
        let lookups = cache.stats().misses;
        assert!(
            lookups < 3000,
            "query finished before the write ({lookups} lookups); the race was not exercised"
        );
        let (status, text) = long_query.join().unwrap();
        assert_eq!(status, Status::Ok, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body.as_array().map(|a| a.len()), Some(3000));

        // The long request must not have cached a result that misses the write.
        let (status, text) = rt.block_on(async {
            let res = client
                .post("/api/0/query")
                .header(ContentType::JSON)
                .header(host.clone())
                .body(query(&[last_day]))
                .dispatch()
                .await;
            (res.status(), res.into_string().await.unwrap())
        });
        assert_eq!(status, Status::Ok, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body[0][0]["data"]["k"], "late", "{body}");
    }

    #[test]
    fn test_query() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Minimal query
        let res = client
            .post("/api/0/query")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "timeperiods": ["2000-01-01T00:00:00Z/2020-01-01T00:00:00Z"],
                "query": ["return 1;"]
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(res.into_string().unwrap(), r#"[1.0]"#);

        // Create bucket to query later
        let res = client
            .post("/api/0/buckets/id")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "id": "id",
                "type": "type",
                "client": "client",
                "hostname": "hostname"
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Insert a event to query later
        let res = client
            .post("/api/0/buckets/id/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"[{
                "timestamp": "2018-01-01T01:01:01Z",
                "duration": 1.0,
                "data": {}
            }]"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        // Query events
        let res = client
            .post("/api/0/query")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "timeperiods": ["2000-01-01T00:00:00Z/2020-01-01T00:00:00Z"],
                "query": ["return query_bucket(\"id\");"]
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(
            res.into_string().unwrap(),
            r#"[[{"id":1,"timestamp":"2018-01-01T01:01:01Z","duration":1.0,"data":{}}]]"#
        );

        // Dict keys are serialized in sorted order, not HashMap order, so the
        // response body is deterministic.
        let res = client
            .post("/api/0/query")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "timeperiods": ["2000-01-01T00:00:00Z/2020-01-01T00:00:00Z"],
                "query": ["return {\"d\": 4, \"b\": 2, \"a\": {\"z\": 1, \"y\": 2}, \"c\": 3};"]
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(
            res.into_string().unwrap(),
            r#"[{"a":{"y":2.0,"z":1.0},"b":2.0,"c":3.0,"d":4.0}]"#
        );

        // Test error
        let res = client
            .post("/api/0/query")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                r#"{
                "timeperiods": ["2000-01-01T00:00:00Z/2020-01-01T00:00:00Z"],
                "query": [""]
            }"#,
            )
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::BadRequest);
        assert_eq!(res.into_string().unwrap(), r#"{"message":"EmptyQuery"}"#);
    }

    fn set_setting_request(client: &Client, key: &str, value: &Value) -> Status {
        let body = serde_json::to_string(value).unwrap();
        let res = client
            .post(format!("/api/0/settings/{}", key))
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(body)
            .dispatch();
        res.status()
    }

    #[test]
    fn test_api_errors_are_json_with_reason() {
        let server = setup_testserver();
        let client = Client::untracked(server).unwrap();

        // Malformed event body -> 422 JSON carrying the serde error
        let res = client
            .post("/api/0/buckets/b1/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body("{\"duration\": 0}")
            .dispatch();
        assert_eq!(res.status(), Status::UnprocessableEntity);
        assert_eq!(res.content_type(), Some(ContentType::JSON));
        let body: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        let msg = body["message"].as_str().unwrap();
        assert!(msg.starts_with("Unprocessable Entity: "), "{msg}");
        assert!(msg.contains("line 1"), "{msg}");

        // Syntactically invalid JSON -> JSON too
        let res = client
            .post("/api/0/buckets/b1/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body("{not json")
            .dispatch();
        assert_eq!(res.status(), Status::UnprocessableEntity);
        assert_eq!(res.content_type(), Some(ContentType::JSON));

        // Unknown API route -> 404 JSON
        let res = client
            .get("/api/0/nope")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::NotFound);
        assert_eq!(res.content_type(), Some(ContentType::JSON));
        let body: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(body["message"], "Not Found");

        // Rocket-generated 400 (invalid request URI) -> JSON from the 400 catcher
        let res = client
            .get("/api/0/bad path")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);
        assert_eq!(res.content_type(), Some(ContentType::JSON));
        let body: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(body["message"], "Bad Request");
    }

    #[test]
    fn test_illegally_long_key() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Test getting not found (getting nonexistent key)
        let key = "thisisaverylongkthisisaverylongkthisisaverylongkthisisaverylongkthisisaverylongkthisisaverylongkthisisaverylongkthisisaverylongk";
        let value = json!("test_value");
        let res = set_setting_request(&client, key, &value);
        assert_eq!(res, rocket::http::Status::BadRequest);
    }

    #[test]
    fn test_setting_setting() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Test value creation
        let key = "test_key";
        let value = json!("test_value");
        let response_status = set_setting_request(&client, key, &value);
        assert_eq!(response_status, rocket::http::Status::Created);
    }

    #[test]
    fn test_get_unset_setting() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Test getting not found (getting nonexistent key)
        let key = "non_existent_key";
        let res = client
            .get(format!("/api/0/settings/{}", key))
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(res.into_string().unwrap(), "null")
    }

    #[test]
    fn test_get_settings() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        let key1 = "test_key";
        let key2 = "test_key_2";
        let value = json!("test_value");
        let response1_status = set_setting_request(&client, key1, &value);
        assert_eq!(response1_status, rocket::http::Status::Created);
        let response2_status = set_setting_request(&client, key2, &value);
        assert_eq!(response2_status, rocket::http::Status::Created);

        let res = client
            .get("/api/0/settings")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();

        assert_eq!(res.status(), rocket::http::Status::Ok);

        let deserialized: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        let expected: Value =
            serde_json::from_str(r#"{"test_key_2":"test_value","test_key":"test_value"}"#).unwrap();
        assert_eq!(deserialized, expected);
    }

    #[test]
    fn test_get_setting() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        let key = "test_key";
        let value = json!("test_value");
        let response_status = set_setting_request(&client, key, &value);
        assert_eq!(response_status, rocket::http::Status::Created);

        // Test getting
        let res = client
            .get(format!("/api/0/settings/{}", key))
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let deserialized: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(deserialized, value);
    }

    #[test]
    fn test_get_setting_dotted_key() {
        // HTTP accepts dotted keys; JNI getSetting must use the same grammar
        // (ActivityWatch/aw-server-rust#653 Greptile: don't reject '.').
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        let key = "nested.like.key";
        let value = json!("dotted_value");
        assert_eq!(
            set_setting_request(&client, key, &value),
            rocket::http::Status::Created
        );

        let res = client
            .get(format!("/api/0/settings/{}", key))
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let deserialized: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(deserialized, value);
    }

    #[test]
    fn test_get_setting_list() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Test array
        let key = "test_key_array";
        let value = json!([1, 2, 3]);
        let response_status = set_setting_request(&client, key, &value);
        assert_eq!(response_status, rocket::http::Status::Created);

        let res = client
            .get(format!("/api/0/settings/{}", key))
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let deserialized: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(deserialized, value);
    }

    #[test]
    fn test_get_setting_dict() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        // Test dict
        let key = "test_key_dict";
        let value = json!({"key": "value", "another_key": "another value"});
        let response_status = set_setting_request(&client, key, &value);
        assert_eq!(response_status, rocket::http::Status::Created);

        let res = client
            .get("/api/0/settings/test_key_dict")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let deserialized: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(deserialized, value);
    }

    #[test]
    fn test_set_setting() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        let key = "test_key";
        let value1 = json!("test_value");
        let value2 = json!("changed_test_value");
        let post_1_status = set_setting_request(&client, key, &value1);
        assert_eq!(post_1_status, rocket::http::Status::Created);

        let res = client
            .get(format!("/api/0/settings/{}", key))
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        let deserialized: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(deserialized, value1);

        let post_2_status = set_setting_request(&client, key, &value2);
        assert_eq!(post_2_status, rocket::http::Status::Created);

        let res = client
            .get("/api/0/settings/test_key")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let new_deserialized: Value = serde_json::from_str(&res.into_string().unwrap()).unwrap();
        assert_eq!(new_deserialized, value2);
    }

    #[test]
    fn test_delete_setting() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        let value = json!("test_value");
        let response_status = set_setting_request(&client, "test_key", &value);
        assert_eq!(response_status, rocket::http::Status::Created);

        // Test deleting
        let res = client
            .delete("/api/0/settings/test_key")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);

        let res = client
            .get("/api/0/settings/test_key")
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
        assert_eq!(res.into_string().unwrap(), "null");
    }

    #[test]
    fn test_cors_catching() {
        let server = setup_testserver();
        let client = Client::untracked(server).expect("valid instance");

        let res = client
            .options("/api/0/buckets/")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), rocket::http::Status::Ok);
    }
    #[test]
    fn empty_query_periods_preserve_pending_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty-periods.sqlite");
        let server = setup_file_testserver(path.to_str().unwrap());
        let state = server.state::<endpoints::ServerState>().unwrap();
        assert!(state.reader.is_some());
        let cache = std::sync::Arc::clone(&state.query_cache);
        let bucket: Bucket = serde_json::from_value(json!({
            "id": "empty-periods", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        state.datastore.create_bucket(&bucket).unwrap();
        state.datastore.force_commit().unwrap();
        let client = Client::untracked(server).expect("valid instance");
        let res = client
            .post("/api/0/buckets/empty-periods/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                json!([{
                    "timestamp": "2010-01-01T12:00:00Z", "duration": 60, "data": {}
                }])
                .to_string(),
            )
            .dispatch();
        assert_eq!(res.status(), Status::Ok);
        let pending = cache.pending_generation();
        assert!(pending.is_some());

        for cache_enabled in [true, false] {
            let res = client
                .post(format!("/api/0/query?cache={cache_enabled}"))
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(
                    json!({
                        "timeperiods": [],
                        "query": ["TIMEINTERVAL = 1; RETURN = 1;"]
                    })
                    .to_string(),
                )
                .dispatch();
            assert_eq!(res.status(), Status::Ok);
            assert_eq!(res.into_json::<Value>().unwrap(), json!([]));
            assert_eq!(cache.pending_generation(), pending);
            assert_eq!(cache.stats().entries, 0);
        }
    }

    #[test]
    fn query_cache_skips_queries_that_reassign_timeinterval() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reassigned.sqlite");
        let server = setup_file_testserver(path.to_str().unwrap());
        let state = server.state::<endpoints::ServerState>().unwrap();
        let cache: Arc<endpoints::query_cache::QueryCache> = Arc::clone(&state.query_cache);
        let bucket: Bucket = serde_json::from_value(json!({
            "id": "reassigned", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        state.datastore.create_bucket(&bucket).unwrap();
        state.datastore.force_commit().unwrap();
        let client = Client::untracked(server).expect("valid instance");
        let post_query = |query: &str, cache_enabled: bool| {
            client
                .post(format!("/api/0/query?cache={cache_enabled}"))
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(
                    json!({
                        "timeperiods": ["2000-01-01T00:00:00Z/2000-01-02T00:00:00Z"],
                        "query": [query]
                    })
                    .to_string(),
                )
                .dispatch()
        };

        // Reads a range other than the requested period, so a write there
        // could never invalidate a cached result: don't store it.
        let query = "TIMEINTERVAL = \"2010-01-01T00:00:00Z/2011-01-01T00:00:00Z\"; RETURN = query_bucket(\"reassigned\");";
        let res = post_query(query, true);
        assert_eq!(res.status(), Status::Ok);
        assert_eq!(res.into_json::<Value>().unwrap(), json!([[]]));
        assert_eq!(cache.stats().entries, 0);

        // Writes in 2010 do not overlap the requested 2000 period. They must
        // still be flushed to the reader, even when caching is disabled.
        for (i, cache_enabled) in [true, false].into_iter().enumerate() {
            let res = client
                .post("/api/0/buckets/reassigned/events")
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(
                    json!([{
                        "timestamp": format!("2010-01-0{}T12:00:00Z", i + 1),
                        "duration": 60, "data": {"insert": i}
                    }])
                    .to_string(),
                )
                .dispatch();
            assert_eq!(res.status(), Status::Ok);
            let res = post_query(query, cache_enabled);
            assert_eq!(res.status(), Status::Ok);
            let body = res.into_json::<Value>().unwrap();
            assert_eq!(body[0].as_array().unwrap().len(), i + 1);
            assert_eq!(cache.stats().entries, 0);
        }

        // An ordinary query for the same past period is still cached.
        let res = post_query("RETURN = TIMEINTERVAL;", true);
        assert_eq!(res.status(), Status::Ok);
        assert_eq!(cache.stats().entries, 1);
    }

    #[test]
    fn compressed_cache_serves_the_original_query_json_with_a_small_budget() {
        use chrono::{Duration, TimeZone, Utc};
        use std::sync::Arc;

        let mut state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        state.query_cache = Arc::new(endpoints::query_cache::QueryCache::with_limits(
            100,
            4096,
            Duration::minutes(10),
            100,
        ));
        let cache = Arc::clone(&state.query_cache);
        let bucket: Bucket = serde_json::from_value(json!({
            "id": "compressed", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        state.datastore.create_bucket(&bucket).unwrap();
        let start = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
        let events: Vec<_> = (0..100)
            .map(|i| aw_models::Event {
                timestamp: start + Duration::seconds(i * 10),
                duration: Duration::seconds(10),
                data: serde_json::from_value(
                    json!({"app": "browser", "title": "Ångström 日本語 🦀"}),
                )
                .unwrap(),
                ..Default::default()
            })
            .collect();
        state
            .datastore
            .insert_events("compressed", &events)
            .unwrap();
        let client =
            Client::untracked(endpoints::build_rocket(state, config::AWConfig::default())).unwrap();
        let body = json!({
            "timeperiods": ["2020-01-01T00:00:00Z/2020-01-02T00:00:00Z"],
            "query": ["RETURN = query_bucket(\"compressed\");"]
        })
        .to_string();
        let ask = |url| {
            let response = client
                .post(url)
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(&body)
                .dispatch();
            assert_eq!(response.status(), Status::Ok);
            response.into_string().unwrap()
        };
        let first = ask("/api/0/query");
        assert!(
            first.len() > 4096,
            "fixture must exceed the expanded budget"
        );
        assert_eq!(cache.stats().entries, 1);
        assert!(cache.stats().bytes <= 4096);
        assert_eq!(ask("/api/0/query"), first);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(ask("/api/0/query?cache=false"), first);
        assert_eq!(cache.stats().hits, 1);
        let parsed: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(parsed[0].as_array().unwrap().len(), 100);
        assert_eq!(parsed[0][0]["data"]["title"], "Ångström 日本語 🦀");

        // The API permits repeated periods. Expand the warm result once for
        // this request, then share it rather than retaining three copies.
        let period = "2020-01-01T00:00:00Z/2020-01-02T00:00:00Z";
        let response = client
            .post("/api/0/query")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                json!({
                    "timeperiods": [period, period, period],
                    "query": ["RETURN = query_bucket(\"compressed\");"]
                })
                .to_string(),
            )
            .dispatch();
        assert_eq!(response.status(), Status::Ok);
        let repeated: Value = response.into_json().unwrap();
        assert_eq!(repeated, json!([parsed[0], parsed[0], parsed[0]]));
        assert_eq!(
            cache.stats().hits,
            2,
            "one shared-cache expansion per request"
        );
    }

    /// End-to-end check of the finished-period query cache: a past period is
    /// served from cache, and a write overlapping it invalidates the entry.
    #[test]
    fn query_cache_serves_finished_periods_and_invalidates_on_overlap() {
        use chrono::{Duration, Utc};
        use std::sync::Arc;

        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let cache: Arc<endpoints::query_cache::QueryCache> = Arc::clone(&state.query_cache);
        let server = endpoints::build_rocket(state, config::AWConfig::default());
        let datastore = server
            .state::<endpoints::ServerState>()
            .unwrap()
            .datastore
            .clone();

        let bucket: Bucket = serde_json::from_value(json!({
            "id": "cached", "type": "test", "client": "test", "hostname": "test"
        }))
        .unwrap();
        datastore.create_bucket(&bucket).unwrap();

        // An event two days ago, so the period is well past the 10-minute margin.
        let start = Utc::now() - Duration::days(2);
        let event = aw_models::Event {
            timestamp: start,
            duration: Duration::hours(1),
            ..Default::default()
        };
        datastore.insert_events("cached", &[event]).unwrap();

        let period = format!(
            "{}/{}",
            (start - Duration::hours(1)).to_rfc3339(),
            (start + Duration::hours(2)).to_rfc3339()
        );
        let body = json!({
            "timeperiods": [period],
            "query": ["events = query_bucket(\"cached\");\nRETURN = events;"]
        })
        .to_string();

        let client = Client::untracked(server).expect("valid instance");
        let post_query = |body: &str| {
            client
                .post("/api/0/query")
                .header(ContentType::JSON)
                .header(Header::new("Host", "127.0.0.1:5600"))
                .body(body)
                .dispatch()
        };

        let first = post_query(&body);
        assert_eq!(first.status(), Status::Ok);
        assert_eq!(first.content_type(), Some(ContentType::JSON));
        let first_body = first.into_string().unwrap();
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().entries, 1);

        // Identical request is served from the cache.
        let second = post_query(&body);
        assert_eq!(second.status(), Status::Ok);
        assert_eq!(second.into_string().unwrap(), first_body);
        assert_eq!(cache.stats().hits, 1);

        // A write overlapping the cached period drops the entry.
        let overlapping = aw_models::Event {
            timestamp: start + Duration::minutes(30),
            duration: Duration::minutes(5),
            ..Default::default()
        };
        let write = client
            .post("/api/0/buckets/cached/events")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(json!([overlapping]).to_string())
            .dispatch();
        assert_eq!(write.status(), Status::Ok);
        assert_eq!(cache.stats().entries, 0);

        // The next query recomputes (and now sees the new event).
        let third = post_query(&body);
        assert_eq!(third.status(), Status::Ok);
        assert_eq!(cache.stats().misses, 2);
        let events = serde_json::from_str::<Value>(&third.into_string().unwrap()).unwrap();
        assert_eq!(events[0].as_array().unwrap().len(), 2);

        // Opting out per request bypasses the cache entirely.
        let bypass = client
            .post("/api/0/query?cache=false")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(&body)
            .dispatch();
        assert_eq!(bypass.status(), Status::Ok);
        assert_eq!(cache.stats().hits, 1);
    }
}
