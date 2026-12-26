use std::collections::HashMap;

use aw_models::Event;
use serde_json::value::Value;
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SplitUrlParts {
    protocol: String,
    domain: String,
    path: String,
    params: String,
}

fn has_explicit_scheme_prefix(uri_str: &str) -> bool {
    let bytes = uri_str.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' {
            return bytes.get(i + 1..i + 3) == Some(b"//");
        }
        if !(b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.') {
            return false;
        }
    }
    false
}

fn parse_url_parts(uri_str: &str) -> Option<SplitUrlParts> {
    // Fast path for URLs that already have an explicit `scheme://` prefix
    // (http://, https://, file://, etc.): they are never schemeless, so we
    // avoid string normalization and a redundant `Url::parse("http://...")`.
    let (schemeless, uri) = if has_explicit_scheme_prefix(uri_str) {
        (false, Url::parse(uri_str).ok()?)
    } else {
        // Android browser toolbars omit http(s). Parse an authority only when it
        // looks like a host, not a relative path or an opaque URI such as about:blank.
        // A dotted host with a numeric port also parses as a scheme, so check it first.
        let normalized = uri_str
            .trim_matches(|c: char| c <= ' ')
            .replace(['\t', '\n', '\r'], "");
        let authority = normalized
            .strip_prefix("//")
            .unwrap_or(&normalized)
            .split(['/', '\\', '?', '#'])
            .next()
            .unwrap_or("");
        let (host, port) = if authority.starts_with('[') {
            authority
                .find(']')
                .map(|end| authority.split_at(end + 1))
                .unwrap_or(("", ""))
        } else {
            authority
                .find(':')
                .map(|index| authority.split_at(index))
                .unwrap_or((authority, ""))
        };
        let valid_port = port.is_empty()
            || port
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
        let candidate = Url::parse(&format!(
            "http://{}",
            normalized.strip_prefix("//").unwrap_or(&normalized)
        ));
        let dotted_host = host.contains('.')
            && candidate
                .as_ref()
                .ok()
                .and_then(Url::host_str)
                .is_some_and(|host| {
                    host.contains('.')
                        && host
                            .strip_suffix('.')
                            .unwrap_or(host)
                            .split('.')
                            .all(|label| {
                                !label.is_empty()
                                    && label.len() <= 63
                                    && label.starts_with(|c: char| c.is_ascii_alphanumeric())
                                    && label.ends_with(|c: char| c.is_ascii_alphanumeric())
                                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                            })
                });
        let schemeless = valid_port
            && !authority.contains('@')
            && !authority.chars().any(char::is_whitespace)
            && (dotted_host || host.starts_with('['));
        let parsed = if schemeless {
            candidate
        } else {
            Url::parse(uri_str)
        };
        (schemeless, parsed.ok()?)
    };

    // The synthetic scheme is a parser aid, not evidence about the original URL.
    let protocol = if schemeless { "" } else { uri.scheme() }.to_string();
    // Domain: for URLs without a host (e.g. file://, about:), fall back to the
    // scheme so they don't all cluster as an empty string in "Top Browser Domains".
    let domain = match uri.host_str() {
        Some(domain) => domain.trim_start_matches("www.").to_string(),
        None => uri.scheme().to_string(),
    };
    let path = uri.path().to_string();
    let params = uri.query().unwrap_or("").to_string();

    Some(SplitUrlParts {
        protocol,
        domain,
        path,
        params,
    })
}

fn apply_url_parts(event: &mut Event, parts: &SplitUrlParts) {
    event.data.insert(
        "$protocol".to_string(),
        Value::String(parts.protocol.clone()),
    );
    event
        .data
        .insert("$domain".to_string(), Value::String(parts.domain.clone()));
    event
        .data
        .insert("$path".to_string(), Value::String(parts.path.clone()));
    event
        .data
        .insert("$params".to_string(), Value::String(parts.params.clone()));
}

/// Adds $protocol, $domain, $path and $params keys for events with an "url" key
///
/// But it only adds the generated field if it exists, for example if a url does not have a path
/// the path value will not be set at all.
///
/// # Example
/// ```ignore
/// input:  {
///           "data": {
///             "url": "http://google.com/test"
///           }
///         }
/// output: {
///           "data": {
///             "$domain": "google.com",
///             "$path": "/test",
///             "$protocol": "http"
///           }
///         }
/// ```
pub fn split_url_event(event: &mut Event) {
    let parts = match event.data.get("url") {
        Some(Value::String(s)) => parse_url_parts(s),
        _ => return,
    };
    if let Some(parts) = parts {
        apply_url_parts(event, &parts);
    }

    // TODO: aw-server-python also has options and identifier
}

