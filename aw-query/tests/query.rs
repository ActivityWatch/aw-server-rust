extern crate chrono;
extern crate serde_json;

extern crate aw_query;

// TODO: Move me to an appropriate place
#[macro_export]
macro_rules! json_map {
    { $( $key:literal : $value:expr),* } => {{
        use serde_json::Value;
        use serde_json::map::Map;
        #[allow(unused_mut)]
        let mut map : Map<String, Value> = Map::new();
        $(
          map.insert( $key.to_string(), json!($value) );
        )*
        map
    }};
}

#[cfg(test)]
mod query_tests {

    use chrono::Duration;
    use serde_json::json;
    use std::convert::TryFrom;

    use aw_query::DataType;
    use aw_query::QueryError;

    use aw_datastore::Datastore;

    use aw_models::Bucket;
    use aw_models::BucketMetadata;
    use aw_models::Event;
    use aw_models::TimeInterval;

    static TIME_INTERVAL: &str = "1980-01-01T00:00:00Z/2080-01-02T00:00:00Z";
    static BUCKET_ID: &str = "testid";

    fn setup_datastore_empty() -> Datastore {
        Datastore::new_in_memory(false)
    }

    fn setup_datastore_with_bucket() -> Datastore {
        let ds = setup_datastore_empty();
        // Create bucket
        let bucket = Bucket {
            bid: None,
            id: BUCKET_ID.to_string(),
            _type: "testtype".to_string(),
            client: "testclient".to_string(),
            hostname: "testhost".to_string(),
            created: Some(chrono::Utc::now()),
            data: json_map! {},
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        ds.create_bucket(&bucket).unwrap();
        ds
    }

    fn setup_datastore_populated() -> Datastore {
        let ds = setup_datastore_with_bucket();
        // Insert events
        let e1 = Event {
            id: None,
            timestamp: chrono::Utc::now(),
            duration: Duration::seconds(0),
            data: json_map! {"key": json!("value")},
        };
        let mut e2 = e1.clone();
        e2.timestamp = chrono::Utc::now();
        let mut e_replace = e2.clone();
        e_replace.data = json_map! {"key": json!("value2")};
        e_replace.duration = Duration::seconds(2);

        let event_list = vec![e1, e2];

        ds.insert_events(BUCKET_ID, &event_list).unwrap();

        ds
    }

    macro_rules! assert_err_type {
        ($v:expr, $p:pat) => {
            match $v {
                Ok(_) => panic!("Expected an error, got {:?}", $v),
                Err(e) => match e {
                    $p => (),
                    _ => panic!("Expected an error of another type, got {:?}", e),
                },
            }
        };
    }

    #[test]
    fn test_android_schemeless_domain_aggregation() {
        let ds = setup_datastore_with_bucket();
        for (index, url) in [
            "example.com/path",
            "https://example.com/path",
            "http://example.com/other",
        ]
        .iter()
        .enumerate()
        {
            let event: Event = serde_json::from_value(json!({
                "timestamp": format!("2026-11-02T00:00:{}Z", index * 10),
                "duration": 10,
                "data": {"url": url}
            }))
            .unwrap();
            ds.insert_events(BUCKET_ID, &[event]).unwrap();
        }
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();
        let code = format!(
            r#"
            events = split_url_events(query_bucket("{BUCKET_ID}"));
            events = merge_events_by_keys(events, ["$domain"]);
            return sum_durations(filter_keyvals(events, "$domain", ["example.com"]));
        "#
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 30.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        }
    }

    #[test]
    fn test_sum_durations_precision() {
        // Repro from ActivityWatch/aw-server-rust#745: sum_durations came out 1 ms low
        let ds = setup_datastore_with_bucket();
        let event: Event = serde_json::from_str(
            r#"{"timestamp": "2026-01-01T10:00:00Z", "duration": 515.968, "data": {}}"#,
        )
        .unwrap();
        ds.insert_events(BUCKET_ID, &[event]).unwrap();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();
        let code = format!(r#"return sum_durations(query_bucket("{BUCKET_ID}"));"#);
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 515.968),
            ref data => panic!("Wrong datatype, {data:?}"),
        }
    }

    #[test]
    fn test_bool() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("True;False;a=True;return True;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };
    }

