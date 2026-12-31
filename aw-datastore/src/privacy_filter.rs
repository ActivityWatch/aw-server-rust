use std::borrow::Cow;
use std::ops::Range;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::map::Map;
use serde_json::Value;

use aw_models::Event;
use aw_transform::{as_typed, char_as_typed, composed, decomposed};

/// Action to take when a rule matches an event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyFilterAction {
    /// Drop the entire event from storage
    Drop,
    /// Redact a specific field's value with a replacement
    Redact,
}

/// Compile a rule's pattern. `.` also matches a line break: a rule such as
/// `^Private .*$` is written for the whole title, and a title that contains a
/// line break (browser tabs, chat programs, editors) must not slip past it.
/// `^` and `$` still anchor the whole title, and `(?-s:...)` in a pattern still
/// switches it off, the same in both servers.
fn compile_pattern(pattern: &str) -> Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(pattern)
        .dot_matches_new_line(true)
        .build()
}

/// A single privacy filter rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivacyFilterRule {
    /// If true, this rule is active
    pub enabled: bool,
    /// Only apply to buckets whose ID starts with this prefix (e.g. "aw-watcher-window")
    pub bucket_prefix: Option<String>,
    /// Dotted path to the event data field to check (e.g. "title")
    pub field: Option<String>,
    /// Regex pattern to match against the field value
    pub pattern: String,
    /// What to do when matched
    pub action: PrivacyFilterAction,
    /// Replacement text for the redact action.
    ///
    /// Capture substitution (`$1`, `$2`, `$name`) is opt-in: it runs only
    /// when `pattern` has capturing groups *and* this string contains a
    /// capture template whose referenced groups participate in the match.
    /// `$0` and unmatched alternation groups stay whole-field. Static
    /// replacements always replace the entire field — so stored rules like
    /// `(token)` + `REDACTED` do not leak unmatched text.
    pub replacement: Option<String>,
    /// Pre-compiled regex, populated lazily on first match. Not serialized.
    #[serde(skip)]
    regex_cache: OnceLock<Option<regex::Regex>>,
}

impl PartialEq for PrivacyFilterRule {
    fn eq(&self, other: &Self) -> bool {
        self.enabled == other.enabled
            && self.bucket_prefix == other.bucket_prefix
            && self.field == other.field
            && self.pattern == other.pattern
            && self.action == other.action
            && self.replacement == other.replacement
    }
}

impl PrivacyFilterRule {
    /// Check if this rule matches a given event in a given bucket.
    pub fn matches(&self, bucket_id: &str, event: &Event) -> bool {
        if !self.enabled {
            return false;
        }

        // Check bucket prefix if specified
        if let Some(ref prefix) = self.bucket_prefix {
            if !bucket_id.starts_with(prefix) {
                return false;
            }
        }

        // Check field pattern if specified
        if let Some(ref field_path) = self.field {
            let field_value = resolve_field(&event.data, field_path);
            match field_value {
                Some(Value::String(s)) => self
                    .regex()
                    .is_some_and(|re| forms(re, s).any(|form| re.is_match(&form))),
                Some(_) | None => false,
            }
        } else {
            true
        }
    }

    /// Redact `source` using this rule's pattern and `replacement`.
    ///
    /// `$1`/`$name` substitution (awatcher-compatible) runs only when the
    /// pattern has capturing groups *and* `replacement` is a capture
    /// template whose every referenced group participates in every match.
    /// `$0` and unmatched alternation/optional groups stay whole-field —
    /// otherwise `replace_all` would leak unmatched sensitive text.
    ///
    /// The value is searched in each of its `forms`. If the rule would leave something
    /// else in one of them than in another, the whole field is replaced, too: what only
    /// one form finds must not stay.
    ///
    /// What is kept stays in the form it came in, because the next rule may find only that.
    fn redact_value(&self, source: &str, replacement: &str) -> String {
        let Some(re) = self.regex() else {
            return replacement.to_owned();
        };
        let mut results = forms(re, source)
            .filter(|form| re.is_match(form))
            .map(|form| redact_form(re, &form, replacement));
        let Some(first) = results.next() else {
            return replacement.to_owned();
        };
        if !results.all(|other| look_the_same(&other, &first)) {
            return replacement.to_owned();
        }
        if first == replacement || re.is_match(source) {
            return first;
        }
        if !accent_forms(re, source).any(|form| re.is_match(&form)) {
            return redact_as_typed(re, source, replacement)
                .filter(|kept| look_the_same(kept, &first))
                .unwrap_or_else(|| replacement.to_owned());
        }
        // Only another form matched, so `first` is in that form
        if decomposed(source) == source {
            decomposed(&first).into_owned()
        } else if composed(source) == source {
            composed(&first).into_owned()
        } else {
            // Both forms in one value: which part came in which is not known here
            replacement.to_owned()
        }
    }

    fn regex(&self) -> Option<&regex::Regex> {
        // Compile the regex once and cache it for subsequent calls.
        self.regex_cache
            .get_or_init(|| compile_pattern(&self.pattern).ok())
            .as_ref()
    }

    /// Apply this rule's action to an event.
    /// Returns None if dropped, Some(event) if kept (possibly redacted).
    pub fn apply<'a>(&self, event: &'a mut Event) -> Option<&'a mut Event> {
        match self.action {
            PrivacyFilterAction::Drop => None,
            PrivacyFilterAction::Redact => {
                if let Some(ref replacement) = self.replacement {
                    if let Some(ref field_path) = self.field {
                        let current = resolve_field(&event.data, field_path)
                            .and_then(|v| v.as_str())
                            .map(str::to_owned);
                        let new_value = match current.as_deref() {
                            Some(source) => self.redact_value(source, replacement),
                            None => replacement.clone(),
                        };
                        set_field(&mut event.data, field_path, Value::String(new_value));
                    }
                }
                Some(event)
            }
        }
    }
}

/// Engine that holds and applies privacy filter rules.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivacyFilterEngine {
    rules: Vec<PrivacyFilterRule>,
}

impl PrivacyFilterEngine {
    pub fn new(rules: Vec<PrivacyFilterRule>) -> Self {
        PrivacyFilterEngine { rules }
    }

