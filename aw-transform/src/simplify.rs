use std::sync::LazyLock;

use aw_models::Event;
use fancy_regex::Regex;
use serde_json::Value;

static COUNT_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\([0-9]+\)\s*").unwrap());
static FPS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"FPS:\s+[0-9.]+").unwrap());
static UNSAVED_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(●|\*)\s*").unwrap());

/// Removes the parts of a text that change while it is about the same thing, so that such events
/// can be merged: `(2) Facebook` and `Facebook`, or `● main.py - Code` and `main.py - Code`.
///
/// This is a port of aw-core's `simplify_string()` and must stay in sync with it:
///     https://github.com/ActivityWatch/aw-core/blob/master/aw_transform/simplify.py
///
/// Events without the key, or whose value isn't text, are left as they are.
pub fn simplify_string(mut events: Vec<Event>, key: &str) -> Vec<Event> {
    for event in &mut events {
        // The title of a window, and not e.g. that of a browser tab
        let is_window_title = key == "title" && event.data.contains_key("app");
        let Some(Value::String(text)) = event.data.get_mut(key) else {
            continue;
        };
        // (2) Facebook -> Facebook
        let mut simplified = COUNT_PREFIX.replace(text, "").into_owned();
        if is_window_title {
            // Cemu - FPS: 59.2 - Zelda -> Cemu - FPS: ... - Zelda
            simplified = FPS.replace_all(&simplified, "FPS: ...").into_owned();
            // Unsaved files in VSCode (●), gedit (*) and others
            simplified = UNSAVED_PREFIX.replace(&simplified, "").into_owned();
        }
        *text = simplified;
    }
    events
}

#[cfg(test)]
mod tests {
    use super::simplify_string;
    use aw_models::Event;
    use chrono::{Duration, Utc};
    use serde_json::{json, Value};

    fn simplify(data: Value, key: &str) -> Value {
        let data = data.as_object().unwrap().clone();
        let event = Event::new(Utc::now(), Duration::seconds(1), data);
        Value::Object(simplify_string(vec![event], key).remove(0).data)
    }

    #[test]
    fn test_simplify_string() {
        for (title, expected) in [
            ("(99) Facebook", "Facebook"),
            ("Cemu - FPS: 133.7 - BotW", "Cemu - FPS: ... - BotW"),
            (
                "● report.md - Visual Studio Code",
                "report.md - Visual Studio Code",
            ),
            ("*test.md - gedit", "test.md - gedit"),
            ("Chapter (2) * notes", "Chapter (2) * notes"),
            ("", ""),
        ] {
            assert_eq!(
                simplify(json!({"app": "a", "title": title}), "title"),
                json!({"app": "a", "title": expected})
            );
        }
    }

    #[test]
    fn test_only_window_titles_lose_more_than_the_count() {
        // No app, so not a window
        let tab = json!({"title": "* FPS: 60"});
        assert_eq!(simplify(tab.clone(), "title"), tab);
        // Another key
        assert_eq!(
            simplify(json!({"app": "a", "label": "(1) * b"}), "label"),
            json!({"app": "a", "label": "* b"})
        );
    }

    #[test]
    fn test_other_values_are_left_as_they_are() {
        for data in [
            json!({"app": "a"}),
            json!({"app": "a", "title": null}),
            json!({"app": "a", "title": 5}),
            json!({"app": "a", "title": ["(2) a"]}),
        ] {
            assert_eq!(simplify(data.clone(), "title"), data);
        }
    }
}
