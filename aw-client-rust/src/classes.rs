//! Default classes
//!
//! Taken from default classes in aw-webui

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json;

pub type CategoryId = Vec<String>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategorySpec {
    #[serde(rename = "type")]
    pub spec_type: String,
    #[serde(default)]
    pub regex: String,
    #[serde(default)]
    pub ignore_case: bool,
    /// One pattern per event data key, all of which have to match. `regex`
    /// is then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassSetting {
    #[serde(default)]
    pub id: Option<i32>,
    pub name: Vec<String>,
    pub rule: CategorySpec,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

/// Parse categorization classes from a settings JSON value.
///
/// Accepts the payload the webui writes to `settings.classes`: a JSON array of
/// `{name, rule, ...}` objects. `id` is optional (the webui assigns it in
/// memory). `null` or unparseable JSON fall back to [`default_classes`]. For a
/// single damaged category, see [`class_settings_from_json`].
///
/// An empty array is a deliberate "no categories" save and yields no classes,
/// matching the webui (`classesLookUnconfigured([])` is false there). Mapping
/// it to the defaults made Android and the CLI categorize with install
/// defaults a user had removed.
///
/// A JSON *string* is treated as double-encoded payload (the localStorage →
/// server settings migration bug, ActivityWatch/activitywatch#1067) and decoded
/// once more before parsing.
pub fn classes_from_settings_json(value: &serde_json::Value) -> Vec<(CategoryId, CategorySpec)> {
    match class_settings_from_json(value) {
        Some(classes) => classes.into_iter().map(|c| (c.name, c.rule)).collect(),
        None => default_classes(),
    }
}

/// Like [`classes_from_settings_json`], with each category's `id` and `data`.
/// `None` means that no categories were saved, so the defaults apply.
///
/// Each category is read on its own: one that cannot be read is left out, and
/// does not replace all the others with the defaults.
pub fn class_settings_from_json(value: &serde_json::Value) -> Option<Vec<ClassSetting>> {
    match decode_maybe_double_encoded(value) {
        serde_json::Value::Null => None,
        serde_json::Value::Array(classes) => {
            Some(classes.into_iter().filter_map(read_category).collect())
        }
        _ => {
            log::warn!("settings.classes is not a list, using defaults");
            None
        }
    }
}

/// Read one category. Repairs what earlier category editors saved
/// (ActivityWatch/activitywatch#1355), the way aw-webui does in
/// `repairCategorySettings`: `null` in names, and rules without a type.
fn read_category(mut category: serde_json::Value) -> Option<ClassSetting> {
    let has_regex = category["rule"]["regex"]
        .as_str()
        .is_some_and(|regex| !regex.is_empty());

    if let Some(name) = category.get_mut("name").and_then(|n| n.as_array_mut()) {
        let unnamed = name.last().is_some_and(|part| part.is_null());
        if unnamed && !has_regex {
            return None;
        }
        name.retain(|part| !part.is_null());
        if unnamed {
            name.push("Unnamed".into());
        }
    }
    if let Some(rule) = category.get_mut("rule").and_then(|r| r.as_object_mut()) {
        if !rule.contains_key("type") && has_regex {
            rule.insert("type".to_string(), "regex".into());
        }
        rule.retain(|_, value| !value.is_null());
        rule.entry("type").or_insert_with(|| "none".into());
    }

    serde_json::from_value(category)
        .map_err(|e| log::warn!("Ignoring a category that cannot be read: {e}"))
        .ok()
}

/// Parse `settings.classes` from the raw datastore/HTTP body string.
pub fn classes_from_settings_str(raw: &str) -> Vec<(CategoryId, CategorySpec)> {
    match serde_json::from_str::<serde_json::Value>(raw.trim()) {
        Ok(v) => classes_from_settings_json(&v),
        Err(e) => {
            log::warn!(
                "settings.classes is not valid JSON, using defaults: {:?}",
                e
            );
            default_classes()
        }
    }
}

fn decode_maybe_double_encoded(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| value.clone()),
        _ => value.clone(),
    }
}

