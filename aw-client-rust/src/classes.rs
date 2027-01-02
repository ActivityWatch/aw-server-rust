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
/// memory). `null`, missing fields, or unparseable JSON fall back to
/// [`default_classes`].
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
    let value = decode_maybe_double_encoded(value);
    match value {
        serde_json::Value::Null => default_classes(),
        other => match serde_json::from_value::<Vec<ClassSetting>>(other) {
            Ok(classes) => classes.into_iter().map(|c| (c.name, c.rule)).collect(),
            Err(e) => {
                log::warn!("Failed to parse settings.classes, using defaults: {:?}", e);
                default_classes()
            }
        },
    }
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

/// The rules of `defaultCategories` in aw-webui (`src/util/classes.ts`), in the
/// same order: category path, pattern, and whether case is ignored. Categories
/// without a rule (`Media`, `Comms`) are left out, they never match an event.
///
/// Keep in sync with aw-webui; `default_classes_match_the_webui` checks it.
const DEFAULT_RULES: &[(&[&str], &str, bool)] = &[
    (
        &["Work"],
        r"Google Docs|Google Sheets|libreoffice|ReText|TextEdit|^Pages$|Obsidian|Microsoft Word|WINWORD|Microsoft Excel|EXCEL\.EXE|PowerPoint|POWERPNT|Adobe Acrobat|^Acrobat( Reader|\.exe)?$|AcroRd|Zotero|^Notion(\.exe)?$",
        false,
    ),
    (
        &["Work", "Programming"],
        r"GitHub|Stack Overflow|BitBucket|Gitlab|vim(rc|diff|tutor)?\b|Spyder|^kate$|Ghidra|Scite|iTerm|Visual Studio Code|^(Windows)?Terminal(\.exe)?$|^kitty$|Alacritty|alacritty|WezTerm|wezterm|JetBrains|jetbrains|PyCharm|pycharm|IntelliJ|^idea(64)?\.exe$|WebStorm|webstorm|DBeaver|dbeaver|^[Pp]ostman(\.exe)?$",
        false,
    ),
    (
        &["Work", "Programming", "ActivityWatch"],
        r"ActivityWatch|\baw-",
        true,
    ),
    (
        &["Work", "Image"],
        r"GIMP|Inkscape|^Figma(\.exe)?$|– Figma|^(Adobe )?(Photoshop|Illustrator)( \d+|\.exe)?$",
        false,
    ),
    (&["Work", "Video"], "Kdenlive", false),
    (&["Work", "Audio"], "Audacity", false),
    (&["Work", "3D"], "Blender", false),
    (&["Media", "Games"], "Minecraft|RimWorld", false),
    (&["Media", "Video"], "YouTube|Plex|VLC|Netflix", false),
    (
        &["Media", "Social Media"],
        "reddit|Facebook|Twitter|Instagram|devRant|LinkedIn|Hacker News",
        true,
    ),
    (&["Media", "Music"], "Spotify|Deezer|Amazon Music", true),
    (
        &["Comms", "IM"],
        r"Messenger|Telegram|Signal|WhatsApp|Rambox|Slack|Riot|Element|Discord|Nheko|NeoChat|Mattermost|^Texts$|^(Zoom|zoom\.us|Zoom\.exe|zoom)$|Zoom Workplace|Microsoft Teams",
        false,
    ),
    (
        &["Comms", "Email"],
        "Gmail|Thunderbird|mutt|alpine|Superhuman",
        false,
    ),
];

/// Returns the default categorization classes
pub fn default_classes() -> Vec<(CategoryId, CategorySpec)> {
    DEFAULT_RULES
        .iter()
        .map(|(name, regex, ignore_case)| {
            (
                name.iter().map(|s| s.to_string()).collect(),
                CategorySpec {
                    spec_type: "regex".to_string(),
                    regex: regex.to_string(),
                    ignore_case: *ignore_case,
                    fields: None,
                },
            )
        })
        .collect()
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

    /// The single-quoted strings in `source`, with `\\\\` read as one backslash.
    fn js_strings(source: &str) -> Vec<String> {
        source
            .split('\'')
            .skip(1)
            .step_by(2)
            .map(|s| s.replace("\\\\", "\\"))
            .collect()
    }

    #[test]
    fn default_classes_match_the_webui() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../aw-webui/src/util/classes.ts"
        );
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source.replace("\r\n", "\n"),
            Err(e) if std::env::var_os("CI").is_none() => {
                eprintln!("skipped, the aw-webui submodule is not checked out: {e}");
                return;
            }
            Err(e) => panic!("{path}: {e}"),
        };
        let list = source
            .split_once("defaultCategories: Category[] = [")
            .and_then(|(_, rest)| rest.split_once("\n];"))
            .expect("defaultCategories not found")
            .0;

        let webui: Vec<(CategoryId, String, bool)> = list
            .split("name: [")
            .skip(1)
            .filter_map(|category| {
                let (name, rest) = category.split_once(']').unwrap();
                let (_, pattern) = rest.split_once("regex:")?;
                Some((
                    js_strings(name),
                    js_strings(pattern).swap_remove(0),
                    rest.contains("ignore_case: true"),
                ))
            })
            .collect();
        let ours: Vec<(CategoryId, String, bool)> = default_classes()
            .into_iter()
            .map(|(name, spec)| (name, spec.regex, spec.ignore_case))
            .collect();
        assert_eq!(ours, webui, "update DEFAULT_RULES from {path}");
    }
}