    #[test]
    fn test_number() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("1;1.;return 1.1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 1.1),
            ref data => panic!("Wrong datatype, {data:?}"),
        };
    }

    #[test]
    fn test_non_finite_numbers_are_errors_not_panics() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // Modulo by zero is a MathError, like division by zero (it used to yield NaN).
        let res = aw_query::query("return 5 % 0;", &interval, &ds);
        match res {
            Err(QueryError::MathError(message)) => assert!(message.contains("zero divisor")),
            other => panic!("Expected a zero-divisor error, got {other:?}"),
        }
        let res = aw_query::query("return filter_keyvals([], \"k\", [0 % 0]);", &interval, &ds);
        assert_err_type!(res, QueryError::MathError(_));

        let res = aw_query::query("return 0 % 5;", &interval, &ds).unwrap();
        assert_eq!(res, DataType::Number(0.0));

        // A literal too large for f64 is infinite; converting it to a JSON value
        // used to unwrap None and panic the request.
        let code = format!("return filter_keyvals([], \"k\", [1{}]);", "0".repeat(400));
        let res = aw_query::query(&code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidType(_));
    }

    #[test]
    fn test_returning_a_function_is_an_error() {
        // A function value can't be serialized; the endpoint used to panic on it.
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();
        for code in [
            "return print;",
            "return [query_bucket];",
            "return {\"f\": sum_durations};",
        ] {
            let res = aw_query::query(code, &interval, &ds);
            assert_err_type!(res, QueryError::InvalidType(_));
        }
    }

    #[test]
    fn test_negative_number_literal() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // A negative number literal is a value, not a subtraction.
        let code = String::from("return -100;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, -100.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Subtraction still subtracts.
        let code = String::from("return 1 - 3;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, -2.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // A negative number can be assigned and used in a dict.
        let code = String::from("a = -5; return { \"priority\": a };");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Dict(d) => {
                assert_eq!(d.get("priority"), Some(&aw_query::DataType::Number(-5.0)))
            }
            ref data => panic!("Wrong datatype, {data:?}"),
        };
    }

    #[test]
    fn test_equals() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // number comparison true
        let code = String::from("return 1==1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // number comparison false
        let code = String::from("return  2==1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(!b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // string comparison true
        let code = String::from(r#"return  "a"=="a";"#);
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // string comparison false
        let code = String::from(r#"return  "a"=="b";"#);
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(!b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // bool comparison true
        let code = String::from("return  True==True;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // bool comparison false
        let code = String::from("return  False==True;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(!b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // different types comparison (should raise an error)
        let code = String::from("return  True==1;");
        let res = aw_query::query(&code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidType(_));

        // None comparison, consistent with the PartialEq impl on DataType.
        // print() returns None, so this compares two None values.
        let code = String::from(r#"a=print("a"); b=print("b"); return a==b;"#);
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Bool(b) => assert!(b),
            ref data => panic!("Wrong datatype, {data:?}"),
        };
    }

    #[test]
    fn test_return() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return 1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 1.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test with old RETURN method
        let code = String::from("RETURN=1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 1.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        let code = String::from("return 1+1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 2.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };
    }

    #[test]
    fn test_if() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // Test hardcoded True
        let code = String::from(
            "
            n=1;
            if True { n=2; }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 2.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test hardcoded False
        let code = String::from(
            "
            n=1;
            if False { n=2; }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 1.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test expression True
        let code = String::from(
            "
            a=True; n=1;
            if a { n=2; }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 2.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test expression False
        let code = String::from(
            "
            a=False; n=1;
            if a { n=2; }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 1.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test if else
        let code = String::from(
            "
            a=False; n=1;
            if a { }
            else { n=3; }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 3.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test if else if
        let code = String::from(
            "
            a=False; b=True; n=1;
            if a { n=2; }
            elif b { n=3; }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 3.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test if else if else
        let code = String::from(
            "
            a=False; b=True; n=1;
            if a { n=2; }
            elif a { n=3; }
            else { n=4; }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 4.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };

        // Test if inside if
        let code = String::from(
            "
            a=True; n=1;
            if a { if a { n = 2; } }
            return n;",
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::Number(n) => assert_eq!(n, 2.0),
            ref data => panic!("Wrong datatype, {data:?}"),
        };
    }

    #[test]
    fn test_function() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return print(1);");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return print(1, 2);");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return no_such_function(1);");
        match aw_query::query(&code, &interval, &ds) {
            Ok(ok) => panic!("Expected QueryError, got {ok:?}"),
            Err(e) => match e {
                QueryError::VariableNotDefined(qe) => assert_eq!(qe, "no_such_function"),
                qe => panic!("Expected QueryError::VariableNotDefined, got {qe:?}"),
            },
        }

        let code = String::from("invalid_type=1; return invalid_type(1);");
        match aw_query::query(&code, &interval, &ds) {
            Ok(ok) => panic!("Expected QueryError, got {ok:?}"),
            Err(e) => match e {
                QueryError::InvalidType(qe) => assert_eq!(qe, "invalid_type"),
                qe => panic!("Expected QueryError::VariableNotDefined, got {qe:?}"),
            },
        }
    }

    #[test]
    fn test_flood_pulsetime() {
        use chrono::{DateTime, Utc};
        use std::str::FromStr;

        let ds = setup_datastore_with_bucket();
        let start: DateTime<Utc> = DateTime::from_str("2000-01-01T00:00:00Z").unwrap();
        let e1 = Event {
            id: None,
            timestamp: start,
            duration: Duration::seconds(10),
            data: json_map! {"key": json!("a")},
        };
        let e2 = Event {
            id: None,
            timestamp: start + Duration::seconds(17),
            duration: Duration::seconds(10),
            data: json_map! {"key": json!("b")},
        };
        ds.insert_events(BUCKET_ID, &[e1, e2]).unwrap();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let durations = |args: &str| -> Vec<f64> {
            let code = format!(r#"return flood(query_bucket("{BUCKET_ID}"){args});"#);
            match aw_query::query(&code, &interval, &ds).unwrap() {
                aw_query::DataType::List(l) => l
                    .into_iter()
                    .map(|e| match e {
                        aw_query::DataType::Event(e) => {
                            e.duration.num_milliseconds() as f64 / 1000.0
                        }
                        ref data => panic!("Wrong datatype, {data:?}"),
                    })
                    .collect(),
                ref data => panic!("Wrong datatype, {data:?}"),
            }
        };
        // The 7 s gap is left alone with the default pulsetime of 5 s
        assert_eq!(durations(""), vec![10.0, 10.0]);
        assert_eq!(durations(", 6.5"), vec![10.0, 10.0]);
        // and filled in the middle when the gap is at most pulsetime
        assert_eq!(durations(", 7"), vec![13.5, 13.5]);
        assert_eq!(durations(", 10.5"), vec![13.5, 13.5]);

        // Negative pulsetimes and ones that don't fit in i64 nanoseconds are rejected
        for pulsetime in ["0 - 1", "0 - 0.0000000001", "1000000000000"] {
            let code = format!(r#"return flood(query_bucket("{BUCKET_ID}"), {pulsetime});"#);
            assert_err_type!(
                aw_query::query(&code, &interval, &ds),
                QueryError::InvalidFunctionParameters(_)
            );
        }
    }

    #[test]
    fn test_filter_period_intersect_overlapping_events() {
        use chrono::{DateTime, Utc};
        use std::str::FromStr;

        let ds = setup_datastore_with_bucket();
        let mut bucket = ds.get_bucket(BUCKET_ID).unwrap();
        for id in ["b2", "f"] {
            bucket.id = id.to_string();
            bucket.bid = None;
            ds.create_bucket(&bucket).unwrap();
        }
        let t0: DateTime<Utc> = DateTime::from_str("2000-01-01T00:00:00Z").unwrap();
        let ev = |start: i64, duration: i64, app: &str| Event {
            id: None,
            timestamp: t0 + Duration::seconds(start),
            duration: Duration::seconds(duration),
            data: json_map! {"app": json!(app)},
        };
        ds.insert_events(BUCKET_ID, &[ev(0, 10, "a")]).unwrap();
        ds.insert_events("b2", &[ev(1, 1, "b")]).unwrap();
        ds.insert_events("f", &[ev(0, 5, ""), ev(6, 2, "")])
            .unwrap();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = format!(
            r#"return filter_period_intersect(concat(query_bucket("{BUCKET_ID}"), query_bucket("b2")), query_bucket("f"));"#
        );
        let res: Vec<(i64, i64, String)> = match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::List(l) => l
                .into_iter()
                .map(|e| match e {
                    aw_query::DataType::Event(e) => (
                        (e.timestamp - t0).num_seconds(),
                        e.duration.num_seconds(),
                        e.data["app"].as_str().unwrap().to_string(),
                    ),
                    ref data => panic!("Wrong datatype, {data:?}"),
                })
                .collect(),
            ref data => panic!("Wrong datatype, {data:?}"),
        };
        assert_eq!(
            res,
            vec![
                (0, 5, "a".to_string()),
                (1, 1, "b".to_string()),
                (6, 2, "a".to_string())
            ]
        );
    }

    #[test]
    fn test_all_functions() {
        let ds = setup_datastore_populated();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return query_bucket(\"testid\");");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = format!(
            r#"
            events = query_bucket(find_bucket("{}", "testhost"));
            events = flood(events);
            events = sort_by_duration(events);
            events = limit_events(events, 10000);
            events = sort_by_timestamp(events);
            events = concat(events, query_bucket("{}"));
            events = categorize(events, [[["test"], {{ "type": "regex", "regex": "value$" }}], [["test", "testing"], {{ "type": "regex", "regex": "value$" }}]]);
            events = tag(events, [["testtag", {{ "type": "regex", "regex": "test$" }}], ["another testtag", {{ "type": "regex", "regex": "test-pat$" }}]]);
            total_duration = sum_durations(events);
            bucketnames = query_bucket_names();
            print("test", "test2");
            url_events = split_url_events (events);
            filtered_events = filter_period_intersect(events, events);
            filtered_events = filter_keyvals(events, "$category", [["Uncategorized"]]);
            filtered_events = filter_keyvals_regex(events, "key", "regex");
            chunked_events = chunk_events_by_key(events, "key");
            merged_events = merge_events_by_keys(events, ["key"]);
            return  merged_events;"#,
            "testid", "testid"
        );
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::List(l) => l,
            ref data => panic!("Wrong datatype, {data:?}"),
        };
        // TODO: assert_eq result
    }

    #[test]
    fn test_filter_keyvals_regex_composed_and_decomposed_letters() {
        // macOS stores "ガ" in file names as "カ" and a mark, a keyboard types one character
        let (composed, decomposed) = ("ガイド", "カ\u{3099}イト\u{3099}");
        let ds = setup_datastore_with_bucket();
        let events: Vec<Event> = [composed, decomposed, "カイト"]
            .iter()
            .map(|title| {
                let data = serde_json::json!({ "title": title });
                Event::new(
                    chrono::Utc::now(),
                    chrono::Duration::seconds(1),
                    data.as_object().unwrap().clone(),
                )
            })
            .collect();
        ds.insert_events(BUCKET_ID, &events).unwrap();
        let interval =
            TimeInterval::new_from_string("1970-01-01T00:00:00Z/2200-01-01T00:00:00Z").unwrap();
        for (pattern, found) in [
            (composed, 2),
            (decomposed, 2),
            // Composed, this is no valid range
            ("[ァ-ヶ\u{f900}-\u{fa6d}]+", 3),
        ] {
            let code = format!(
                r#"RETURN = filter_keyvals_regex(query_bucket("{BUCKET_ID}"), "title", "^{pattern}$");"#
            );
            match aw_query::query(&code, &interval, &ds).unwrap() {
                aw_query::DataType::List(l) => assert_eq!(l.len(), found, "{pattern:?}"),
                ref data => panic!("Wrong datatype, {data:?}"),
            };
        }
    }

    #[test]
    fn test_filter_keyvals_numbers() {
        // Numbers in a query are floats, while watchers usually store integers
        let ds = setup_datastore_with_bucket();
        let events: Vec<Event> = serde_json::from_str(
            r#"[
                {"timestamp": "2026-01-01T10:00:00Z", "duration": 1, "data": {"a": 1}},
                {"timestamp": "2026-01-01T10:00:01Z", "duration": 1, "data": {"a": 2.0}},
                {"timestamp": "2026-01-01T10:00:02Z", "duration": 1, "data": {"a": 2.5}},
                {"timestamp": "2026-01-01T10:00:03Z", "duration": 1, "data": {"a": [1, 2]}},
                {"timestamp": "2026-01-01T10:00:04Z", "duration": 1, "data": {"a": 3}},
                {"timestamp": "2026-01-01T10:00:05Z", "duration": 1, "data": {"a": 9007199254740992}},
                {"timestamp": "2026-01-01T10:00:06Z", "duration": 1, "data": {"a": 9007199254740993}}
            ]"#,
        )
        .unwrap();
        ds.insert_events(BUCKET_ID, &events).unwrap();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let values = |function: &str| {
            let code = format!(
                r#"events = sort_by_timestamp(query_bucket("{BUCKET_ID}"));
                return {function}(events, "a", [1, 2, 2.5, [1, 2], 9007199254740992]);"#
            );
            let result = aw_query::query(&code, &interval, &ds).unwrap();
            let events: Vec<Event> = Vec::try_from(&result).unwrap();
            events
                .into_iter()
                .map(|e| e.data["a"].clone())
                .collect::<Vec<_>>()
        };
        // 2^53 + 1 rounds to 2^53 as a float, so it must not match the 2^53 query value
        assert_eq!(
            values("filter_keyvals"),
            [
                json!(1),
                json!(2.0),
                json!(2.5),
                json!([1, 2]),
                json!(9007199254740992_u64)
            ]
        );
        assert_eq!(
            values("exclude_keyvals"),
            [json!(3), json!(9007199254740993_u64)]
        );
    }

    #[test]
    fn test_categorize() {
        let ds = setup_datastore_populated();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = format!(
            r#"
            events = query_bucket("{}");
            events = categorize(events, [[["Test", "Subtest"], {{ "type": "regex", "regex": "^value$" }}]]);
            return  events;"#,
            "testid"
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();

        let event = events.first().unwrap();
        let cats = event.data.get("$category").unwrap();
        assert_eq!(cats, &serde_json::json!(vec!["Test", "Subtest"]));
    }

    #[test]
    fn test_categorize_priority_overrides_depth() {
        let ds = setup_datastore_populated();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // Without priority, the deeper rule wins (existing contract).
        let code = format!(
            r#"
            events = query_bucket("{}");
            events = categorize(events, [[["A"], {{ "type": "regex", "regex": "^value$" }}], [["B", "B1"], {{ "type": "regex", "regex": "^value$" }}]]);
            return  events;"#,
            "testid"
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        assert_eq!(
            events.first().unwrap().data.get("$category").unwrap(),
            &serde_json::json!(vec!["B", "B1"])
        );

        // With an explicit priority on A, organizational depth no longer wins.
        let code = format!(
            r#"
            events = query_bucket("{}");
            events = categorize(events, [[["A"], {{ "type": "regex", "regex": "^value$", "priority": 25 }}], [["B", "B1"], {{ "type": "regex", "regex": "^value$" }}]]);
            return  events;"#,
            "testid"
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        assert_eq!(
            events.first().unwrap().data.get("$category").unwrap(),
            &serde_json::json!(vec!["A"])
        );

        // `weight` is accepted as an alias for `priority`.
        let code = format!(
            r#"
            events = query_bucket("{}");
            events = categorize(events, [[["A"], {{ "type": "regex", "regex": "^value$", "weight": 25 }}], [["B", "B1"], {{ "type": "regex", "regex": "^value$" }}]]);
            return  events;"#,
            "testid"
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        assert_eq!(
            events.first().unwrap().data.get("$category").unwrap(),
            &serde_json::json!(vec!["A"])
        );
    }

    #[test]
    fn test_categorize_negative_priority() {
        let ds = setup_datastore_populated();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // A negative priority is a valid rule priority (it deprioritizes the
        // rule), and the webui sends the rules as a literal in the query
        // string, so the query language has to parse negative numbers.
        let code = format!(
            r#"
            events = query_bucket("{}");
            events = categorize(events, [[["A"], {{ "type": "regex", "regex": "^value$", "priority": -100 }}], [["B", "B1"], {{ "type": "regex", "regex": "^value$" }}]]);
            return  events;"#,
            "testid"
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        assert_eq!(
            events.first().unwrap().data.get("$category").unwrap(),
            &serde_json::json!(vec!["B", "B1"])
        );
    }

    #[test]
    fn test_tag() {
        let ds = setup_datastore_populated();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = format!(
            r#"
            events = query_bucket("{}");
            events = tag(events, [["testtag", {{ "type": "regex", "regex": "value$" }}], ["another testtag", {{ "type": "regex", "regex": "value$" }}]]);
            return  events;"#,
            "testid"
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();

        let event = events.first().unwrap();
        let tags = event.data.get("$tags").unwrap().as_array().unwrap();
        assert_eq!(tags.len(), 2);
    }

    #[test]
    fn test_tag_select_keys() {
        let ds = setup_datastore_with_bucket();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let event = Event {
            id: None,
            timestamp: chrono::Utc::now(),
            duration: Duration::seconds(0),
            data: json_map! {
                "app": json!("terminal"),
                "title": json!("just a test"),
                "pid": json!(123)
            },
        };
        ds.insert_events(BUCKET_ID, &[event]).unwrap();

        let code = format!(
            r#"
            events = query_bucket("{}");
            events = tag(events, [["title-match", {{ "type": "regex", "regex": "test$", "select_keys": ["title"] }}], ["app-match", {{ "type": "regex", "regex": "test$", "select_keys": ["app"] }}], ["pid-match", {{ "type": "regex", "regex": "123", "select_keys": ["pid"] }}], ["missing-match", {{ "type": "regex", "regex": "test", "select_keys": ["missing"] }}]]);
            return  events;"#,
            BUCKET_ID
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();

        let event = events.first().unwrap();
        let tags = event.data.get("$tags").unwrap();
        assert_eq!(tags, &serde_json::json!(vec!["title-match"]));
    }

    #[test]
    fn test_tag_fields_map() {
        // Option B for ActivityWatch/aw-webui#939: per-field patterns on the
        // existing `regex` rule, ANDed. mstsc and winbox show the same host in
        // their titles, so only app AND title distinguish them.
        let ds = setup_datastore_with_bucket();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let event = |app: &str, title: &str| Event {
            id: None,
            timestamp: chrono::Utc::now(),
            duration: Duration::seconds(1),
            data: json_map! { "app": json!(app), "title": json!(title) },
        };
        ds.insert_events(
            BUCKET_ID,
            &[
                event("mstsc.exe", "office.example.com - Remote Desktop"),
                event("winbox64.exe", "admin@office.example.com"),
                event("firefox", "office.example.com"),
            ],
        )
        .unwrap();

        let code = format!(
            r#"
            events = query_bucket("{}");
            events = tag(events, [["rdp", {{ "type": "regex", "fields": {{ "app": "mstsc.exe", "title": "office.example" }} }}], ["winbox", {{ "type": "regex", "fields": {{ "app": "winbox", "title": "office.example" }} }}]]);
            return  events;"#,
            BUCKET_ID
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        assert_eq!(events.len(), 3);

        // `query_bucket` returns events newest-first, so key by app instead of
        // relying on insertion order.
        let tags_by_app: std::collections::HashMap<String, serde_json::Value> = events
            .iter()
            .map(|e| {
                (
                    e.data.get("app").unwrap().as_str().unwrap().to_string(),
                    e.data.get("$tags").cloned().unwrap(),
                )
            })
            .collect();
        assert_eq!(tags_by_app["mstsc.exe"], serde_json::json!(vec!["rdp"]));
        assert_eq!(
            tags_by_app["winbox64.exe"],
            serde_json::json!(vec!["winbox"])
        );
        assert_eq!(
            tags_by_app["firefox"],
            serde_json::json!(Vec::<String>::new())
        );

        // Empty `regex`/`select_keys` count as unset, so a config that serializes
        // them next to `fields` still parses. A server that predates the field
        // map reads an empty `regex` alone as no match, but an empty
        // `select_keys` list is a compile error there, so editors should omit
        // both members rather than send them empty.
        let code = format!(
            r#"
            events = query_bucket("{}");
            events = tag(events, [["rdp", {{ "type": "regex", "regex": "", "select_keys": [], "fields": {{ "app": "mstsc" }} }}]]);
            return  events;"#,
            BUCKET_ID
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        let rdp_tags: Vec<_> = events
            .iter()
            .filter(|e| e.data.get("app").unwrap().as_str() == Some("mstsc.exe"))
            .map(|e| e.data.get("$tags").cloned().unwrap())
            .collect();
        assert_eq!(rdp_tags, vec![serde_json::json!(vec!["rdp"])]);
    }

    #[test]
    fn test_rule_parsing_fields_map() {
        let ds = setup_datastore_populated();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // A fields rule may not smuggle in a single pattern: older servers read
        // only `regex`, so silently ignoring it would change what the rule means.
        for member in [r#""regex": "value""#, r#""select_keys": ["app"]"#] {
            let code = format!(
                r#"
                events = [];
                events = tag(events, [["t", {{ "type": "regex", {member}, "fields": {{ "app": "value" }} }}]]);
                return  events;"#
            );
            let res = aw_query::query(&code, &interval, &ds);
            assert_err_type!(res, QueryError::InvalidFunctionParameters(_));
        }

        // Malformed or empty field maps are rejected rather than matching all.
        for fields in [
            r#""fields": []"#,
            r#""fields": {}"#,
            r#""fields": { "app": 5 }"#,
            r#""fields": { "app": "" }"#,
        ] {
            let code = format!(
                r#"
                events = [];
                events = tag(events, [["t", {{ "type": "regex", {fields} }}]]);
                return  events;"#
            );
            let res = aw_query::query(&code, &interval, &ds);
            assert_err_type!(res, QueryError::InvalidFunctionParameters(_));
        }

        // One broken field disables the whole rule. Matching on the other field
        // alone would tag more than the rule asks for.
        let code = r#"
            events = query_bucket("testid");
            events = tag(events, [
                ["broken", { "type": "regex", "fields": { "key": "value", "title": "(" } }],
                ["good", { "type": "regex", "fields": { "key": "value" } }]
            ]);
            return  events;"#;
        let result = aw_query::query(code, &interval, &ds).unwrap();
        let events = Vec::<Event>::try_from(&result).unwrap();
        assert!(!events.is_empty());
        for event in events {
            assert_eq!(event.data["$tags"], serde_json::json!(["good"]));
        }
    }

    #[test]
    fn test_rule_parsing() {
        let ds = setup_datastore_populated();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // Test rule where rule is not a dict
        let code = r#"
            events = [];
            events = tag(events, ["test", false]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test rule without type
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test invalid rule type
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": false }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test invalid rule name
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "rgex" }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test "none" rule type
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "none" }]]);
            return  events;"#;
        aw_query::query(code, &interval, &ds).unwrap();

        // Test regex rule where regex field has wrong type
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": true }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test regex rule where regex field is not set
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex" }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test regex rule with ignore_case field
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": "test", "ignore_case": false }]]);
            return  events;"#;
        aw_query::query(code, &interval, &ds).unwrap();

        // Test regex rule with valid select_keys field
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": "test", "select_keys": ["key"] }]]);
            return  events;"#;
        aw_query::query(code, &interval, &ds).unwrap();

        // Test regex rule where ignore_case field is of invalid type
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": "test", "ignore_case": "" }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test regex rule where select_keys field is of invalid type
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": "test", "select_keys": "key" }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test regex rule where select_keys contains non-string values
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": "test", "select_keys": ["key", false] }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test regex rule where select_keys is empty
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": "test", "select_keys": [] }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // An uncompilable regex skips its rule, not the query
        let code = r#"
            events = [];
            events = tag(events, [["testtag", { "type": "regex", "regex": "!#¤%&/(=" }]]);
            return  events;"#;
        aw_query::query(code, &interval, &ds).unwrap();

        // Test categorize rule with non-integer priority
        let code = r#"
            events = [];
            events = categorize(events, [[["test"], { "type": "regex", "regex": "test", "priority": 1.5 }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));

        // Test categorize rule with non-numeric priority
        let code = r#"
            events = [];
            events = categorize(events, [[["test"], { "type": "regex", "regex": "test", "priority": "high" }]]);
            return  events;"#;
        let res = aw_query::query(code, &interval, &ds);
        assert_err_type!(res, QueryError::InvalidFunctionParameters(_));
    }

    #[test]
    fn test_logical_rules() {
        // Query-level coverage for the all/any logical rules: the JSON accepted by
        // `tag`/`categorize` is exercised end to end, not just the rule constructor.
        let ds = setup_datastore_populated();
        // Next to the two `value` events, one that differs and has a second field.
        let other = Event {
            id: None,
            timestamp: chrono::Utc::now(),
            duration: Duration::seconds(0),
            data: json_map! {"key": json!("value2"), "app": json!("Safari")},
        };
        ds.insert_events(BUCKET_ID, &[other]).unwrap();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let run = |code: &str| -> Vec<Event> {
            let result: DataType = aw_query::query(code, &interval, &ds).unwrap();
            Vec::try_from(&result).unwrap()
        };
        let count_tagged = |events: &[Event], tag: &str| -> usize {
            events
                .iter()
                .filter(|e| {
                    e.data
                        .get("$tags")
                        .and_then(|t| t.as_array())
                        .is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some(tag)))
                })
                .count()
        };

        // `any` matches when any nested rule matches; every event matches one branch.
        let code = format!(
            r#"
            events = query_bucket("{BUCKET_ID}");
            events = tag(events, [["logical-any", {{ "type": "any", "rules": [
                {{ "type": "regex", "regex": "^value$" }},
                {{ "type": "regex", "regex": "^value2$" }}
            ] }}]]);
            return  events;"#
        );
        let events = run(&code);
        assert_eq!(events.len(), 3);
        assert_eq!(count_tagged(&events, "logical-any"), events.len());

        // `all` requires every nested rule: one event has both values, and no
        // event has both of the second pair although each value occurs.
        let code = format!(
            r#"
            events = query_bucket("{BUCKET_ID}");
            events = tag(events, [
                ["both", {{ "type": "all", "rules": [
                    {{ "type": "regex", "regex": "^value2$" }},
                    {{ "type": "regex", "regex": "^Safari$" }}
                ] }}],
                ["never", {{ "type": "all", "rules": [
                    {{ "type": "regex", "regex": "^value$" }},
                    {{ "type": "regex", "regex": "^Safari$" }}
                ] }}]
            ]);
            return  events;"#
        );
        let events = run(&code);
        assert_eq!(count_tagged(&events, "both"), 1);
        assert_eq!(count_tagged(&events, "never"), 0);

        // Nesting: the third event is only reached through the inner `all`.
        let code = format!(
            r#"
            events = query_bucket("{BUCKET_ID}");
            events = tag(events, [["logical-nested", {{ "type": "any", "rules": [
                {{ "type": "regex", "regex": "^value$" }},
                {{ "type": "all", "rules": [
                    {{ "type": "regex", "regex": "^value2$" }},
                    {{ "type": "regex", "regex": "^Safari$" }}
                ] }}
            ] }}]]);
            return  events;"#
        );
        let events = run(&code);
        assert_eq!(count_tagged(&events, "logical-nested"), 3);

        // Clients send every category rule with every query, so a group without
        // rules, or one nested past the parser's bound, matches nothing and
        // leaves the other rules working instead of failing the query.
        let mut deep = r#"{ "type": "regex", "regex": "^value$" }"#.to_string();
        for _ in 0..40 {
            deep = format!(r#"{{ "type": "all", "rules": [{deep}] }}"#);
        }
        for skipped in [
            r#"{ "type": "all", "rules": [] }"#,
            r#"{ "type": "any", "rules": [] }"#,
            deep.as_str(),
        ] {
            let code = format!(
                r#"
                events = query_bucket("{BUCKET_ID}");
                events = tag(events, [["skipped", {skipped}], ["ok", {{ "type": "regex", "regex": "^value$" }}]]);
                return  events;"#
            );
            let events = run(&code);
            assert_eq!(count_tagged(&events, "skipped"), 0);
            assert_eq!(count_tagged(&events, "ok"), 2);
        }

        // A missing `rules` field is rejected.
        let code = r#"
            events = [];
            events = tag(events, [["t", { "type": "any" }]]);
            return  events;"#;
        assert_err_type!(
            aw_query::query(code, &interval, &ds),
            QueryError::InvalidFunctionParameters(_)
        );

        // A `rules` field that is not a list is rejected.
        let code = r#"
            events = [];
            events = tag(events, [["t", { "type": "any", "rules": "nope" }]]);
            return  events;"#;
        assert_err_type!(
            aw_query::query(code, &interval, &ds),
            QueryError::InvalidFunctionParameters(_)
        );

        // Nesting within the bound still parses, and wrapping a rule in `all`
        // groups does not change which events it matches.
        let leaf = r#"{ "type": "regex", "regex": "^value$" }"#.to_string();
        let mut nested = leaf.clone();
        for _ in 0..8 {
            nested = format!(r#"{{ "type": "all", "rules": [{nested}] }}"#);
        }
        let code = format!(
            r#"
            events = query_bucket("{BUCKET_ID}");
            events = tag(events, [["flat", {leaf}], ["deep-ok", {nested}]]);
            return  events;"#
        );
        let events = run(&code);
        let flat_matches = count_tagged(&events, "flat");
        assert!(flat_matches > 0, "the leaf rule must match something");
        assert_eq!(count_tagged(&events, "deep-ok"), flat_matches);
    }

    #[test]
    fn test_string() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return \"test \\\" with escaped quote\";");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            aw_query::DataType::String(s) => assert_eq!(s, "test \" with escaped quote"),
            _ => panic!("Wrong datatype"),
        }
    }

    #[test]
    fn test_unlexable_character_is_a_parse_error() {
        // A character no token matches used to end the token stream silently,
        // so everything after it was dropped and the query still succeeded.
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        for code in [
            "return 1;\n@ return 2;",
            "return 1;\u{a0}return 2;",
            "return 1;\u{201c}x\u{201d}",
            "return 1; \"unterminated;",
        ] {
            let res = aw_query::query(code, &interval, &ds);
            assert_err_type!(res, QueryError::ParsingError(_));
        }
    }

    #[test]
    fn test_list() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return [];");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return [1];");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return [1+1];");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return [1,1];");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return [1,1+2];");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return [1,1+1,1+2+3,4/3,[1+2]];");
        aw_query::query(&code, &interval, &ds).unwrap();
    }

    #[test]
    fn test_comment() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return 1;# testing 123");
        aw_query::query(&code, &interval, &ds).unwrap();
    }

    #[test]
    fn test_dict() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return {};");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return {\"test\": 2};");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return {\"test\": 2, \"test2\": \"teststr\"};");
        aw_query::query(&code, &interval, &ds).unwrap();

        let code = String::from("return {\"test\": {\"test\": \"test\"}};");
        aw_query::query(&code, &interval, &ds).unwrap();
    }

    #[test]
    fn test_concat() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // Append lists
        let code = String::from("return [1]+[2];");
        let res = aw_query::query(&code, &interval, &ds).unwrap();
        let v = vec![DataType::Number(1.0), DataType::Number(2.0)];
        assert_eq!(res, DataType::List(v));

        // Append strings
        let code = String::from(r#"return "a"+"b";"#);
        let res = aw_query::query(&code, &interval, &ds).unwrap();
        assert_eq!(res, DataType::String("ab".to_string()));
    }

    #[test]
    fn test_type_errors_do_not_dump_values() {
        let ds = setup_datastore_with_bucket();
        let title = "x".repeat(1000);
        let events: Vec<Event> = (0..50)
            .map(|i| Event {
                id: None,
                timestamp: chrono::Utc::now() - Duration::minutes(i),
                duration: Duration::seconds(1),
                data: json_map! {"title": json!(title)},
            })
            .collect();
        ds.insert_events(BUCKET_ID, &events).unwrap();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let cases = [
            (
                "return find_bucket(e);",
                r#"InvalidFunctionParameters("Expected function parameter of type String, list contains List of 50 items")"#,
            ),
            (
                "return sum_durations([e]);",
                r#"InvalidFunctionParameters("Expected function parameter of type List of Events, list contains List of 50 items")"#,
            ),
            (
                "return sum_durations(1);",
                r#"InvalidFunctionParameters("Expected function parameter of type List, got Number")"#,
            ),
            (
                "return merge_events_by_keys([e], [\"title\"]);",
                r#"InvalidFunctionParameters("Expected function parameter of type List of Events, list contains List of 50 items")"#,
            ),
            (
                "return contains(1, \"a\");",
                r#"InvalidFunctionParameters("function contains got first argument Number, expected type List or Dict")"#,
            ),
            (
                "return contains({\"a\": e}, e);",
                r#"InvalidFunctionParameters("function contains got second argument List of 50 items, expected type String")"#,
            ),
            (
                "return e == 1;",
                r#"InvalidType("Cannot compare values of different types List of 50 items and Number")"#,
            ),
            (
                "if e { RETURN = 1; }",
                r#"InvalidType("if condition must be a boolean, got List of 50 items")"#,
            ),
            (
                "if False { RETURN = 1; } elif {\"a\": e} { RETURN = 2; }",
                r#"InvalidType("if condition must be a boolean, got Dict of 1 entry")"#,
            ),
            (
                "if 1 { RETURN = 1; }",
                r#"InvalidType("if condition must be a boolean, got Number")"#,
            ),
            (
                "return tag(e, [[\"a\"]]);",
                r#"InvalidFunctionParameters("Expected function parameter of type list of (tag, rule) tuples, got List of 1 item")"#,
            ),
            (
                "return tag(e, [\"a\"]);",
                r#"InvalidFunctionParameters("Expected function parameter of type list of (tag, rule) tuples, got String")"#,
            ),
            (
                "return tag(e, [[\"a\", e]]);",
                r#"InvalidFunctionParameters("Expected rule dict, got List of 50 items")"#,
            ),
            (
                "return categorize(e, [[[\"a\"]]]);",
                r#"InvalidFunctionParameters("Expected function parameter of type list of (category, rule) tuples, got List of 1 item")"#,
            ),
            (
                "return categorize(e, [\"a\"]);",
                r#"InvalidFunctionParameters("Expected function parameter of type list of (category, rule) tuples, got String")"#,
            ),
            (
                "return categorize(e, [[e, {\"type\": \"none\"}]]);",
                r#"InvalidFunctionParameters("Expected function parameter of type String, list contains Event")"#,
            ),
            (
                "return limit_events(e, e);",
                r#"InvalidFunctionParameters("Expected function parameter of type Number, got List of 50 items")"#,
            ),
        ];
        for (body, expected) in cases {
            let code = format!(r#"e = query_bucket("{BUCKET_ID}"); {body}"#);
            match aw_query::query(&code, &interval, &ds) {
                Ok(ok) => panic!("Expected an error for {body}, got {ok:?}"),
                Err(e) => assert_eq!(format!("{e:?}"), expected, "for {body}"),
            }
        }
    }

    #[test]
    fn test_contains() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        // test list true
        let code = String::from(r#"a = ["b", "a"]; return contains(a, "a");"#);
        let res = aw_query::query(&code, &interval, &ds).unwrap();
        assert_eq!(res, DataType::Bool(true));

        // test list false
        let code = String::from(r#"a = ["b", "a"]; return contains(a, "c");"#);
        let res = aw_query::query(&code, &interval, &ds).unwrap();
        assert_eq!(res, DataType::Bool(false));

        // test dict true
        let code = String::from(r#"a = {"a": 1}; return contains(a, "a");"#);
        let res = aw_query::query(&code, &interval, &ds).unwrap();
        assert_eq!(res, DataType::Bool(true));

        // test dict false
        let code = String::from(r#"a = {"b": 1}; return contains(a, "a");"#);
        let res = aw_query::query(&code, &interval, &ds).unwrap();
        assert_eq!(res, DataType::Bool(false));
    }

    #[test]
    fn test_math() {
        let ds = setup_datastore_empty();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();

        let code = String::from("return 1+1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 2.0),
            num => panic!("Expected number, got {num:?}"),
        };

        let code = String::from("return 1-1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 0.0),
            num => panic!("Expected number, got {num:?}"),
        };

        let code = String::from("return 3*5;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 15.0),
            num => panic!("Expected number, got {num:?}"),
        };

        let code = String::from("return 4/2;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 2.0),
            num => panic!("Expected number, got {num:?}"),
        };

        let code = String::from("return 1/0;");
        let res = aw_query::query(&code, &interval, &ds);
        assert_err_type!(res, QueryError::MathError(_));

        let code = String::from("return 2.5%1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 0.5),
            num => panic!("Expected number, got {num:?}"),
        };

        let code = String::from("return 1+1+0+1;");
        match aw_query::query(&code, &interval, &ds).unwrap() {
            DataType::Number(n) => assert_eq!(n, 3.0),
            num => panic!("Expected number, got {num:?}"),
        };
    }

    #[test]
    fn test_merge_subwatcher_fields() {
        let ds = setup_datastore_with_bucket();
        let interval = TimeInterval::new_from_string(TIME_INTERVAL).unwrap();
        let now = chrono::Utc::now();

        // Insert base window events
        let base_events = vec![Event {
            id: None,
            timestamp: now,
            duration: Duration::seconds(10),
            data: json_map! {"app": json!("Firefox"), "file": json!("base.rs")},
        }];
        ds.insert_events(BUCKET_ID, &base_events).unwrap();

        // Insert editor events in a separate bucket
        let editor_bucket_id = "editor-testid";
        let editor_bucket = Bucket {
            bid: None,
            id: editor_bucket_id.to_string(),
            _type: "editor".to_string(),
            client: "testclient".to_string(),
            hostname: "testhost".to_string(),
            created: Some(chrono::Utc::now()),
            data: json_map! {},
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        ds.create_bucket(&editor_bucket).unwrap();
        let editor_events = vec![Event {
            id: None,
            timestamp: now,
            duration: Duration::seconds(5),
            data: json_map! {
                "project": json!("gptme"),
                "file": json!("src/main.rs"),
                "language": json!("Rust")
            },
        }];
        ds.insert_events("editor-testid", &editor_events).unwrap();

        // Query: fetch window events, enrich with editor fields via merge_subwatcher_fields
        let code = format!(
            r#"
            events = query_bucket("{}");
            editor_events = flood(query_bucket("editor-testid"));
            events = merge_subwatcher_fields(events, editor_events, ["project", "file"]);
            return  events;"#,
            BUCKET_ID
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        // The base event is split where the editor event ends; total time is kept
        assert_eq!(events.len(), 2);
        let event = events.first().unwrap();
        assert_eq!(event.duration, Duration::seconds(5));
        assert_eq!(event.data.get("project").unwrap(), &json!("gptme"));
        assert_eq!(event.data.get("file").unwrap(), &json!("base.rs"));
        // language was not in keys, should not be present
        assert!(event.data.get("language").is_none());
        // original fields are preserved
        assert_eq!(event.data.get("app").unwrap(), &json!("Firefox"));
        assert_eq!(events[1].duration, Duration::seconds(5));
        assert!(events[1].data.get("project").is_none());

        // Optional fourth argument selects the conflict policy
        let code = format!(
            r#"
            events = query_bucket("{}");
            editor_events = query_bucket("editor-testid");
            return merge_subwatcher_fields(events, editor_events, ["file"], "sub_wins");"#,
            BUCKET_ID
        );
        let result: DataType = aw_query::query(&code, &interval, &ds).unwrap();
        let events: Vec<Event> = Vec::try_from(&result).unwrap();
        assert_eq!(events[0].data.get("file").unwrap(), &json!("src/main.rs"));
        assert_eq!(events[1].data.get("file").unwrap(), &json!("base.rs"));

        // An invalid conflict policy is a query error, not a panic
        let code = format!(
            r#"
            events = query_bucket("{}");
            return merge_subwatcher_fields(events, events, ["app"], "invalid");"#,
            BUCKET_ID
        );
        assert!(aw_query::query(&code, &interval, &ds).is_err());
    }

    #[test]
    fn test_assigns_timeinterval_deep_tree_cleanup() {
        // Run in a child process: a stack overflow aborts rather than unwinds.
        const CHILD: &str = "AW_TEST_ASSIGNMENT_DEEP_TREE";
        if std::env::var_os(CHILD).is_some() {
            for assignment in [false, true] {
                // The last statement is visited first, so the assignment case
                // also covers cleanup after what used to be an early return.
                let suffix = if assignment { "TIMEINTERVAL = 1;" } else { "" };
                let code = format!("RETURN = {}1; {suffix}", "1 + ".repeat(100_000));
                assert_eq!(aw_query::assigns_timeinterval(&code), assignment);
            }
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "query_tests::test_assigns_timeinterval_deep_tree_cleanup",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "deep AST inspection aborted: {status}");
    }

    #[test]
    fn test_assigns_timeinterval() {
        assert!(!aw_query::assigns_timeinterval(
            "events = query_bucket(\"x\"); RETURN = events;"
        ));
        // Reading it is fine; only assignment counts.
        assert!(!aw_query::assigns_timeinterval("RETURN = TIMEINTERVAL;"));
        assert!(aw_query::assigns_timeinterval(
            "TIMEINTERVAL = \"2000-01-01T00:00:00Z/2001-01-01T00:00:00Z\"; RETURN = 1;"
        ));
        assert!(aw_query::assigns_timeinterval(
            "if True { if True { TIMEINTERVAL = \"x\"; } } RETURN = 1;"
        ));
        assert!(!aw_query::assigns_timeinterval("this does not parse ("));
    }
}