    /// Example rules for common sensitive data patterns.
    /// Not applied automatically — use `new()` with these rules to opt in.
    #[allow(dead_code)]
    pub fn with_defaults() -> Self {
        let rules = vec![
            PrivacyFilterRule {
                enabled: true,
                bucket_prefix: Some("aw-watcher-window".to_string()),
                field: Some("title".to_string()),
                pattern: r"(?i)(private browsing|incognito)".to_string(),
                action: PrivacyFilterAction::Drop,
                replacement: None,
                regex_cache: OnceLock::new(),
            },
            PrivacyFilterRule {
                enabled: true,
                bucket_prefix: Some("aw-watcher-window".to_string()),
                field: Some("title".to_string()),
                pattern: r"(?i).*banking.*".to_string(),
                action: PrivacyFilterAction::Redact,
                replacement: Some("REDACTED".to_string()),
                regex_cache: OnceLock::new(),
            },
        ];
        PrivacyFilterEngine { rules }
    }

    /// Parse rules from a JSON string (as stored in settings).
    /// Fails if any rule is invalid.
    pub fn from_json(json_str: &str) -> Result<Self, String> {
        let (engine, errors) = Self::from_json_skipping_invalid(json_str)?;
        if errors.is_empty() {
            Ok(engine)
        } else {
            Err(errors.join("; "))
        }
    }

    /// Like `from_json`, but leaves out invalid rules and returns why each one
    /// was rejected. Fails only if the string is not a JSON array.
    pub fn from_json_skipping_invalid(json_str: &str) -> Result<(Self, Vec<String>), String> {
        let values: Vec<Value> = serde_json::from_str(json_str)
            .map_err(|e| format!("Failed to parse privacy filter rules: {e}"))?;
        let mut rules = Vec::new();
        let mut errors = Vec::new();
        for (number, value) in (1..).zip(values) {
            match parse_rule(value) {
                Ok(rule) => rules.push(rule),
                Err(e) => errors.push(format!("Privacy filter rule {number}: {e}")),
            }
        }
        Ok((PrivacyFilterEngine { rules }, errors))
    }

    /// Serialize rules to JSON string.
    #[allow(dead_code)]
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(&self.rules)
            .map_err(|e| format!("Failed to serialize privacy filter rules: {e}"))
    }

    /// Filter a single event for a given bucket.
    /// Applies all matching rules. Returns None if dropped, Some (possibly redacted) event if kept.
    pub fn filter_event(&self, bucket_id: &str, event: Event) -> Option<Event> {
        // Drop rules see the event as it came in, wherever they stand in the list:
        // a redact rule before them may hide what they look for.
        if self
            .rules
            .iter()
            .any(|r| r.action == PrivacyFilterAction::Drop && r.matches(bucket_id, &event))
        {
            return None;
        }
        let mut event = event;
        for rule in &self.rules {
            if rule.matches(bucket_id, &event) {
                match rule.apply(&mut event) {
                    Some(_) => {}        // Redacted — continue applying other rules
                    None => return None, // Dropped
                }
            }
        }
        Some(event)
    }

    /// Filter a batch of events for a given bucket.
    pub fn filter_events(&self, bucket_id: &str, events: Vec<Event>) -> Vec<Event> {
        events
            .into_iter()
            .filter_map(|e| self.filter_event(bucket_id, e))
            .collect()
    }
}

/// The value in each form a rule is searched in, starting with the value as it came.
///
/// macOS stores "é" in file names, and so in titles, as a letter and a separate mark,
/// while a keyboard types one character. The value as it came is always included: what an
/// existing rule keeps out must stay out.
///
/// Many web pages have U+00A0 for a space, and Edge puts U+200B into its own name. Such a
/// value is searched as somebody would type it, too.
fn forms<'a>(re: &regex::Regex, value: &'a str) -> impl Iterator<Item = Cow<'a, str>> {
    let typed = as_typed(value);
    let typed_forms: Vec<Cow<'a, str>> = typed
        .iter()
        .flat_map(|typed| accent_forms(re, typed))
        .map(|form| Cow::Owned(form.into_owned()))
        .collect();
    accent_forms(re, value).chain(typed_forms)
}

/// Whether two values differ only in how accents are stored, in which spaces they have, or
/// in invisible characters.
fn look_the_same(a: &str, b: &str) -> bool {
    fn normal(text: &str) -> Cow<'_, str> {
        as_typed(text).map_or_else(|| composed(text), Cow::Owned)
    }
    normal(a) == normal(b)
}

/// The value as it came and with its accents stored in the other ways a rule may need.
///
/// The pattern itself is never rewritten: composing "e\u{301}?" would make the "?" apply to
/// the letter, and the ends of a range like [x-y] can move. So a pattern with separate
/// marks, such as one pasted from a file name, needs the value that way, too.
fn accent_forms<'a>(re: &regex::Regex, value: &'a str) -> impl Iterator<Item = Cow<'a, str>> {
    let has_marks = has_separate_marks(re.as_str());
    [
        Some(Cow::Borrowed(value)),
        Some(composed(value)).filter(|form| form != value),
        has_marks
            .then(|| decomposed(value))
            .filter(|form| form != value),
    ]
    .into_iter()
    .flatten()
}

/// Whether a pattern contains an accent as a separate mark, or a Korean letter in parts.
///
/// It doesn't matter what is before the mark: in "[ae]\u{301}" it is a "]", which has no
/// form with an accent. The variation selectors after emoji and enclosing marks such as the
/// keycap are marks, too, but no letter has them as a part.
fn has_separate_marks(pattern: &str) -> bool {
    static MARKS: OnceLock<regex::Regex> = OnceLock::new();
    !pattern.is_ascii()
        && MARKS
            .get_or_init(|| {
                regex::Regex::new(
                    r"[[\p{M}\x{1100}-\x{1112}\x{1161}-\x{1175}\x{11a8}-\x{11c2}]--[\x{fe00}-\x{fe0f}\p{Me}]]",
                )
                .expect("a valid pattern")
            })
            .is_match(pattern)
}

/// `source`, in which `re` matches, with the match or the whole of it replaced.
fn redact_form(re: &regex::Regex, source: &str, replacement: &str) -> String {
    if re.captures_len() > 1 {
        if let Some(refs) = capture_refs_in_template(replacement, re) {
            if referenced_captures_present(re, source, &refs) {
                return re.replace_all(source, replacement).into_owned();
            }
        }
    }
    replacement.to_owned()
}