/// Splits URLs across a slice of events, caching parsed URL components per unique URL string.
pub fn split_url_events(events: &mut [Event]) {
    let mut cache: HashMap<String, Option<SplitUrlParts>> = HashMap::new();
    for event in events {
        let url = match event.data.get("url") {
            Some(Value::String(s)) => s,
            _ => continue,
        };
        if !cache.contains_key(url.as_str()) {
            let parsed = parse_url_parts(url);
            cache.insert(url.clone(), parsed);
        }
        // Borrow the cached parts; the borrow of `event` ends with the last use of `url`.
        if let Some(parts) = &cache[url.as_str()] {
            apply_url_parts(event, parts);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use chrono::DateTime;
    use chrono::Duration;
    use serde_json::json;

    use aw_models::Event;

    use super::{split_url_event, split_url_events};

    #[test]
    fn test_split_url_events() {
        let mut e1 = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"url": "http://www.google.com/path?query=1"},
        };
        split_url_event(&mut e1);
        assert_eq!(
            e1.data,
            json_map! {
                "url": json!("http://www.google.com/path?query=1"),
                "$protocol": json!("http"),
                "$domain": json!("google.com"),
                "$path": json!("/path"),
                "$params": json!("query=1")
            }
        );
    }

    #[test]
    fn test_split_url_file_scheme() {
        let mut e = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"url": "file:///home/user/document.pdf"},
        };
        split_url_event(&mut e);
        assert_eq!(e.data.get("$protocol"), Some(&json!("file")));
        assert_eq!(e.data.get("$domain"), Some(&json!("file")));
        assert_eq!(e.data.get("$path"), Some(&json!("/home/user/document.pdf")));
    }

    #[test]
    fn test_split_schemeless_android_urls() {
        for (input, domain, path, params) in [
            (
                "www.example.com/path?query=1#fragment",
                "example.com",
                "/path",
                "query=1",
            ),
            ("example.com", "example.com", "/", ""),
            ("example.com:8080/path", "example.com", "/path", ""),
            ("//www.example.com/path", "example.com", "/path", ""),
            ("WWW.Example.COM/a/../b", "example.com", "/b", ""),
            ("example.com.", "example.com.", "/", ""),
            (" example.com/path ", "example.com", "/path", ""),
            ("exa\tmple.com/path", "example.com", "/path", ""),
            ("[2001:db8::1]:8080/path", "[2001:db8::1]", "/path", ""),
        ] {
            let mut e = Event {
                id: None,
                timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
                duration: Duration::seconds(1),
                data: json_map! {"url": input},
            };
            split_url_event(&mut e);
            assert_eq!(e.data.get("$domain"), Some(&json!(domain)), "{input}");
            assert_eq!(e.data.get("$protocol"), Some(&json!("")), "{input}");
            assert_eq!(e.data.get("$path"), Some(&json!(path)), "{input}");
            assert_eq!(e.data.get("$params"), Some(&json!(params)), "{input}");
            assert_eq!(e.data.get("url"), Some(&json!(input)));
        }
    }

    #[test]
    fn test_schemeless_does_not_reinterpret_relative_or_opaque_urls() {
        for input in [
            "/relative/path",
            "",
            "not a hostname",
            "folder/file.txt",
            "foo..bar/path",
            "example.com../path",
            "foo!.bar/path",
        ] {
            let mut e = Event {
                id: None,
                timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
                duration: Duration::seconds(1),
                data: json_map! {"url": input},
            };
            split_url_event(&mut e);
            assert!(!e.data.contains_key("$domain"), "{input}");
        }
        for input in [
            "about:blank",
            "mailto:user@example.com",
            "custom:foo.bar",
            "com.example://host/path",
        ] {
            let mut e = Event {
                id: None,
                timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
                duration: Duration::seconds(1),
                data: json_map! {"url": input},
            };
            split_url_event(&mut e);
            assert_eq!(
                e.data.get("$domain"),
                Some(&json!(if input == "com.example://host/path" {
                    "host"
                } else {
                    input.split(':').next().unwrap()
                }))
            );
        }
    }

    #[test]
    fn test_split_url_about_scheme() {
        let mut e = Event {
            id: None,
            timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
            duration: Duration::seconds(1),
            data: json_map! {"url": "about:blank"},
        };
        split_url_event(&mut e);
        assert_eq!(e.data.get("$protocol"), Some(&json!("about")));
        assert_eq!(e.data.get("$domain"), Some(&json!("about")));
    }

    #[test]
    fn test_split_url_events_batch_matches_single() {
        let urls = [
            Some("https://www.example.com/a?x=1"),
            Some("https://www.example.com/a?x=1"),
            Some("example.com:8080/path"),
            Some("example.com:8080/path"),
            Some("not a hostname"),
            Some("not a hostname"),
            Some("about:blank"),
            None,
        ];
        let mut batch: Vec<Event> = urls
            .iter()
            .map(|u| Event {
                id: None,
                timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
                duration: Duration::seconds(1),
                data: match u {
                    Some(url) => json_map! {"url": *url},
                    None => json_map! {"title": "no url"},
                },
            })
            .collect();
        let mut expected = batch.clone();
        for e in &mut expected {
            split_url_event(e);
        }
        split_url_events(&mut batch);
        assert_eq!(batch, expected);
    }

    /// `scheme://` input skips the schemeless check, so pin the cases where the
    /// scheme itself looks like a host or the URL does not parse.
    #[test]
    fn explicit_scheme_is_never_treated_as_a_host() {
        for (url, expected) in [
            (
                "HTTPS://www.Example.com/a?b",
                Some(("https", "example.com", "/a", "b")),
            ),
            (
                "example.com://path/x",
                Some(("example.com", "path", "/x", "")),
            ),
            ("localhost://8080", Some(("localhost", "8080", "", ""))),
            (
                "moz-extension://abc/p.html",
                Some(("moz-extension", "abc", "/p.html", "")),
            ),
            (
                "file:///tmp/a.txt",
                Some(("file", "file", "/tmp/a.txt", "")),
            ),
            ("http://", None),
            ("https://[bad/", None),
        ] {
            let mut e = Event {
                id: None,
                timestamp: DateTime::from_str("2000-01-01T00:00:01Z").unwrap(),
                duration: Duration::seconds(1),
                data: json_map! {"url": url},
            };
            split_url_event(&mut e);
            let get = |k: &str| e.data.get(k).and_then(|v| v.as_str());
            let got = get("$protocol").map(|protocol| {
                (
                    protocol,
                    get("$domain").unwrap(),
                    get("$path").unwrap(),
                    get("$params").unwrap(),
                )
            });
            assert_eq!(got, expected, "{url}");
        }
    }
}
