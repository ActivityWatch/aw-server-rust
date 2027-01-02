//! Query building utilities for ActivityWatch
//!
//! This module provides functionality to build canonical queries that are compatible
//! with the ActivityWatch query language. It includes support for:
//!
//! - Desktop and Android query parameters
//! - Server-side categorization classes fetching
//! - Browser events integration
//! - AFK filtering
//!
//! ## Server-side Classes
//!
//! The queries can automatically fetch categorization classes from the ActivityWatch server:
//!
//! ```rust
//! use aw_client_rust::queries::{DesktopQueryParams, QueryParams, QueryParamsBase};
//!
//! let params = DesktopQueryParams {
//!     base: QueryParamsBase {
//!         bid_browsers: vec![],
//!         classes: vec![], // Empty - will fetch from server
//!         filter_classes: vec![],
//!         filter_afk: true,
//!         include_audible: true,
//!     },
//!     bid_window: "aw-watcher-window_example".to_string(),
//!     bid_afk: "aw-watcher-afk_example".to_string(),
//!     always_active_pattern: None,
//! };
//!
//! // Automatically fetches classes from localhost:5600
//! let query = QueryParams::Desktop(params.clone()).canonical_events();
//!
//! ```

use crate::classes::{CategoryId, CategorySpec};
use serde::{Deserialize, Serialize};

/// Browser application names mapped by browser type
pub static BROWSER_APPNAMES: phf::Map<&'static str, &'static [&'static str]> = phf::phf_map! {
    "chrome" => &[
        // Chrome
        "Google Chrome",
        "Google-chrome",
        "chrome.exe",
        "google-chrome-stable",
        // Chromium
        "Chromium",
        "Chromium-browser",
        "Chromium-browser-chromium",
        "chromium.exe",
        // Pre-releases
        "Google-chrome-beta",
        "Google-chrome-unstable",
        // Brave (should this be merged with the brave entry?)
        "Brave-browser",
    ],
    "firefox" => &[
        "Firefox",
        "Firefox.exe",
        "firefox",
        "firefox.exe",
        "Firefox Developer Edition",
        "firefoxdeveloperedition",
        "Firefox-esr",
        "Firefox Beta",
        "Nightly",
        "org.mozilla.firefox",
    ],
    "opera" => &["opera.exe", "Opera"],
    "brave" => &["brave.exe"],
    "edge" => &[
        "msedge.exe",  // Windows
        "Microsoft Edge",  // macOS
    ],
    "vivaldi" => &["Vivaldi-stable", "Vivaldi-snapshot", "vivaldi.exe"],
};

pub const DEFAULT_LIMIT: u32 = 100;

/// Type alias for categorization classes
pub type ClassRule = (CategoryId, CategorySpec);

/// Base query parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryParamsBase {
    #[serde(default)]
    pub bid_browsers: Vec<String>,
    #[serde(default)]
    pub classes: Vec<ClassRule>,
    #[serde(default)]
    pub filter_classes: Vec<Vec<String>>,
    #[serde(default = "default_true")]
    pub filter_afk: bool,
    #[serde(default = "default_true")]
    pub include_audible: bool,
}

fn default_true() -> bool {
    true
}

/// Query parameters specific to desktop
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopQueryParams {
    #[serde(flatten)]
    pub base: QueryParamsBase,
    pub bid_window: String,
    pub bid_afk: String,
    #[serde(default)]
    pub always_active_pattern: Option<String>,
}

/// Query parameters specific to Android
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AndroidQueryParams {
    #[serde(flatten)]
    pub base: QueryParamsBase,
    pub bid_android: String,
}

/// Enum to represent different types of query parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum QueryParams {
    Desktop(DesktopQueryParams),
    Android(AndroidQueryParams),
}

impl QueryParams {
    /// Build canonical events query string
    pub fn canonical_events(&self) -> String {
        match self {
            QueryParams::Desktop(params) => build_desktop_canonical_events(params),
            QueryParams::Android(params) => build_android_canonical_events(params),
        }
    }
}