/// Like [`redact_form`], for a rule that matches `source` only as somebody would type it.
/// What the rule keeps is taken from `source`, so it stays as it came.
///
/// `None` if that is not possible and the whole field has to be replaced.
fn redact_as_typed(re: &regex::Regex, source: &str, replacement: &str) -> Option<String> {
    static REFERENCE: OnceLock<regex::Regex> = OnceLock::new();
    let reference = REFERENCE.get_or_init(|| {
        regex::Regex::new(r"\$(?:\$|\{([^}]*)\}|([0-9A-Za-z_]+))").expect("a valid pattern")
    });
    let refs = capture_refs_in_template(replacement, re)?;

    // The rule matches the typed text with its accents composed, or else as separate marks
    let searched = as_typed(source)?;
    let (form, searched): (fn(&str) -> Cow<'_, str>, _) = if re.is_match(&searched) {
        (composed, searched)
    } else {
        (decomposed, decomposed(&searched).into_owned())
    };
    let (typed, origin) = typed_with_origin(source, form);
    // If the pieces make another text than the whole, the positions are not those of `searched`
    if typed != searched || !referenced_captures_present(re, &typed, &refs) {
        return None;
    }
    let as_it_came = |range: Range<usize>| Some(&source[origin[range.start]?..origin[range.end]?]);

    // Invisible characters at the start are in no range of `typed`. The next rule may name them
    let mut result = source[..origin[0]?].to_owned();
    let mut inside_a_letter = false;
    let mut end = 0;
    for captures in re.captures_iter(&typed) {
        let whole = captures.get(0)?;
        result += as_it_came(end..whole.start())?;
        result += &reference.replace_all(replacement, |r: &regex::Captures| {
            let Some(name) = r.get(1).or(r.get(2)).map(|name| name.as_str()) else {
                return "$".to_owned();
            };
            let group = match name.parse() {
                Ok(index) => captures.get(index),
                Err(_) => captures.name(name),
            };
            let Some(group) = group else {
                return String::new();
            };
            let kept = as_it_came(group.range());
            inside_a_letter |= kept.is_none();
            kept.unwrap_or_default().to_owned()
        });
        end = whole.end();
    }
    result += as_it_came(end..typed.len())?;
    (!inside_a_letter).then_some(result)
}

/// `source` as somebody would type it, in a form of its accents, and for each byte of that
/// where it came from. `None` inside a letter that was put together or taken apart: there
/// `source` can't be cut.
fn typed_with_origin(source: &str, form: fn(&str) -> Cow<'_, str>) -> (String, Vec<Option<usize>>) {
    // Characters that can't be brought into the form one by one, and where they start
    let mut pieces: Vec<(usize, String)> = Vec::new();
    for (position, c) in source.char_indices() {
        let Some(c) = char_as_typed(c) else {
            continue;
        };
        if let Some((_, piece)) = pieces.last_mut() {
            let apart = format!("{}{}", form(piece), form(&c.to_string()));
            piece.push(c);
            if form(piece) != apart {
                continue;
            }
            piece.pop();
        }
        pieces.push((position, c.to_string()));
    }
    let mut typed = String::new();
    let mut origin = Vec::new();
    for (position, piece) in pieces {
        origin.push(Some(position));
        typed += &form(&piece);
        origin.resize(typed.len(), None);
    }
    origin.push(Some(source.len()));
    (typed, origin)
}

/// A `$` reference in a replacement template: `$1` / `${1}` or `$name` / `${name}`.
enum CaptureRef {
    Index(usize),
    Name(String),
}

/// Parse `replacement` as a capture template whose every `$` reference names
/// a group that exists on `re`. `$$` is an escaped dollar.
///
/// Returns `None` (stay whole-field) for dangling refs, empty `${}`, `$0`
/// (whole-match identity), Perl-only `$&`/`$``/`$'`, and mixed malformed
/// templates such as `$1$` / `$1$&`. Those must not opt into `replace_all`:
/// the regex crate expands unknown / empty-named groups to `""`, `$0`
/// substitutes the match unchanged, and a skipped dangling `$` still leaves
/// a valid earlier ref — all leak unmatched field text.
fn capture_refs_in_template(replacement: &str, re: &regex::Regex) -> Option<Vec<CaptureRef>> {
    let n_groups = re.captures_len();
    let named: Vec<&str> = re.capture_names().flatten().collect();
    let bytes = replacement.as_bytes();
    let mut i = 0;
    let mut refs = Vec::new();
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'$') {
            i += 2;
            continue;
        }
        let rest = &replacement[i + 1..];
        // Trailing `$` is not a capture ref. Skipping it after an earlier
        // valid `$1` would still opt into replace_all (`$1$` → leak).
        if rest.is_empty() {
            return None;
        }
        let first = rest.as_bytes()[0];
        if first == b'{' {
            let end = rest[1..].find('}')?;
            let name = &rest[1..1 + end];
            refs.push(resolve_capture_ref(name, n_groups, &named)?);
            i += 2 + end + 1; // ${ name }
            continue;
        }
        // Longest ident, matching the regex crate: `$1a` is name `1a`, not `$1` + `a`.
        if first.is_ascii_alphanumeric() || first == b'_' {
            let rb = rest.as_bytes();
            let mut j = 1;
            while j < rb.len() && (rb[j].is_ascii_alphanumeric() || rb[j] == b'_') {
                j += 1;
            }
            let name = &rest[..j];
            refs.push(resolve_capture_ref(name, n_groups, &named)?);
            i += 1 + j;
            continue;
        }
        // Unsupported `$` form (`$&`, `$'`, `$``, `$ `). Fail closed even
        // when an earlier `$1` was valid — mixed templates must not enable
        // partial replacement.
        return None;
    }
    if refs.is_empty() {
        None
    } else {
        Some(refs)
    }
}

fn resolve_capture_ref(name: &str, n_groups: usize, named: &[&str]) -> Option<CaptureRef> {
    // `${}` is a named ref with an empty name, *not* `$0`. The regex crate
    // expands it to "" (no such group), which would leak unmatched text.
    if name.is_empty() {
        return None;
    }
    if name.bytes().all(|b| b.is_ascii_digit()) {
        let n = name.parse::<usize>().ok()?;
        // Group 0 is the whole match. `$0` / `${0}` would take replace_all
        // and persist the match plus unmatched field text unchanged.
        if n > 0 && n < n_groups {
            return Some(CaptureRef::Index(n));
        }
        return None;
    }
    named
        .contains(&name)
        .then(|| CaptureRef::Name(name.to_owned()))
}