/// Returns the default categorization classes
pub fn default_classes() -> Vec<(CategoryId, CategorySpec)> {
    vec![
        (
            vec!["Work".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Google Docs|libreoffice|ReText".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Work".to_string(), "Programming".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "GitHub|Stack Overflow|BitBucket|Gitlab|vim|Spyder|kate|Ghidra|Scite"
                    .to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec![
                "Work".to_string(),
                "Programming".to_string(),
                "ActivityWatch".to_string(),
            ],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "ActivityWatch|aw-".to_string(),
                ignore_case: true,
                fields: None,
            },
        ),
        (
            vec!["Work".to_string(), "Image".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Gimp|Inkscape".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Work".to_string(), "Video".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Kdenlive".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Work".to_string(), "Audio".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Audacity".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Work".to_string(), "3D".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Blender".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Media".to_string(), "Games".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Minecraft|RimWorld".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Media".to_string(), "Video".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "YouTube|Plex|VLC".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Media".to_string(), "Social Media".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "reddit|Facebook|Twitter|Instagram|devRant".to_string(),
                ignore_case: true,
                fields: None,
            },
        ),
        (
            vec!["Media".to_string(), "Music".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Spotify|Deezer".to_string(),
                ignore_case: true,
                fields: None,
            },
        ),
        (
            vec!["Comms".to_string(), "IM".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Messenger|Telegram|Signal|WhatsApp|Rambox|Slack|Riot|Discord|Nheko"
                    .to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
        (
            vec!["Comms".to_string(), "Email".to_string()],
            CategorySpec {
                spec_type: "regex".to_string(),
                regex: "Gmail|Thunderbird|mutt|alpine".to_string(),
                ignore_case: false,
                fields: None,
            },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn work_regex(classes: &[(CategoryId, CategorySpec)]) -> Option<&str> {
        classes
            .iter()
            .find(|(name, _)| name == &vec!["Work".to_string()])
            .map(|(_, spec)| spec.regex.as_str())
    }

    #[test]
    fn custom_classes_without_id_are_used() {
        let value = json!([
            {
                "name": ["Work"],
                "rule": {"type": "regex", "regex": "Slack|Notion", "ignore_case": true}
            },
            {
                "name": ["Uncategorized", "Games"],
                "rule": {"type": "regex", "regex": "Steam"}
            }
        ]);
        let classes = classes_from_settings_json(&value);
        assert_eq!(classes.len(), 2);
        assert_eq!(work_regex(&classes), Some("Slack|Notion"));
        assert!(classes[0].1.ignore_case);
        assert_eq!(
            classes[1].0,
            vec!["Uncategorized".to_string(), "Games".to_string()]
        );
        assert_eq!(classes[1].1.regex, "Steam");
    }

    #[test]
    fn null_falls_back_to_defaults() {
        let defaults = default_classes();
        assert_eq!(
            work_regex(&classes_from_settings_json(&json!(null))),
            work_regex(&defaults)
        );
        assert_eq!(
            work_regex(&classes_from_settings_str("null")),
            work_regex(&defaults)
        );
    }

    #[test]
    fn empty_array_is_an_explicit_empty_tree() {
        // The webui saves `[]` when the user deletes every category; it must not
        // come back as the install defaults.
        assert!(classes_from_settings_json(&json!([])).is_empty());
        assert!(classes_from_settings_str("[]").is_empty());
        // Double-encoded empty list (ActivityWatch/activitywatch#1067 shape).
        assert!(classes_from_settings_json(&json!("[]")).is_empty());
    }

    #[test]
    fn invalid_json_falls_back_to_defaults() {
        let defaults = default_classes();
        assert_eq!(
            work_regex(&classes_from_settings_str("not-json")),
            work_regex(&defaults)
        );
        assert_eq!(
            work_regex(&classes_from_settings_json(&json!({"name": "Work"}))),
            work_regex(&defaults)
        );
    }

    #[test]
    fn a_damaged_category_keeps_the_others() {
        let value = json!([
            {"id": 0, "name": ["Deep Work"], "rule": {"type": "regex", "regex": "Editor"}},
            {"name": ["Null type"], "rule": {"type": null}},
            {"name": ["No type"], "rule": {}},
            {"name": ["Untyped"], "rule": {"regex": "x", "ignore_case": null}},
            {"name": [null, "Programming"], "rule": {"type": "regex", "regex": "vim"}},
            {"name": ["Work", null], "rule": {"type": "regex", "regex": "y"}},
            {"name": [null], "rule": {"type": "none"}},
            {"name": "not a list", "rule": {"type": "none"}},
            {"name": ["No rule"]},
            null,
        ]);
        let read: Vec<_> = classes_from_settings_json(&value)
            .into_iter()
            .map(|(name, rule)| (name.join(" > "), rule.spec_type))
            .collect();
        let expected = [
            ("Deep Work", "regex"),
            ("Null type", "none"),
            ("No type", "none"),
            ("Untyped", "regex"),
            ("Programming", "regex"),
            ("Work > Unnamed", "regex"),
        ]
        .map(|(name, rule)| (name.to_string(), rule.to_string()));
        assert_eq!(read, expected);
    }

    #[test]
    fn double_encoded_string_is_decoded() {
        // ActivityWatch/activitywatch#1067: classes stored as a JSON string of JSON.
        let inner = json!([
            {"name": ["Work"], "rule": {"type": "regex", "regex": "CustomApp"}}
        ]);
        let wrapped = serde_json::Value::String(inner.to_string());
        let classes = classes_from_settings_json(&wrapped);
        assert_eq!(work_regex(&classes), Some("CustomApp"));
    }

    #[test]
    fn webui_shaped_payload_with_id_and_data_parses() {
        let value = json!([
            {
                "id": 0,
                "name": ["Media", "Video"],
                "rule": {"type": "regex", "regex": "YouTube|Plex", "ignore_case": false},
                "data": {"color": "#F33", "score": 0}
            }
        ]);
        let classes = classes_from_settings_json(&value);
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].0, vec!["Media".to_string(), "Video".to_string()]);
        assert_eq!(classes[0].1.regex, "YouTube|Plex");
    }
}