/// Helper function to serialize classes in the format expected by the categorize function
/// This version builds the query string directly without JSON serialization to avoid double-escaping
/// of backslashes. Both query parsers (aw-query and aw-server-python's query2) unescape only `\"`
/// in string literals, so double quotes are the one character that still needs escaping.
fn serialize_classes(classes: &[ClassRule]) -> String {
    let mut parts = Vec::new();

    for (category_id, category_spec) in classes {
        // Build category array string manually: ["Work", "Programming"]
        let category_str = format!(
            "[{}]",
            category_id
                .iter()
                .map(|s| format!("\"{}\"", escape_doublequote(s)))
                .collect::<Vec<_>>()
                .join(", ")
        );

        // Build spec object manually to avoid JSON escaping regex patterns
        let mut spec_parts = Vec::new();
        spec_parts.push(format!("\"type\": \"{}\"", category_spec.spec_type));

        // Only include patterns for non-"none" types; escape only double quotes (see above)
        if let (true, Some(fields)) = (category_spec.spec_type != "none", &category_spec.fields) {
            let patterns: Vec<String> = fields
                .iter()
                .map(|(field, pattern)| {
                    format!(
                        "\"{}\": \"{}\"",
                        escape_doublequote(field),
                        escape_doublequote(pattern)
                    )
                })
                .collect();
            // The empty regex is for servers that don't know `fields`: they match
            // nothing for it, and fail the whole query if it is missing.
            spec_parts.push("\"regex\": \"\"".to_string());
            spec_parts.push(format!("\"fields\": {{{}}}", patterns.join(", ")));
        } else if category_spec.spec_type != "none" {
            spec_parts.push(format!(
                "\"regex\": \"{}\"",
                escape_doublequote(&category_spec.regex)
            ));
            if let Some(keys) = category_spec
                .select_keys
                .as_ref()
                .filter(|keys| !keys.is_empty())
            {
                let keys = keys
                    .iter()
                    .map(|key| format!("\"{}\"", escape_doublequote(key)))
                    .collect::<Vec<_>>()
                    .join(", ");
                spec_parts.push(format!("\"select_keys\": [{keys}]"));
            }
        }

        if let Some(priority) = category_spec.priority.or(category_spec.weight) {
            spec_parts.push(format!("\"priority\": {priority}"));
        }

        // Always include ignore_case field
        spec_parts.push(format!("\"ignore_case\": {}", category_spec.ignore_case));

        let spec_str = format!("{{{}}}", spec_parts.join(", "));

        // Build the tuple [category, spec]
        parts.push(format!("[{}, {}]", category_str, spec_str));
    }

    format!("[{}]", parts.join(", "))
}