/// True when every referenced group participates in every match.
///
/// Alternation / optional groups exist on the regex but may be `None` for a
/// particular match (`$2` with `(token)|(secret)` matching `token=abc`).
/// `replace_all` expands those to `""` and leaks unmatched field text.
fn referenced_captures_present(re: &regex::Regex, source: &str, refs: &[CaptureRef]) -> bool {
    let mut any = false;
    for caps in re.captures_iter(source) {
        any = true;
        for r in refs {
            let present = match r {
                CaptureRef::Index(n) => caps.get(*n).is_some(),
                CaptureRef::Name(name) => caps.name(name).is_some(),
            };
            if !present {
                return false;
            }
        }
    }
    any
}

/// Resolve a dotted field path (e.g. "title", "data.url") from a serde_json Map.
fn resolve_field<'a>(data: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current: &Map<String, Value> = data;
    for (i, part) in parts.iter().enumerate() {
        let val = current.get(*part)?;
        if i == parts.len() - 1 {
            return Some(val);
        }
        match val {
            Value::Object(map) => current = map,
            _ => return None,
        }
    }
    None
}

/// Set a field value at a dotted path in a serde_json Map.
fn set_field(data: &mut Map<String, Value>, path: &str, value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current: &mut Map<String, Value> = data;
    for (i, part) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            current.insert(part.to_string(), value);
            return;
        }
        current = match current
            .entry(part.to_string())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
        {
            Some(m) => m,
            None => return, // intermediate segment is not an object — skip silently
        };
    }
}

/// Parse and validate a single rule.
fn parse_rule(value: Value) -> Result<PrivacyFilterRule, String> {
    let rule: PrivacyFilterRule = serde_json::from_value(value).map_err(|e| e.to_string())?;
    if rule.action == PrivacyFilterAction::Redact
        && rule.replacement.as_deref().is_none_or(str::is_empty)
    {
        return Err(format!(
            "Redact rule with pattern {:?} is missing `replacement` — add a non-empty replacement string or use action=drop",
            rule.pattern
        ));
    }
    if rule.action == PrivacyFilterAction::Redact && rule.field.is_none() {
        return Err(format!(
            "Redact rule with pattern {:?} is missing `field` — specify which data field to redact (e.g. \"title\")",
            rule.pattern
        ));
    }
    if rule.action == PrivacyFilterAction::Drop && rule.field.is_none() {
        return Err(format!(
            "Drop rule with pattern {:?} is missing `field` — without a field path the pattern is never evaluated and every event in the matching bucket is dropped (specify a dotted field path, e.g. \"title\")",
            rule.pattern
        ));
    }
    if let Err(e) = compile_pattern(&rule.pattern) {
        return Err(format!(
            "Rule with pattern {:?} has an invalid regex: {e}",
            rule.pattern
        ));
    }
    Ok(rule)
}