pub fn build_desktop_canonical_events(params: &DesktopQueryParams) -> String {
    let mut query = Vec::new();

    // Fetch window events
    query.push(format!(
        "events = flood(query_bucket(find_bucket(\"{}\")))",
        escape_doublequote(&params.bid_window)
    ));

    // Fetch not-afk events, also without the filter: full_desktop_query returns them
    let mut not_afk_query = format!(
        "not_afk = flood(query_bucket(find_bucket(\"{}\")));
not_afk = filter_keyvals(not_afk, \"status\", [\"not-afk\"])",
        escape_doublequote(&params.bid_afk)
    );

    // Add treat_as_active functionality if pattern is provided
    if let Some(ref pattern) = params.always_active_pattern {
        not_afk_query.push_str(&format!(
            ";
not_treat_as_afk = filter_keyvals_regex(events, \"app\", \"{}\");
not_afk = period_union(not_afk, not_treat_as_afk);
not_treat_as_afk = filter_keyvals_regex(events, \"title\", \"{}\");
not_afk = period_union(not_afk, not_treat_as_afk)",
            escape_doublequote(pattern),
            escape_doublequote(pattern)
        ));
    }

    query.push(not_afk_query);

    // Add browser events if any browser buckets specified
    if !params.base.bid_browsers.is_empty() {
        query.push(build_browser_events(params));

        if params.base.include_audible {
            query.push(
                "audible_events = filter_keyvals(browser_events, \"audible\", [true]);
not_afk = period_union(not_afk, audible_events)"
                    .to_string(),
            );
        }
    }

    // Filter out window events when user was AFK
    if params.base.filter_afk {
        query.push("events = filter_period_intersect(events, not_afk)".to_string());
        // After the audible period_union above, so that audible tabs stay counted
        if !params.base.bid_browsers.is_empty() {
            query.push(
                "browser_events = filter_period_intersect(browser_events, not_afk)".to_string(),
            );
        }
    }

    // An empty class list still categorizes, so that events read as Uncategorized
    query.push(format!(
        "events = categorize(events, {})",
        serialize_classes(&params.base.classes)
    ));

    // Filter categories if specified
    if !params.base.filter_classes.is_empty() {
        query.push(format!(
            "events = filter_keyvals(events, \"$category\", {})",
            serde_json::to_string(&params.base.filter_classes).unwrap()
        ));
    }

    query.join(";\n") + ";"
}

pub fn build_android_canonical_events(params: &AndroidQueryParams) -> String {
    let mut query = Vec::new();

    // Fetch app events
    query.push(format!(
        "events = flood(query_bucket(find_bucket(\"{}\")))",
        escape_doublequote(&params.bid_android)
    ));

    // Merge events by app
    query.push("events = merge_events_by_keys(events, [\"app\"])".to_string());

    // An empty class list still categorizes, so that events read as Uncategorized
    query.push(format!(
        "events = categorize(events, {})",
        serialize_classes(&params.base.classes)
    ));

    // Filter categories if specified
    if !params.base.filter_classes.is_empty() {
        query.push(format!(
            "events = filter_keyvals(events, \"$category\", {})",
            serde_json::to_string(&params.base.filter_classes).unwrap()
        ));
    }

    query.join(";\n") + ";"
}

pub fn build_browser_events(params: &DesktopQueryParams) -> String {
    let mut query = String::from("browser_events = [];");

    for browser_bucket in &params.base.bid_browsers {
        for (browser_name, app_names) in BROWSER_APPNAMES.entries() {
            if browser_bucket.contains(browser_name) {
                query.push_str(&format!(
                    "
events_{0} = flood(query_bucket(\"{1}\"));
window_{0} = filter_keyvals(events, \"app\", {2});
events_{0} = filter_period_intersect(events_{0}, window_{0});
events_{0} = split_url_events(events_{0});
browser_events = concat(browser_events, events_{0});
browser_events = sort_by_timestamp(browser_events)",
                    browser_name,
                    escape_doublequote(browser_bucket),
                    serde_json::to_string(app_names).unwrap()
                ));
            }
        }
    }
    query
}

/// Build a full desktop query using default localhost:5600 configuration
pub fn full_desktop_query(params: &DesktopQueryParams) -> String {
    let mut query = QueryParams::Desktop(params.clone()).canonical_events();

    // Add basic event aggregations
    query.push_str(&format!(
        "
        title_events = sort_by_duration(merge_events_by_keys(events, [\"app\", \"title\"]));
        app_events = sort_by_duration(merge_events_by_keys(title_events, [\"app\"]));
        cat_events = sort_by_duration(merge_events_by_keys(events, [\"$category\"]));
        app_events = limit_events(app_events, {});
        title_events = limit_events(title_events, {});
        duration = sum_durations(events);
        ",
        DEFAULT_LIMIT, DEFAULT_LIMIT
    ));

    // Add browser-specific query parts if browser buckets exist
    if !params.base.bid_browsers.is_empty() {
        query.push_str(&format!(
            "
            browser_events = split_url_events(browser_events);
            browser_urls = merge_events_by_keys(browser_events, [\"url\"]);
            browser_urls = sort_by_duration(browser_urls);
            browser_urls = limit_events(browser_urls, {});
            browser_domains = merge_events_by_keys(browser_events, [\"$domain\"]);
            browser_domains = sort_by_duration(browser_domains);
            browser_domains = limit_events(browser_domains, {});
            browser_duration = sum_durations(browser_events);
            ",
            DEFAULT_LIMIT, DEFAULT_LIMIT
        ));
    } else {
        query.push_str(
            "
            browser_events = [];
            browser_urls = [];
            browser_domains = [];
            browser_duration = 0;
            ",
        );
    }

    // Add return statement
    query.push_str(
        "
        RETURN = {
            \"events\": events,
            \"window\": {
                \"app_events\": app_events,
                \"title_events\": title_events,
                \"cat_events\": cat_events,
                \"active_events\": not_afk,
                \"duration\": duration
            },
            \"browser\": {
                \"domains\": browser_domains,
                \"urls\": browser_urls,
                \"duration\": browser_duration
            }
        };
        ",
    );

    query
}

/// Escape double quotes so `s` can be embedded in a double-quoted query string literal,
/// e.g. a bucket ID in `query_bucket("...")`.
pub fn escape_doublequote(s: &str) -> String {
    s.replace('\"', "\\\"")
}

/// Trim every line of a query and drop blank lines, e.g. to log or compare generated queries.
pub fn pretty_query(query: &str) -> String {
    query
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Split a query into its `;`-terminated statements, dropping empty ones.
pub fn querystr_to_array(querystr: &str) -> Vec<String> {
    querystr
        .split(';')
        .filter(|statement| !statement.is_empty())
        .map(|statement| format!("{statement};"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_doublequote() {
        assert_eq!(escape_doublequote(r#"a"b"#), r#"a\"b"#);
        assert_eq!(escape_doublequote("plain"), "plain");
    }

    /// A category name or regex containing `"` must not break the generated query: both
    /// aw-query and aw-server-python's query2 reject an unescaped quote in a string literal.
    #[test]
    fn test_canonical_events_with_quotes_in_classes() {
        use aw_datastore::Datastore;
        use aw_models::{Bucket, BucketMetadata, Event, TimeInterval};
        use chrono::{Duration, TimeZone, Utc};
        use serde_json::{json, Map, Value};

        let ds = Datastore::new_in_memory(false);
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 10, 0, 0).unwrap();
        for (id, data) in [
            (
                "aw-watcher-window_h",
                json!({"app": "x", "title": "say \"hi\""}),
            ),
            ("aw-watcher-afk_h", json!({"status": "not-afk"})),
        ] {
            ds.create_bucket(&Bucket {
                bid: None,
                id: id.to_string(),
                _type: "t".to_string(),
                client: "t".to_string(),
                hostname: "h".to_string(),
                created: Some(start),
                data: Map::new(),
                metadata: BucketMetadata::default(),
                events: None,
                last_updated: None,
            })
            .unwrap();
            let data: Map<String, Value> = serde_json::from_value(data).unwrap();
            ds.insert_events(id, &[Event::new(start, Duration::seconds(60), data)])
                .unwrap();
        }

        let params = QueryParams::Desktop(DesktopQueryParams {
            base: QueryParamsBase {
                bid_browsers: vec![],
                classes: vec![(
                    vec!["Quotes \"q\"".to_string()],
                    crate::classes::CategorySpec {
                        spec_type: "regex".to_string(),
                        regex: r#"say "hi""#.to_string(),
                        ignore_case: false,
                        ..CategorySpec::default()
                    },
                )],
                filter_classes: vec![],
                filter_afk: true,
                include_audible: true,
            },
            bid_window: "aw-watcher-window_h".to_string(),
            bid_afk: "aw-watcher-afk_h".to_string(),
            always_active_pattern: None,
        });
        let query = format!("{}\nRETURN = events;", params.canonical_events());
        let ti = TimeInterval::new(start, start + Duration::hours(1));
        let result = aw_query::query(&query, &ti, &ds).expect("query with quotes should run");
        let result = serde_json::to_value(result).unwrap();
        assert_eq!(
            result[0]["data"]["$category"],
            json!(["Quotes \"q\""]),
            "{result}"
        );
    }

    #[test]
    fn test_pretty_query() {
        let query = "\n    events = query_bucket(\"x\");  \n\n\t RETURN = events;\n   \n";
        assert_eq!(
            pretty_query(query),
            "events = query_bucket(\"x\");\nRETURN = events;"
        );
        assert_eq!(pretty_query("  \n \n"), "");
    }

    #[test]
    fn test_querystr_to_array() {
        assert_eq!(
            querystr_to_array("a = 1; b = 2;RETURN = a;"),
            vec!["a = 1;", " b = 2;", "RETURN = a;"]
        );
        assert!(querystr_to_array("").is_empty());
    }

    #[test]
    fn test_desktop_query_generation() {
        let params = DesktopQueryParams {
            base: QueryParamsBase {
                bid_browsers: vec![],
                classes: vec![],
                filter_classes: vec![],
                filter_afk: true,
                include_audible: true,
            },
            bid_window: "aw-watcher-window_".to_string(),
            bid_afk: "aw-watcher-afk_".to_string(),
            always_active_pattern: None,
        };

        let query = full_desktop_query(&params);
        assert!(!query.is_empty());
        assert!(query.contains("events = flood"));
    }

    #[test]
    fn test_classes_serialization() {
        let classes = vec![
            (
                vec!["Work".to_string()],
                crate::classes::CategorySpec {
                    spec_type: "regex".to_string(),
                    regex: "Google Docs".to_string(),
                    ignore_case: false,
                    ..CategorySpec::default()
                },
            ),
            (
                vec!["Work".to_string(), "Programming".to_string()],
                crate::classes::CategorySpec {
                    spec_type: "regex".to_string(),
                    regex: "GitHub|vim".to_string(),
                    ignore_case: true,
                    ..CategorySpec::default()
                },
            ),
        ];

        let serialized = serialize_classes(&classes);

        // Should contain the category names and rules in the correct format
        assert!(serialized.contains("Work"));
        assert!(serialized.contains("Programming"));
        assert!(serialized.contains("Google Docs"));
        assert!(serialized.contains("GitHub|vim"));
        assert!(serialized.contains("\"type\": \"regex\""));
        assert!(serialized.contains("\"ignore_case\": false"));
        assert!(serialized.contains("\"ignore_case\": true"));
    }

    #[test]
    fn test_classes_serialization_with_fields() {
        // A pattern per field, and no regex of its own.
        let classes = crate::classes::classes_from_settings_json(&serde_json::json!([{
            "name": ["Remote"],
            "rule": {"type": "regex", "fields": {"app": "mstsc\\.exe", "title": "say \"hi\""}}
        }]));
        assert_eq!(
            serialize_classes(&classes),
            r#"[[["Remote"], {"type": "regex", "regex": "", "fields": {"app": "mstsc\.exe", "title": "say \"hi\""}, "ignore_case": false}]]"#
        );
    }

    #[test]
    fn test_android_category_rules_from_settings() {
        use aw_datastore::Datastore;
        use aw_models::{Bucket, Event, TimeInterval};
        use serde_json::json;

        let ds = Datastore::new_in_memory(false);
        ds.create_bucket(
            &serde_json::from_value::<Bucket>(json!({
                "id": "android", "type": "t", "client": "t", "hostname": "h"
            }))
            .unwrap(),
        )
        .unwrap();
        let events: Vec<Event> = serde_json::from_value(json!([
            {"timestamp": "2026-01-01T10:00:00Z", "duration": 60,
             "data": {"app": "Google Maps", "package": "com.google.android.apps.maps"}},
            {"timestamp": "2026-01-01T10:01:00Z", "duration": 60,
             "data": {"app": "YouTube"}},
            {"timestamp": "2026-01-01T10:02:00Z", "duration": 60,
             "data": {"app": "Vimeo"}}
        ]))
        .unwrap();
        ds.insert_events("android", &events).unwrap();

        let classes = crate::classes::classes_from_settings_json(&json!([
            {"name": ["Search"], "rule": {"type": "regex", "regex": "google", "select_keys": ["app"]}},
            {"name": ["Media", "Video"], "rule": {"type": "regex", "regex": "YouTube|Vimeo"}},
            {"name": ["Focus"], "rule": {"type": "regex", "regex": "YouTube", "priority": 50, "weight": -1}},
            {"name": ["Editing"], "rule": {"type": "regex", "regex": "Vimeo", "weight": 50, "select_keys": []}}
        ]));
        let params = AndroidQueryParams {
            base: QueryParamsBase {
                bid_browsers: vec![],
                classes,
                filter_classes: vec![],
                filter_afk: false,
                include_audible: false,
            },
            bid_android: "android".to_string(),
        };
        let query = format!(
            "{}\nRETURN = events;",
            build_android_canonical_events(&params)
        );
        let interval =
            TimeInterval::new_from_string("2026-01-01T10:00:00Z/2026-01-01T11:00:00Z").unwrap();
        let result =
            serde_json::to_value(aw_query::query(&query, &interval, &ds).unwrap()).unwrap();
        let events = result.as_array().unwrap();
        assert_eq!(events.len(), 3);
        for (app, category) in [
            ("Google Maps", "Uncategorized"),
            ("YouTube", "Focus"),
            ("Vimeo", "Editing"),
        ] {
            let event = events
                .iter()
                .find(|event| event["data"]["app"] == app)
                .unwrap();
            assert_eq!(event["data"]["$category"], json!([category]), "{app}");
        }
    }

    #[test]
    fn test_canonical_events_with_empty_classes() {
        let params = DesktopQueryParams {
            base: QueryParamsBase {
                bid_browsers: vec![],
                classes: vec![],
                filter_classes: vec![],
                filter_afk: true,
                include_audible: true,
            },
            bid_window: "test-window".to_string(),
            bid_afk: "test-afk".to_string(),
            always_active_pattern: None,
        };

        let query_params = QueryParams::Desktop(params);
        let query = query_params.canonical_events();

        // Should contain basic query structure
        assert!(query.contains("events = flood"));
        assert!(query.contains("test-window"));
    }

    #[test]
    fn test_canonical_events_with_existing_classes() {
        let classes = vec![(
            vec!["Test".to_string()],
            crate::classes::CategorySpec {
                spec_type: "regex".to_string(),
                regex: "test".to_string(),
                ignore_case: false,
                ..CategorySpec::default()
            },
        )];

        let params = DesktopQueryParams {
            base: QueryParamsBase {
                bid_browsers: vec![],
                classes,
                filter_classes: vec![],
                filter_afk: true,
                include_audible: true,
            },
            bid_window: "test-window".to_string(),
            bid_afk: "test-afk".to_string(),
            always_active_pattern: None,
        };

        let query_params = QueryParams::Desktop(params);
        let query = query_params.canonical_events();

        // Should contain categorization
        assert!(query.contains("events = categorize"));
        assert!(query.contains("test"));
    }

    /// Runs the desktop and Android queries over one hour of which the first 10 minutes are
    /// not-afk, and returns the desktop result.
    fn run_queries(base: QueryParamsBase, audible: bool) -> serde_json::Value {
        use aw_datastore::Datastore;
        use aw_models::{Bucket, Event, TimeInterval};
        use serde_json::json;

        let ds = Datastore::new_in_memory(false);
        let insert = |bucket: &str, events: &[(u32, u32, serde_json::Value)]| {
            let b: Bucket = serde_json::from_value(
                json!({"id": bucket, "type": "t", "client": "t", "hostname": "h"}),
            )
            .unwrap();
            ds.create_bucket(&b).unwrap();
            let events: Vec<Event> = events
                .iter()
                .map(|(minute, minutes, data)| {
                    serde_json::from_value(json!({
                        "timestamp": format!("2026-01-01T12:{minute:02}:00Z"),
                        "duration": minutes * 60,
                        "data": data,
                    }))
                    .unwrap()
                })
                .collect();
            ds.insert_events(bucket, &events).unwrap();
        };
        let window = json!({"app": "Google Chrome", "title": "x"});
        insert("window", &[(0, 60, window.clone())]);
        insert("android", &[(0, 60, window)]);
        insert(
            "afk",
            &[
                (0, 10, json!({"status": "not-afk"})),
                (10, 50, json!({"status": "afk"})),
            ],
        );
        let tab = json!({"url": "https://example.com/a", "title": "x", "audible": audible});
        insert("chrome", &[(0, 60, tab)]);
        let ti =
            TimeInterval::new_from_string("2026-01-01T00:00:00Z/2026-01-02T00:00:00Z").unwrap();
        let run = |query: &str| {
            let result = aw_query::query(query, &ti, &ds)
                .unwrap_or_else(|e| panic!("{e:?} in query:\n{query}"));
            serde_json::to_value(result).unwrap()
        };

        let android = build_android_canonical_events(&AndroidQueryParams {
            base: base.clone(),
            bid_android: "android".to_string(),
        });
        // Appended the same way as in aw-server's androidQuery
        run(&format!("{android}\nRETURN = events;"));

        run(&full_desktop_query(&DesktopQueryParams {
            base,
            bid_window: "window".to_string(),
            bid_afk: "afk".to_string(),
            always_active_pattern: None,
        }))
    }

    #[test]
    fn test_queries_run() {
        use serde_json::json;

        let browsers = vec!["chrome".to_string()];
        let work = vec![vec!["Work".to_string()]];
        let defaults = crate::classes::default_classes;
        for (classes, filter_classes, filter_afk, bid_browsers) in [
            (defaults(), vec![], true, vec![]),
            (vec![], vec![], true, vec![]),
            (vec![], vec![], true, browsers.clone()),
            (defaults(), work, true, vec![]),
            (defaults(), vec![], false, vec![]),
            (vec![], vec![], false, browsers),
        ] {
            let filtered = !filter_classes.is_empty();
            let has_browser = !bid_browsers.is_empty();
            let base = QueryParamsBase {
                bid_browsers,
                classes,
                filter_classes,
                filter_afk,
                include_audible: true,
            };
            let case = format!("{base:?}");
            let result = run_queries(base, false);

            let seconds = if filter_afk { 600.0 } else { 3600.0 };
            let window = if filtered { 0.0 } else { seconds };
            let browser = if has_browser { seconds } else { 0.0 };
            assert_eq!(result["window"]["duration"], json!(window), "{case}");
            assert_eq!(result["browser"]["duration"], json!(browser), "{case}");
            let active = &result["window"]["active_events"][0]["duration"];
            assert_eq!(active, &json!(600.0), "{case}");
            if !filtered {
                assert_eq!(
                    result["window"]["cat_events"][0]["data"]["$category"],
                    json!(["Uncategorized"]),
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn test_audible_browser_time_is_active() {
        let base = QueryParamsBase {
            bid_browsers: vec!["chrome".to_string()],
            classes: vec![],
            filter_classes: vec![],
            filter_afk: true,
            include_audible: true,
        };
        let result = run_queries(base, true);
        assert_eq!(result["window"]["duration"], serde_json::json!(3600.0));
        assert_eq!(result["browser"]["duration"], serde_json::json!(3600.0));
    }
}