/// Check that the engine can use every rule in a `privacy_filters` setting.
pub fn validate_privacy_filters(json_str: &str) -> Result<(), String> {
    PrivacyFilterEngine::from_json(json_str).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    fn test_event(title: &str) -> Event {
        Event {
            id: None,
            timestamp: Utc::now(),
            duration: chrono::Duration::seconds(1),
            data: json_map! {"title": json!(title), "app": json!("Firefox")},
        }
    }

    #[test]
    fn test_drop_incognito_window() {
        let engine = PrivacyFilterEngine::with_defaults();
        let event = test_event("Private Browsing - Mozilla Firefox");
        let rule = &engine.rules[0];
        assert!(rule.matches("aw-watcher-window", &event));
    }

    #[test]
    fn test_allow_normal_window() {
        let engine = PrivacyFilterEngine::with_defaults();
        let event = test_event("GitHub - Mozilla Firefox");
        let rule = &engine.rules[0];
        assert!(!rule.matches("aw-watcher-window", &event));
    }

    #[test]
    fn test_redact_banking() {
        let engine = PrivacyFilterEngine::with_defaults();
        let mut event = test_event("Online Banking - My Account Balance");
        let rule = &engine.rules[1];
        assert!(rule.matches("aw-watcher-window", &event));
        let result = rule.apply(&mut event);
        assert!(result.is_some());
        assert_eq!(
            result.unwrap().data.get("title").unwrap().as_str().unwrap(),
            "REDACTED"
        );
    }

    #[test]
    fn test_drop_rules_hold_wherever_they_stand() {
        let mut rules = PrivacyFilterEngine::with_defaults().rules;
        for _ in 0..2 {
            let engine = PrivacyFilterEngine::new(rules.clone());
            let event = test_event("Online Banking - Private Browsing");
            assert_eq!(engine.filter_event("aw-watcher-window", event), None);
            rules.reverse();
        }
    }

    #[test]
    fn test_drop_rule_on_a_replacement() {
        let mut rules = PrivacyFilterEngine::with_defaults().rules;
        rules.reverse();
        rules[1].pattern = "REDACTED".to_string();
        let engine = PrivacyFilterEngine::new(rules);
        let event = test_event("Online Banking");
        assert_eq!(engine.filter_event("aw-watcher-window", event), None);
    }

    #[test]
    fn test_bucket_scoping() {
        let rule = PrivacyFilterRule {
            enabled: true,
            bucket_prefix: Some("aw-watcher-window".to_string()),
            field: Some("title".to_string()),
            pattern: r"(?i)(private browsing|incognito)".to_string(),
            action: PrivacyFilterAction::Drop,
            replacement: None,
            regex_cache: OnceLock::new(),
        };
        let event = test_event("Private Browsing - Mozilla Firefox");
        assert!(rule.matches("aw-watcher-window", &event));
        assert!(!rule.matches("aw-watcher-afk", &event));
    }

    #[test]
    fn test_disabled_rule() {
        let rule = PrivacyFilterRule {
            enabled: false,
            bucket_prefix: Some("aw-watcher-window".to_string()),
            field: Some("title".to_string()),
            pattern: ".*".to_string(),
            action: PrivacyFilterAction::Drop,
            replacement: None,
            regex_cache: OnceLock::new(),
        };
        let event = test_event("Anything at all");
        assert!(!rule.matches("aw-watcher-window", &event));
    }

    #[test]
    fn test_invalid_regex_no_panic() {
        let rule = PrivacyFilterRule {
            enabled: true,
            bucket_prefix: Some("aw-watcher-window".to_string()),
            field: Some("title".to_string()),
            pattern: r"[invalid".to_string(),
            action: PrivacyFilterAction::Drop,
            replacement: None,
            regex_cache: OnceLock::new(),
        };
        let event = test_event("test");
        assert!(!rule.matches("aw-watcher-window", &event));
    }

    #[test]
    fn test_set_field_no_panic_on_non_object_intermediate() {
        let mut data = serde_json::Map::new();
        data.insert(
            "title".to_string(),
            Value::String("flat string".to_string()),
        );
        // "title" is a string, not an object — setting "title.nested" should not panic
        set_field(
            &mut data,
            "title.nested",
            Value::String("value".to_string()),
        );
        // title should remain unchanged
        assert_eq!(data.get("title").unwrap().as_str().unwrap(), "flat string");
    }

    #[test]
    fn test_from_json_redact_without_replacement_is_error() {
        let json = r#"[{"enabled":true,"pattern":"(?i)secret","action":"redact","field":"title"}]"#;
        let result = PrivacyFilterEngine::from_json(json);
        assert!(
            result.is_err(),
            "Redact rule without replacement must fail from_json"
        );
        assert!(result.unwrap_err().contains("replacement"));
    }

    #[test]
    fn test_from_json_redact_with_empty_replacement_is_error() {
        let json = r#"[{"enabled":true,"pattern":"(?i)secret","action":"redact","field":"title","replacement":""}]"#;
        let result = PrivacyFilterEngine::from_json(json);
        assert!(
            result.is_err(),
            "Redact rule with empty replacement must fail from_json"
        );
        assert!(result.unwrap_err().contains("replacement"));
    }

    #[test]
    fn test_from_json_redact_without_field_is_error() {
        let json = r#"[{"enabled":true,"pattern":"(?i)secret","action":"redact","replacement":"REDACTED"}]"#;
        let result = PrivacyFilterEngine::from_json(json);
        assert!(
            result.is_err(),
            "Redact rule without field must fail from_json"
        );
        assert!(result.unwrap_err().contains("field"));
    }

    #[test]
    fn test_from_json_invalid_regex_is_error() {
        let json = r#"[{"enabled":true,"pattern":"[unclosed","action":"drop","field":"title"}]"#;
        let result = PrivacyFilterEngine::from_json(json);
        assert!(
            result.is_err(),
            "Rule with invalid regex must fail from_json"
        );
    }

    #[test]
    fn test_from_json_drop_without_field_is_error() {
        let json = r#"[{"enabled":true,"pattern":"(?i)incognito","action":"drop"}]"#;
        let result = PrivacyFilterEngine::from_json(json);
        assert!(
            result.is_err(),
            "Drop rule without field must fail from_json"
        );
        assert!(result.unwrap_err().contains("field"));
    }

    #[test]
    fn test_drop_action() {
        let rule = PrivacyFilterRule {
            enabled: true,
            bucket_prefix: None,
            field: Some("title".to_string()),
            pattern: ".*".to_string(),
            action: PrivacyFilterAction::Drop,
            replacement: None,
            regex_cache: OnceLock::new(),
        };
        let mut event = test_event("anything");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event);
        assert!(result.is_none(), "Drop action should return None");
    }

    fn redact_rule(pattern: &str, replacement: &str) -> PrivacyFilterRule {
        PrivacyFilterRule {
            enabled: true,
            bucket_prefix: None,
            field: Some("title".to_string()),
            pattern: pattern.to_string(),
            action: PrivacyFilterAction::Redact,
            replacement: Some(replacement.to_string()),
            regex_cache: OnceLock::new(),
        }
    }

    #[test]
    fn test_redact_without_captures_replaces_whole_field() {
        let rule = redact_rule(r"(?i).*banking.*", "REDACTED");
        let mut event = test_event("Online Banking - My Account Balance");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "REDACTED"
        );
    }

    #[test]
    fn test_redact_with_capture_groups_like_awatcher() {
        // awatcher: match `org\.kde\.(.*)`, replace `$1` → `dolphin`
        let rule = redact_rule(r"(.*) - Mozilla Firefox", "$1");
        let mut event = test_event("GitHub - Mozilla Firefox");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "GitHub"
        );
    }

    #[test]
    fn test_redact_static_replacement_with_captures_stays_whole_field() {
        // Existing stored rules may use capturing groups with a static
        // replacement. Partial replace_all would leak unmatched text
        // (`token=abc token=def` → `REDACTED=abc REDACTED=def`).
        let rule = redact_rule(r"(token)", "REDACTED");
        let mut event = test_event("token=abc token=def");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "REDACTED"
        );
    }

    #[test]
    fn test_redact_strips_url_path_keep_host() {
        let rule = redact_rule(r"https://([^/]+)/.*", "https://$1/");
        let mut event = test_event("https://bank.example/account?token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "https://bank.example/"
        );
    }

    #[test]
    fn test_redact_named_capture_like_awatcher() {
        let rule = redact_rule(r"https://(?P<host>[^/]+)/.*", "https://$host/");
        let mut event = test_event("https://bank.example/account?token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "https://bank.example/"
        );
    }

    #[test]
    fn test_redact_awatcher_vscode_dirty_indicator() {
        // awatcher README: match-title = "● (.*)", replace-title = "$1"
        let rule = redact_rule(r"● (.*)", "$1");
        let mut event = test_event("● file_config.rs - awatcher - Visual Studio Code");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "file_config.rs - awatcher - Visual Studio Code"
        );
    }

    #[test]
    fn test_redact_replace_all_occurrences_with_template() {
        let rule = redact_rule(r"(token)=\S+", "$1=REDACTED");
        let mut event = test_event("token=abc token=def");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "token=REDACTED token=REDACTED"
        );
    }

    #[test]
    fn test_redact_dangling_capture_ref_stays_whole_field() {
        // `$5` is not group 1; replace_all would expand it to "" and leak `=abc`.
        let rule = redact_rule(r"(token)", "REDACTED $5");
        let mut event = test_event("token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "REDACTED $5"
        );
    }

    #[test]
    fn test_redact_empty_braced_ref_stays_whole_field() {
        // `${}` names no group; replace_all would expand it to "" and leak `=abc`.
        let rule = redact_rule(r"(token)", "${}");
        let mut event = test_event("token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(result.data.get("title").unwrap().as_str().unwrap(), "${}");
    }

    #[test]
    fn test_replacement_is_capture_template() {
        let one = regex::Regex::new(r"(token)").unwrap();
        let named = regex::Regex::new(r"(?P<host>[^/]+)").unwrap();
        let two = regex::Regex::new(r"(a)(b)").unwrap();

        assert!(capture_refs_in_template("$1", &one).is_some());
        assert!(capture_refs_in_template("https://$1/", &one).is_some());
        assert!(capture_refs_in_template("${1}", &one).is_some());
        assert!(capture_refs_in_template("$0", &one).is_none());
        assert!(capture_refs_in_template("https://$host/", &named).is_some());
        assert!(capture_refs_in_template("$1$2", &two).is_some());
        assert!(capture_refs_in_template("REDACTED", &one).is_none());
        assert!(capture_refs_in_template("token=REDACTED", &one).is_none());
        assert!(capture_refs_in_template("$$", &one).is_none());
        assert!(capture_refs_in_template("cost $$5", &one).is_none());
        assert!(capture_refs_in_template("REDACTED $5", &one).is_none());
        assert!(capture_refs_in_template("$2", &one).is_none());
        assert!(capture_refs_in_template("$host", &one).is_none());
        assert!(capture_refs_in_template("$1$2", &one).is_none());
        assert!(capture_refs_in_template("REDACTED $'", &one).is_none());
        assert!(capture_refs_in_template("REDACTED $&", &one).is_none());
        assert!(capture_refs_in_template("REDACTED $`", &one).is_none());
        assert!(capture_refs_in_template("${}", &one).is_none());
        assert!(capture_refs_in_template("https://${}/", &one).is_none());
        assert!(capture_refs_in_template("${0}", &one).is_none());
        assert!(capture_refs_in_template("$1$0", &one).is_none());
        assert!(capture_refs_in_template("$1$", &one).is_none());
        assert!(capture_refs_in_template("$1$&", &one).is_none());
        assert!(capture_refs_in_template("$1$`", &one).is_none());
        assert!(capture_refs_in_template("$1$'", &one).is_none());
        assert!(capture_refs_in_template("$1$$", &one).is_some());
    }

    #[test]
    fn test_redact_group_zero_stays_whole_field() {
        // `$0` is the whole match. replace_all would substitute it unchanged
        // and leave unmatched sensitive text (`token=abc` stays `token=abc`).
        let rule = redact_rule(r"(token)", "$0");
        let mut event = test_event("token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(result.data.get("title").unwrap().as_str().unwrap(), "$0");
    }

    #[test]
    fn test_redact_braced_group_zero_stays_whole_field() {
        let rule = redact_rule(r"(token)", "${0}");
        let mut event = test_event("token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(result.data.get("title").unwrap().as_str().unwrap(), "${0}");
    }

    #[test]
    fn test_redact_unmatched_alternation_capture_stays_whole_field() {
        // `$2` exists on `(token)|(secret)` but does not participate when
        // the first alternative matches. replace_all expands it to "" and
        // leaves `=abc`. Fail closed: whole-field redaction.
        let rule = redact_rule(r"(token)|(secret)", "$2");
        let mut event = test_event("token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(result.data.get("title").unwrap().as_str().unwrap(), "$2");
    }

    #[test]
    fn test_redact_participating_alternation_capture_still_replaces() {
        // Same pattern, but `$2` *does* participate. Match span is still
        // only `secret`; leftover `=abc` is the opt-in replace_all contract
        // (same as `$1=REDACTED` keeping the space between tokens).
        let rule = redact_rule(r"(token)|(secret)", "$2");
        let mut event = test_event("secret=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "secret=abc"
        );
    }

    #[test]
    fn test_redact_trailing_dollar_stays_whole_field() {
        // `$1$` parses `$1` then a dangling `$`. Skipping the suffix would
        // still enable replace_all and leak `=abc`.
        let rule = redact_rule(r"(token)", "$1$");
        let mut event = test_event("token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(result.data.get("title").unwrap().as_str().unwrap(), "$1$");
    }

    #[test]
    fn test_redact_perl_amp_suffix_stays_whole_field() {
        // `$1$&` mixes a valid capture with a Perl-only form. Fail closed.
        let rule = redact_rule(r"(token)", "$1$&");
        let mut event = test_event("token=abc");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(result.data.get("title").unwrap().as_str().unwrap(), "$1$&");
    }

    #[test]
    fn test_redact_escaped_dollar_after_capture_still_replaces() {
        // `$1$$` is group 1 plus a literal `$` — a well-formed template.
        let rule = redact_rule(r"(token)=\S+", "$1$$");
        let mut event = test_event("token=abc extra");
        assert!(rule.matches("any-bucket", &event));
        let result = rule.apply(&mut event).unwrap();
        assert_eq!(
            result.data.get("title").unwrap().as_str().unwrap(),
            "token$ extra"
        );
    }

    fn rule(pattern: &str) -> PrivacyFilterRule {
        PrivacyFilterRule {
            enabled: true,
            bucket_prefix: None,
            field: Some("title".to_string()),
            pattern: pattern.to_string(),
            action: PrivacyFilterAction::Drop,
            replacement: None,
            regex_cache: OnceLock::new(),
        }
    }

    /// A rule written for the whole title must also see a title with a line
    /// break, whichever kind: `\n`, `\r\n` and U+2028.
    #[test]
    fn test_rule_matches_title_with_line_break() {
        for title in [
            "Private notes\nsecond line",
            "Private notes\r\nsecond line",
            "Private notes\u{2028}second line",
            "Private notes\n",
        ] {
            for pattern in [r"^Private .*$", r"^(\w+) .*$", r"^Private .*"] {
                assert!(
                    rule(pattern).matches("b", &test_event(title)),
                    "{pattern:?} must match {title:?}"
                );
            }
        }
        // A rule over two lines
        assert!(rule(r"^a.*\n.*z$").matches("b", &test_event("a1\nz")));
        // The anchors still hold the whole title: no line of its own
        assert!(!rule(r"^bank").matches("b", &test_event("foo\nbank account")));
        assert!(!rule(r"^Private .*$").matches("b", &test_event("not Private x\ny")));
        // (?-s:...) switches it off for a rule that wants the old meaning
        assert!(!rule(r"(?-s:^Private .*$)").matches("b", &test_event("Private a\nb")));
    }

    #[test]
    fn test_redact_whole_title_with_line_break() {
        let mut r = rule(r"^(\w+) .*$");
        r.action = PrivacyFilterAction::Redact;
        r.replacement = Some("$1 [redacted]".to_string());
        let mut event = test_event("Private notes\nsecond line");
        r.apply(&mut event).unwrap();
        assert_eq!(event.data["title"], "Private [redacted]");
    }

    /// "é" can be one character (as typed) or two (file names on a Mac).
    const FORMS: [(&str, &str); 3] = [
        ("Geh\u{e4}lter", "Geha\u{308}lter"),
        (
            "\u{7d66}\u{4e0e}\u{30c7}\u{30fc}\u{30bf}",
            "\u{7d66}\u{4e0e}\u{30c6}\u{3099}\u{30fc}\u{30bf}",
        ),
        (
            "\u{bcf4}\u{ace0}\u{c11c}",
            "\u{1107}\u{1169}\u{1100}\u{1169}\u{1109}\u{1165}",
        ),
    ];

    fn engine(pattern: &str, replacement: Option<&str>) -> PrivacyFilterEngine {
        let mut rule =
            json!({"enabled": true, "field": "title", "pattern": pattern, "action": "drop"});
        if let Some(replacement) = replacement {
            rule["action"] = json!("redact");
            rule["replacement"] = json!(replacement);
        }
        PrivacyFilterEngine::from_json(&json!([rule]).to_string()).unwrap()
    }

    fn title_after(engine: &PrivacyFilterEngine, title: &str) -> Option<String> {
        engine
            .filter_event("aw-watcher-window_x", test_event(title))
            .map(|e| e.data["title"].as_str().unwrap().to_string())
    }

    #[test]
    fn test_rule_sees_accents_however_they_are_stored() {
        for (typed, on_mac) in FORMS {
            for pattern in [typed, on_mac] {
                for word in [typed, on_mac] {
                    let title = format!("{word} 2026.xlsx");
                    assert_eq!(title_after(&engine(pattern, None), &title), None);
                    let redacted = title_after(&engine(pattern, Some("REDACTED")), &title);
                    assert_eq!(redacted.as_deref(), Some("REDACTED"));
                    let part = engine(&format!("({pattern})( .*)"), Some("X$2"));
                    assert_eq!(title_after(&part, &title).as_deref(), Some("X 2026.xlsx"));
                }
            }
        }
    }

    #[test]
    fn test_rule_for_the_whole_title_sees_accents_and_a_line_break() {
        let title = "Geha\u{308}lter\n2026";
        assert_eq!(title_after(&engine("^Geh\u{e4}lter.*$", None), title), None);
        let part = engine("^(Geh)\u{e4}lter.*$", Some("$1"));
        assert_eq!(title_after(&part, title).as_deref(), Some("Geh"));
    }

    #[test]
    fn test_accents_that_no_rule_is_about_stay_as_stored() {
        let title = "re\u{301}sume\u{301} - Excel";
        assert_eq!(
            title_after(&engine("bank", None), title).as_deref(),
            Some(title)
        );
        // The rule finds the same text in both forms, so the rest is not touched
        let part = engine("^(.*) - Excel$", Some("$1"));
        assert_eq!(
            title_after(&part, title).as_deref(),
            Some("re\u{301}sume\u{301}")
        );
    }

    #[test]
    fn test_what_a_rule_keeps_out_today_stays_out() {
        for (pattern, title) in [
            ("cafe", "cafe\u{301}"),
            ("\\u{301}", "cafe\u{301}"),
            // Rules with separate marks, such as one pasted from a file name
            ("cafe\u{301}?$", "cafe"),
            (
                "\u{1112}\u{1161}",
                "\u{1112}\u{1161}\u{11ab}\u{1100}\u{116e}\u{11a8}",
            ),
            // The composed form of this is no valid range
            ("[\u{f900}-\u{fa6d}]", "\u{f900}"),
        ] {
            assert_eq!(
                title_after(&engine(pattern, None), title),
                None,
                "{pattern}"
            );
        }
    }

    #[test]
    fn test_a_mark_after_a_group_or_a_dot_finds_the_typed_letter() {
        // Nothing to compose with: the character before the mark is a "]", "." or ")"
        for pattern in ["[ae]\u{301}", "caf.\u{301}", "(e)\u{301}"] {
            for title in ["caf\u{e9}", "cafe\u{301}"] {
                assert_eq!(
                    title_after(&engine(pattern, None), title),
                    None,
                    "{pattern}"
                );
            }
        }
        // Korean, the vowel and the final consonant of "\u{d55c}"
        for pattern in ["[\u{1112}]\u{1161}", "(\u{1112}\u{1161})\u{11ab}"] {
            let title = title_after(&engine(pattern, None), "\u{d55c}");
            assert_eq!(title, None, "{pattern}");
        }
    }

    #[test]
    fn test_a_rule_with_separate_marks_finds_nothing_else() {
        // Composed, the first would find "caf" and the second every small letter
        // An emoji is no accent: "^e" doesn't find the "\u{e9}" of "\u{e9}t\u{e9}"
        for (pattern, title) in [
            ("^cafe\u{301}?$", "caf"),
            ("[\u{212a}-\u{212b}]", "report"),
            ("\u{2764}\u{fe0f}|^e", "\u{e9}t\u{e9}"),
            ("1\u{fe0f}\u{20e3}|^e", "\u{e9}t\u{e9}"),
        ] {
            let kept = title_after(&engine(pattern, None), title);
            assert_eq!(kept.as_deref(), Some(title), "{pattern}");
        }
    }

    #[test]
    fn test_template_leaves_nothing_that_one_form_finds() {
        // As it came, the title has no "- Geh\u{e4}lter", so $1 would keep it
        for (pattern, title) in [
            (
                "^(.*?)( - Geh\u{e4}lter.*)? - Excel$",
                "Numbers - Geha\u{308}lter 26 - Excel",
            ),
            (
                "^(.*?)( - Geha\u{308}lter.*)? - Excel$",
                "Numbers - Geh\u{e4}lter 26 - Excel",
            ),
            ("(c)afe|(G)eh\u{e4}lter", "cafe Geha\u{308}lter"),
        ] {
            let title = title_after(&engine(pattern, Some("$1")), title);
            assert_eq!(title.as_deref(), Some("$1"), "{pattern}");
        }
        // Not applied twice
        let rule = engine(r"^(\()\d+\) ", Some("$1"));
        let title = title_after(&rule, "(1) (2) cafe\u{301}");
        assert_eq!(title.as_deref(), Some("((2) cafe\u{301}"));
    }

    #[test]
    fn test_a_rule_does_not_hide_the_title_from_the_next_one() {
        let rules = |first: &str, second: &str| {
            PrivacyFilterEngine::from_json(
                &json!([
                    {"enabled": true, "field": "title", "pattern": first,
                     "action": "redact", "replacement": "$1 - "},
                    {"enabled": true, "field": "title", "pattern": second,
                     "action": "redact", "replacement": "REDACTED"},
                ])
                .to_string(),
            )
            .unwrap()
        };
        // The first rule finds only the other form, the second only the title as it came
        for (first, second, title) in [
            (
                "^(Geh\u{e4}lter) - ",
                "cafe",
                "Geha\u{308}lter - cafe\u{301} x",
            ),
            (
                "^(Geha\u{308}lter) - ",
                "caf[\u{e9}]",
                "Geh\u{e4}lter - caf\u{e9} x",
            ),
        ] {
            let title = title_after(&rules(first, second), title);
            assert_eq!(title.as_deref(), Some("REDACTED"), "{first}");
        }
        // What is kept stays as it came
        let first = rules("^(Geh\u{e4}lter) - ", "bank");
        let title = "Geha\u{308}lter - cafe\u{301} x";
        assert_eq!(title_after(&first, title).as_deref(), Some(title));
        // Both forms in one title: the whole of it is replaced
        let title = "Geha\u{308}lter - cafe\u{301} \u{e9}";
        assert_eq!(title_after(&first, title).as_deref(), Some("$1 - "));
    }

    #[test]
    fn test_rule_sees_other_spaces_and_invisible_characters() {
        for (title, pattern) in [
            // What the title has, and a rule that somebody types: the same on the screen
            ("Tarjeta (105\u{a0}x\u{a0}148\u{a0}mm)", "105 x 148 mm"),
            ("Prix : 1\u{202f}000 \u{20ac}", "1 000 \u{20ac}"),
            ("Docs - Work - Microsoft\u{200b} Edge", "Microsoft Edge"),
            ("\u{200e}WhatsApp", "^WhatsApp$"),
            ("cafe\u{200b}\u{301}", "^caf\u{e9}$"),
            ("cafe\u{200b}\u{301}", "^caf[ae]\u{301}$"),
            // The rule itself has such a character, for example copied from the title
            ("105\u{a0}x", "105\u{a0}x"),
            ("105\u{a0}x", r"105\xa0x"),
            ("Microsoft\u{200b} Edge", "Microsoft. Edge"),
        ] {
            let dropped = title_after(&engine(pattern, None), title);
            assert_eq!(dropped, None, "{pattern}");
            let redacted = title_after(&engine(pattern, Some("REDACTED")), title);
            assert_eq!(redacted.as_deref(), Some("REDACTED"), "{pattern}");
        }
        for (title, pattern) in [
            ("a\u{a0}b\u{200b}", "bank"),
            ("Microsoft\u{200b}Edge", "Microsoft Edge"),
            // Joiners change how the letters around them look
            ("\u{645}\u{6cc}\u{200c}\u{62e}", "\u{645}\u{6cc}\u{62e}"),
        ] {
            let kept = title_after(&engine(pattern, None), title);
            assert_eq!(kept.as_deref(), Some(title), "{pattern}");
        }
    }

    #[test]
    fn test_template_keeps_the_rest_of_a_title_with_other_spaces_as_it_came() {
        for (pattern, replacement, title, expected) in [
            (
                "^(.*) - Microsoft Edge$",
                "$1",
                "1\u{a0}000 - Microsoft\u{200b} Edge",
                "1\u{a0}000",
            ),
            (
                "(?P<a>105) x (148)",
                "$$${2}-$a",
                "\u{a0}105\u{a0}x\u{a0}148\u{a0}mm",
                "\u{a0}$148-105\u{a0}mm",
            ),
            // An invisible character at the start, before what is kept and before the match
            (
                "^(.*) - Microsoft Edge$",
                "$1",
                "\u{200e}Chat - Microsoft\u{200b} Edge",
                "\u{200e}Chat",
            ),
            (
                "(Microsoft) Edge",
                "$1",
                "\u{200e}Chat - Microsoft\u{200b} Edge",
                "\u{200e}Chat - Microsoft\u{200b}",
            ),
            // Found in the title as it came, too
            ("^(.*) - .*$", "$1", "a\u{a0}b - c\u{a0}d", "a\u{a0}b"),
            // One form would keep what the other one finds
            ("(a)( bank)?", "$1", "a\u{a0}bank", "$1"),
            // A file name on a Mac has its accents as separate marks
            (
                "^(.*) - Microsoft Edge$",
                "$1",
                "Geha\u{308}lter.pdf - Microsoft\u{200b} Edge",
                "Geha\u{308}lter.pdf",
            ),
            (
                "^(Geha\u{308}lter).* Edge$",
                "$1",
                "Geha\u{308}lter.pdf - Microsoft\u{200b} Edge",
                "Geha\u{308}lter",
            ),
            // The accent belongs to the letter only without the character between them
            ("(caf)\u{e9}", "$1", "x cafe\u{200b}\u{301}", "x caf"),
            // The group ends inside a letter that is one character in the title
            ("^(cafe)\u{301} x$", "$1", "caf\u{e9}\u{a0}x", "$1"),
            // The group is in no match
            ("(x)|Microsoft Edge", "$1", "Microsoft\u{200b} Edge", "$1"),
        ] {
            let title = title_after(&engine(pattern, Some(replacement)), title);
            assert_eq!(title.as_deref(), Some(expected), "{pattern}");
        }
    }

    #[test]
    fn test_next_rule_finds_the_invisible_character_a_title_starts_with() {
        let rule = |pattern: &str, replacement: &str| {
            serde_json::json!({
                "enabled": true, "field": "title", "pattern": pattern,
                "action": "redact", "replacement": replacement,
            })
        };
        let rules = serde_json::json!([
            rule("^(.*) - Microsoft Edge$", "$1"),
            rule("^\u{200e}Private", "REDACTED"),
        ]);
        let engine = PrivacyFilterEngine::from_json(&rules.to_string()).unwrap();
        let title = "\u{200e}Private notes - Microsoft\u{200b} Edge";
        assert_eq!(title_after(&engine, title).as_deref(), Some("REDACTED"));
    }
}
