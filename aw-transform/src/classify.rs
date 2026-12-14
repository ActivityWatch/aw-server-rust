/// Transforms for classifying (tagging and categorizing) events.
///
/// Based on code in aw_research: https://github.com/ActivityWatch/aw-research/blob/master/aw_research/classify.py
use aw_models::Event;
use fancy_regex::{Regex, RegexBuilder};
use lru::LruCache;
use regex::{RegexBuilder as LinearRegexBuilder, RegexSet, RegexSetBuilder};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, OnceLock};

// Large user category trees routinely exceed 400+ rules; keep generous headroom
// above 512 to avoid LRU thrashing across queries and rule edits.
const REGEX_CACHE_CAPACITY: usize = 4096;
// Limit each delegated automaton before admitting a rule to the shared cache.
// fancy-regex applies these per delegated subexpression, not to the total VM.
const REGEX_DELEGATE_SIZE_LIMIT: usize = 256 * 1024;
// Upper bound for a single compiled RegexSet; larger rule sets are split into
// multiple batches automatically so compilation never fails on huge trees.
const REGEX_SET_SIZE_LIMIT: usize = 10 * 1024 * 1024;
const PLAN_CACHE_CAPACITY: usize = 8;
const CROSS_QUERY_MEMO_CAPACITY: usize = 8_192;
/// Skip storing unusually large event keys in the cross-query cache so
/// long titles/URLs cannot retain unbounded memory across queries (they are
/// still memoized within a single call via the local cache).
const CROSS_QUERY_MEMO_MAX_KEY_BYTES: usize = 512;

#[derive(Clone)]
struct CachedRegex {
    regex: Arc<Regex>,
    /// True when `regex` uses no fancy-regex-only features (lookaround, backrefs,
    /// possessive quantifiers) and can be compiled into a linear-time `regex::RegexSet`.
    is_linear: bool,
}

static REGEX_CACHE: OnceLock<Mutex<LruCache<String, CachedRegex>>> = OnceLock::new();
static CATEGORY_PLAN_CACHE: OnceLock<Mutex<LruCache<PlanKey, Arc<CompiledCategoryPlan>>>> =
    OnceLock::new();
static TAG_PLAN_CACHE: OnceLock<Mutex<LruCache<PlanKey, Arc<CompiledTagPlan>>>> = OnceLock::new();

pub enum Rule {
    None,
    Regex(RegexRule),
}

#[cfg(test)]
trait RuleTrait {
    fn matches(&self, event: &Event, values: &MatchValues) -> bool;
}

#[cfg(test)]
impl RuleTrait for Rule {
    fn matches(&self, event: &Event, values: &MatchValues) -> bool {
        match self {
            Rule::None => false,
            Rule::Regex(rule) => rule.matches(event, values),
        }
    }
}

/// The string values of an event's data, extracted once and shared across every
/// rule in the set.
struct MatchValues<'a>(Vec<&'a str>);

impl<'a> MatchValues<'a> {
    fn from_event(event: &'a Event) -> Self {
        Self(event.data.values().filter_map(|v| v.as_str()).collect())
    }
}

pub struct RegexRule {
    regex: Arc<Regex>,
    pattern: Arc<str>,
    is_linear: bool,
    /// True when constructed via `impl From<Regex> for Rule`, where builder
    /// options (e.g. `case_insensitive`, `multi_line`) are not reflected in
    /// `re.as_str()`. Such rules bypass both `RegexSet` and cross-query plan
    /// caching so caller-supplied `RegexBuilder` flags are always honored.
    opaque_builder: bool,
    select_keys: Option<Vec<String>>,
    // An empty pattern compiles to a match-all regex, which would silently
    // categorize every event. aw-core's Python `Rule` deliberately never
    // matches on an empty regex (see ActivityWatch/aw-webui#1026); mirror
    // that here instead of diverging between the two servers.
    never_matches: bool,
}

/// Returns `true` if `pattern` may contain a `fancy_regex` possessive
/// quantifier (`*+`, `++`, `?+`, `{m,n}+`, or verbose-mode equivalents).
///
/// The `regex` crate parses repeated quantifiers like `a++` as nested
/// repetitions `(a+)+` instead of atomic repetitions, so a successful
/// `regex::Regex` compile does not imply equivalent matching semantics with
/// `fancy_regex` (e.g. `^a++a$` does not match `"aa"` in `fancy_regex`, but
/// does in `regex`). Conservatively keep any such pattern on the `fancy_regex`
/// fallback path.
fn has_possessive_quantifier(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut in_class_depth: usize = 0;
    let mut class_just_started = false;
    let mut verbose = false;
    let mut verbose_stack: Vec<bool> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'Q' {
                i += 2;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'\\' && bytes[i + 1] == b'E' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            i += 2;
            class_just_started = false;
            continue;
        }

        if in_class_depth > 0 {
            if b == b'[' {
                in_class_depth += 1;
                i += 1;
                class_just_started = true;
                if i < bytes.len() && bytes[i] == b'^' {
                    i += 1;
                }
                continue;
            }
            if b == b']' && !class_just_started {
                in_class_depth -= 1;
            }
            class_just_started = false;
            i += 1;
            continue;
        }

        if b == b'#' && verbose {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if b == b'(' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'?' {
                // Inline comment `(?#...)`
                if i + 2 < bytes.len() && bytes[i + 2] == b'#' {
                    i += 3;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == b')' {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                // Check for inline flag directive `(?flags)` or scoped group `(?flags:...)`.
                let mut k = i + 2;
                let mut neg = false;
                let mut next_verbose = verbose;
                let mut saw_flag_char = false;
                while k < bytes.len() {
                    match bytes[k] {
                        b'x' => {
                            next_verbose = !neg;
                            saw_flag_char = true;
                            k += 1;
                        }
                        b'i' | b'm' | b's' | b'u' | b'U' | b'R' => {
                            saw_flag_char = true;
                            k += 1;
                        }
                        b'-' => {
                            neg = true;
                            saw_flag_char = true;
                            k += 1;
                        }
                        _ => break,
                    }
                }
                if saw_flag_char && k < bytes.len() && bytes[k] == b')' {
                    verbose = next_verbose;
                    i = k + 1;
                    continue;
                }
                if k < bytes.len() && bytes[k] == b':' {
                    verbose_stack.push(verbose);
                    verbose = next_verbose;
                    i = k + 1;
                    continue;
                }
            }
            verbose_stack.push(verbose);
            i += 1;
            continue;
        }

        if b == b')' {
            if let Some(prev) = verbose_stack.pop() {
                verbose = prev;
            }
            i += 1;
            continue;
        }

        if b == b'[' {
            in_class_depth = 1;
            i += 1;
            class_just_started = true;
            if i < bytes.len() && bytes[i] == b'^' {
                i += 1;
            }
            continue;
        }

        if matches!(b, b'*' | b'+' | b'?' | b'}') {
            let mut j = i + 1;
            let skip_verbose = |mut pos: usize| -> usize {
                if !verbose {
                    return pos;
                }
                while pos < bytes.len() {
                    if bytes[pos].is_ascii_whitespace() {
                        pos += 1;
                    } else if bytes[pos] == b'#' {
                        while pos < bytes.len() && bytes[pos] != b'\n' {
                            pos += 1;
                        }
                    } else {
                        break;
                    }
                }
                pos
            };
            j = skip_verbose(j);
            if j < bytes.len() && bytes[j] == b'?' {
                j = skip_verbose(j + 1);
            }
            if j < bytes.len() && bytes[j] == b'+' {
                return true;
            }
        }

        i += 1;
    }

    false
}

fn can_use_linear_regex_set(pattern: &str, never_matches: bool) -> bool {
    !never_matches
        && !has_possessive_quantifier(pattern)
        && LinearRegexBuilder::new(pattern)
            .size_limit(REGEX_DELEGATE_SIZE_LIMIT)
            .build()
            .is_ok()
}

impl RegexRule {
    pub fn new(
        regex_str: &str,
        ignore_case: bool,
        select_keys: Option<Vec<String>>,
    ) -> Result<RegexRule, fancy_regex::Error> {
        // Validate that select_keys is not an empty list, which would silently never match.
        if let Some(ref keys) = select_keys {
            if keys.is_empty() {
                return Err(fancy_regex::Error::ParseError(
                    0,
                    fancy_regex::ParseError::GeneralParseError(
                        "select_keys must not be empty".to_string(),
                    ),
                ));
            }
        }

        let never_matches = regex_str.is_empty();

        // can't use `RegexBuilder::case_insensitive` because it's not supported by fancy_regex,
        // so we need to prefix with `(?i)` to make it case insensitive.
        let full_regex_str = if ignore_case {
            format!("(?i){regex_str}")
        } else {
            regex_str.to_string()
        };

        let cache = REGEX_CACHE.get_or_init(|| {
            Mutex::new(LruCache::new(
                NonZeroUsize::new(REGEX_CACHE_CAPACITY).unwrap(),
            ))
        });
        let mut cache = cache.lock().unwrap();

        let cached = if let Some(entry) = cache.get(&full_regex_str) {
            entry.clone()
        } else {
            let re = Arc::new(
                RegexBuilder::new(&full_regex_str)
                    .delegate_size_limit(REGEX_DELEGATE_SIZE_LIMIT)
                    .build()?,
            );
            let is_linear = can_use_linear_regex_set(&full_regex_str, never_matches);
            let entry = CachedRegex {
                regex: re,
                is_linear,
            };
            cache.put(full_regex_str.clone(), entry.clone());
            entry
        };

        Ok(RegexRule {
            regex: cached.regex,
            pattern: Arc::from(full_regex_str),
            is_linear: cached.is_linear,
            opaque_builder: false,
            select_keys,
            never_matches,
        })
    }

    #[cfg(test)]
    fn value_matches(&self, value: &serde_json::Value) -> bool {
        if self.never_matches {
            return false;
        }
        match value.as_str() {
            Some(value) => self.regex.is_match(value).unwrap_or(false),
            None => false,
        }
    }
}

#[cfg(test)]
impl RuleTrait for RegexRule {
    fn matches(&self, event: &Event, values: &MatchValues) -> bool {
        if self.never_matches {
            return false;
        }
        match &self.select_keys {
            Some(select_keys) => select_keys
                .iter()
                .filter_map(|key| event.data.get(key))
                .any(|val| self.value_matches(val)),
            None => values
                .0
                .iter()
                .any(|value| self.regex.is_match(value).unwrap_or(false)),
        }
    }
}

impl From<Regex> for Rule {
    fn from(re: Regex) -> Self {
        // Mirror `RegexRule::new`: derive `never_matches` from the source
        // pattern so an empty regex passed through this public conversion
        // cannot silently match every event.
        //
        // Keep `is_linear = false` and `opaque_builder = true`: a caller-built
        // `fancy_regex::Regex` may carry `RegexBuilder` flags (case_insensitive,
        // multi_line, dot_matches_new_line, etc.) that are not present in
        // `re.as_str()`, so it must execute directly via `re` and bypass the
        // pattern-keyed cross-query plan cache.
        let pattern: Arc<str> = Arc::from(re.as_str());
        let never_matches = pattern.is_empty();
        Rule::Regex(RegexRule {
            regex: Arc::new(re),
            pattern,
            is_linear: false,
            opaque_builder: true,
            select_keys: None,
            never_matches,
        })
    }
}

/// A category matching rule passed to [`categorize`].
///
/// `priority` is an optional integer ranking score. When set, it is used
/// instead of the depth-derived default to pick among matching rules (higher
/// wins). When `None`, ranking falls back to `depth * 10` so existing configs
/// keep their current ordering, while explicit values can slot between levels
/// (depth 1 → 10, depth 2 → 20).
pub struct CategoryRule {
    pub category: Vec<String>,
    pub rule: Rule,
    pub priority: Option<i64>,
}

impl CategoryRule {
    pub fn new(category: Vec<String>, rule: Rule) -> Self {
        Self {
            category,
            rule,
            priority: None,
        }
    }

    pub fn with_priority(mut self, priority: i64) -> Self {
        self.priority = Some(priority);
        self
    }
}

impl From<(Vec<String>, Rule)> for CategoryRule {
    fn from((category, rule): (Vec<String>, Rule)) -> Self {
        Self::new(category, rule)
    }
}

/// Structural fingerprint for caching compiled rule plans across queries.
/// Stores a precomputed 64-bit hash for fast rejection alongside the exact
/// rule descriptors so hash collisions can never alias distinct rule sets.
#[derive(Clone, PartialEq, Eq)]
struct PlanKey {
    hash: u64,
    entries: Vec<PlanRuleDescriptor>,
}

impl Hash for PlanKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PlanRuleDescriptor {
    label: Vec<String>,
    priority: Option<i64>,
    pattern: Option<Arc<str>>,
    select_keys: Option<Vec<String>>,
    never_matches: bool,
}

impl PlanKey {
    fn from_category_rules(rules: &[CategoryRule]) -> Self {
        let mut hasher = DefaultHasher::new();
        let mut entries = Vec::with_capacity(rules.len());
        for cr in rules {
            let (pattern, select_keys, never_matches) = match &cr.rule {
                Rule::None => (None, None, true),
                Rule::Regex(rr) => (
                    Some(Arc::clone(&rr.pattern)),
                    rr.select_keys.clone(),
                    rr.never_matches,
                ),
            };
            let desc = PlanRuleDescriptor {
                label: cr.category.clone(),
                priority: cr.priority,
                pattern,
                select_keys,
                never_matches,
            };
            desc.hash(&mut hasher);
            entries.push(desc);
        }
        Self {
            hash: hasher.finish(),
            entries,
        }
    }

    fn from_tag_rules(rules: &[(String, Rule)]) -> Self {
        let mut hasher = DefaultHasher::new();
        let mut entries = Vec::with_capacity(rules.len());
        for (cls, rule) in rules {
            let (pattern, select_keys, never_matches) = match rule {
                Rule::None => (None, None, true),
                Rule::Regex(rr) => (
                    Some(Arc::clone(&rr.pattern)),
                    rr.select_keys.clone(),
                    rr.never_matches,
                ),
            };
            let desc = PlanRuleDescriptor {
                label: vec![cls.clone()],
                priority: None,
                pattern,
                select_keys,
                never_matches,
            };
            desc.hash(&mut hasher);
            entries.push(desc);
        }
        Self {
            hash: hasher.finish(),
            entries,
        }
    }
}

struct LinearBatch {
    set: RegexSet,
    /// Maps pattern index inside `set` -> output index (ranked index for categorize,
    /// tag index for tag). Sorted ascending so the first match in `set.matches(s)`
    /// is always the lowest output index in this batch.
    rule_indices: Vec<usize>,
    min_index: usize,
}

struct KeyGroupMatcher {
    /// `None` means match all string values in `event.data`; `Some(keys)` matches only those keys.
    select_keys: Option<Vec<String>>,
    linear_batches: Vec<LinearBatch>,
    /// Fallback rules requiring `fancy_regex` (lookaround, backrefs, etc.), sorted by index asc.
    fancy_rules: Vec<(usize, Arc<Regex>)>,
    /// Minimum output index present in this group, for early exit in `categorize`.
    min_index: usize,
}

fn build_linear_batches(
    mut linear_items: Vec<(usize, &str, Arc<Regex>)>,
    out_batches: &mut Vec<LinearBatch>,
    out_fancy: &mut Vec<(usize, Arc<Regex>)>,
) {
    if linear_items.is_empty() {
        return;
    }
    let patterns: Vec<&str> = linear_items.iter().map(|(_, p, _)| *p).collect();
    match RegexSetBuilder::new(&patterns)
        .size_limit(REGEX_SET_SIZE_LIMIT)
        .build()
    {
        Ok(set) => {
            let rule_indices: Vec<usize> = linear_items.iter().map(|(idx, _, _)| *idx).collect();
            let min_index = rule_indices[0];
            out_batches.push(LinearBatch {
                set,
                rule_indices,
                min_index,
            });
        }
        Err(_) if linear_items.len() > 1 => {
            let mid = linear_items.len() / 2;
            let right = linear_items.split_off(mid);
            build_linear_batches(linear_items, out_batches, out_fancy);
            build_linear_batches(right, out_batches, out_fancy);
        }
        Err(_) => {
            for (idx, _, re) in linear_items {
                out_fancy.push((idx, re));
            }
        }
    }
}

struct CompiledMatcher {
    all_values_group: Option<KeyGroupMatcher>,
    select_key_groups: Vec<KeyGroupMatcher>,
}

impl CompiledMatcher {
    /// Build a grouped dual-engine matcher from `(output_index, &RegexRule)` items
    /// already ordered by `output_index` ascending.
    fn build(items: Vec<(usize, &RegexRule)>) -> Self {
        let mut all_vals: Vec<(usize, &RegexRule)> = Vec::new();
        let mut by_keys: HashMap<Vec<String>, Vec<(usize, &RegexRule)>> = HashMap::new();
        for (idx, rule) in items {
            if rule.never_matches {
                continue;
            }
            match &rule.select_keys {
                None => all_vals.push((idx, rule)),
                Some(keys) => by_keys.entry(keys.clone()).or_default().push((idx, rule)),
            }
        }

        let build_group = |select_keys: Option<Vec<String>>,
                           group_items: Vec<(usize, &RegexRule)>|
         -> KeyGroupMatcher {
            let min_index = group_items
                .iter()
                .map(|(i, _)| *i)
                .min()
                .unwrap_or(usize::MAX);
            let mut linear_items: Vec<(usize, &str, Arc<Regex>)> = Vec::new();
            let mut fancy_rules: Vec<(usize, Arc<Regex>)> = Vec::new();
            for (idx, rule) in group_items {
                if rule.is_linear {
                    linear_items.push((idx, rule.pattern.as_ref(), Arc::clone(&rule.regex)));
                } else {
                    fancy_rules.push((idx, Arc::clone(&rule.regex)));
                }
            }
            let mut linear_batches = Vec::new();
            build_linear_batches(linear_items, &mut linear_batches, &mut fancy_rules);
            fancy_rules.sort_by_key(|(idx, _)| *idx);
            KeyGroupMatcher {
                select_keys,
                linear_batches,
                fancy_rules,
                min_index,
            }
        };

        let all_values_group = if all_vals.is_empty() {
            None
        } else {
            Some(build_group(None, all_vals))
        };

        let mut select_key_groups: Vec<KeyGroupMatcher> = by_keys
            .into_iter()
            .map(|(keys, group_items)| build_group(Some(keys), group_items))
            .collect();
        // Evaluate groups with higher-ranked (smaller min_index) rules first so
        // lower-ranked groups can be pruned early in `first_match`.
        select_key_groups.sort_by_key(|g| g.min_index);

        Self {
            all_values_group,
            select_key_groups,
        }
    }

    fn eval_group_first(group: &KeyGroupMatcher, values: &[&str], best: &mut usize) {
        if values.is_empty() || group.min_index >= *best {
            return;
        }
        for batch in &group.linear_batches {
            if batch.min_index >= *best {
                break;
            }
            for val in values {
                if let Some(pat_idx) = batch.set.matches(val).iter().next() {
                    let rule_idx = batch.rule_indices[pat_idx];
                    if rule_idx < *best {
                        *best = rule_idx;
                    }
                }
            }
        }
        for (rule_idx, re) in &group.fancy_rules {
            if *rule_idx >= *best {
                break;
            }
            if values.iter().any(|val| re.is_match(val).unwrap_or(false)) {
                *best = *rule_idx;
                break;
            }
        }
    }

    fn first_match(&self, event: &Event) -> Option<usize> {
        let mut best = usize::MAX;
        if let Some(ref group) = self.all_values_group {
            let values = MatchValues::from_event(event);
            Self::eval_group_first(group, &values.0, &mut best);
        }
        if !self.select_key_groups.is_empty() {
            let mut selected: Vec<&str> = Vec::new();
            for group in &self.select_key_groups {
                if group.min_index >= best {
                    break;
                }
                selected.clear();
                if let Some(ref keys) = group.select_keys {
                    for key in keys {
                        if let Some(val) = event.data.get(key).and_then(|v| v.as_str()) {
                            selected.push(val);
                        }
                    }
                }
                Self::eval_group_first(group, &selected, &mut best);
            }
        }
        if best < usize::MAX {
            Some(best)
        } else {
            None
        }
    }

    fn eval_group_all(group: &KeyGroupMatcher, values: &[&str], matches: &mut Vec<usize>) {
        if values.is_empty() {
            return;
        }
        for batch in &group.linear_batches {
            for val in values {
                for pat_idx in batch.set.matches(val) {
                    matches.push(batch.rule_indices[pat_idx]);
                }
            }
        }
        for (rule_idx, re) in &group.fancy_rules {
            if values.iter().any(|val| re.is_match(val).unwrap_or(false)) {
                matches.push(*rule_idx);
            }
        }
    }

    fn all_matches(&self, event: &Event) -> Vec<usize> {
        let mut matches = Vec::new();
        if let Some(ref group) = self.all_values_group {
            let values = MatchValues::from_event(event);
            Self::eval_group_all(group, &values.0, &mut matches);
        }
        if !self.select_key_groups.is_empty() {
            let mut selected: Vec<&str> = Vec::new();
            for group in &self.select_key_groups {
                selected.clear();
                if let Some(ref keys) = group.select_keys {
                    for key in keys {
                        if let Some(val) = event.data.get(key).and_then(|v| v.as_str()) {
                            selected.push(val);
                        }
                    }
                }
                Self::eval_group_all(group, &selected, &mut matches);
            }
        }
        matches
    }
}

struct CompiledCategoryPlan {
    /// Pre-serialized `serde_json::Value` for each ranked rule's category path.
    categories: Vec<serde_json::Value>,
    uncategorized: serde_json::Value,
    matcher: CompiledMatcher,
    /// Cross-query memo: injective string-field key -> pre-built `$category` JSON value.
    memo: Mutex<LruCache<Vec<u8>, serde_json::Value>>,
}

impl CompiledCategoryPlan {
    fn compile(rules: &[CategoryRule]) -> Self {
        let mut ranked: Vec<(i64, usize, &CategoryRule)> = rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| !rule.category.is_empty())
            .map(|(index, rule)| (_effective_rank(&rule.category, rule.priority), index, rule))
            .collect();
        // Descending rank, descending original index on ties so the first match
        // equals the historical best-of-all `>=` winner.
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        let mut categories = Vec::with_capacity(ranked.len());
        let mut active_rules = Vec::with_capacity(ranked.len());
        for (ranked_idx, (_, _, cr)) in ranked.into_iter().enumerate() {
            categories.push(serde_json::json!(cr.category));
            if let Rule::Regex(ref rr) = cr.rule {
                if !rr.never_matches {
                    active_rules.push((ranked_idx, rr));
                }
            }
        }
        let matcher = CompiledMatcher::build(active_rules);
        Self {
            categories,
            uncategorized: serde_json::json!(["Uncategorized"]),
            matcher,
            memo: Mutex::new(LruCache::new(
                NonZeroUsize::new(CROSS_QUERY_MEMO_CAPACITY).unwrap(),
            )),
        }
    }

    fn evaluate(&self, event: &Event) -> serde_json::Value {
        match self.matcher.first_match(event) {
            Some(idx) => self.categories[idx].clone(),
            None => self.uncategorized.clone(),
        }
    }
}

struct CompiledTagPlan {
    tag_names: Vec<String>,
    matcher: CompiledMatcher,
    memo: Mutex<LruCache<Vec<u8>, serde_json::Value>>,
}

impl CompiledTagPlan {
    fn compile(rules: &[(String, Rule)]) -> Self {
        let mut tag_names = Vec::with_capacity(rules.len());
        let mut active_rules = Vec::with_capacity(rules.len());
        for (idx, (cls, rule)) in rules.iter().enumerate() {
            tag_names.push(cls.clone());
            if let Rule::Regex(ref rr) = rule {
                if !rr.never_matches {
                    active_rules.push((idx, rr));
                }
            }
        }
        let matcher = CompiledMatcher::build(active_rules);
        Self {
            tag_names,
            matcher,
            memo: Mutex::new(LruCache::new(
                NonZeroUsize::new(CROSS_QUERY_MEMO_CAPACITY).unwrap(),
            )),
        }
    }

    fn evaluate(&self, event: &Event) -> serde_json::Value {
        let matched = self.matcher.all_matches(event);
        if matched.is_empty() {
            return serde_json::Value::Array(Vec::new());
        }
        let mut tags: Vec<&str> = matched
            .into_iter()
            .map(|idx| self.tag_names[idx].as_str())
            .collect();
        tags.sort_unstable();
        tags.dedup();
        serde_json::Value::Array(
            tags.into_iter()
                .map(|t| serde_json::Value::String(t.to_string()))
                .collect(),
        )
    }
}

fn get_or_compile_category_plan(rules: &[CategoryRule]) -> Arc<CompiledCategoryPlan> {
    if rules
        .iter()
        .any(|r| matches!(&r.rule, Rule::Regex(rr) if rr.opaque_builder))
    {
        return Arc::new(CompiledCategoryPlan::compile(rules));
    }
    let key = PlanKey::from_category_rules(rules);
    let cache = CATEGORY_PLAN_CACHE.get_or_init(|| {
        Mutex::new(LruCache::new(
            NonZeroUsize::new(PLAN_CACHE_CAPACITY).unwrap(),
        ))
    });
    let mut guard = cache.lock().unwrap();
    if let Some(plan) = guard.get(&key) {
        return Arc::clone(plan);
    }
    // Release the global lock while compiling RegexSet automata.
    drop(guard);
    let plan = Arc::new(CompiledCategoryPlan::compile(rules));
    let mut guard = cache.lock().unwrap();
    guard.put(key, Arc::clone(&plan));
    plan
}

fn get_or_compile_tag_plan(rules: &[(String, Rule)]) -> Arc<CompiledTagPlan> {
    if rules
        .iter()
        .any(|(_, r)| matches!(r, Rule::Regex(rr) if rr.opaque_builder))
    {
        return Arc::new(CompiledTagPlan::compile(rules));
    }
    let key = PlanKey::from_tag_rules(rules);
    let cache = TAG_PLAN_CACHE.get_or_init(|| {
        Mutex::new(LruCache::new(
            NonZeroUsize::new(PLAN_CACHE_CAPACITY).unwrap(),
        ))
    });
    let mut guard = cache.lock().unwrap();
    if let Some(plan) = guard.get(&key) {
        return Arc::clone(plan);
    }
    drop(guard);
    let plan = Arc::new(CompiledTagPlan::compile(rules));
    let mut guard = cache.lock().unwrap();
    guard.put(key, Arc::clone(&plan));
    plan
}

/// Encode all string-valued entries of `event.data` into a reusable buffer as a
/// collision-free length-prefixed byte key. Non-string values can never match any
/// `RegexRule`, so omitting them improves cache hit rate without altering semantics.
fn fill_event_string_key(buf: &mut Vec<u8>, data: &serde_json::Map<String, serde_json::Value>) {
    buf.clear();
    for (k, v) in data {
        if let Some(s) = v.as_str() {
            buf.extend_from_slice(&(k.len() as u32).to_le_bytes());
            buf.extend_from_slice(k.as_bytes());
            buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
    }
}

/// Categorizes a list of events
///
/// An event can only have one category, although the category may have a hierarchy,
/// for instance: "Work -> ActivityWatch -> aw-server-rust"
/// If multiple categories match, the highest-ranking one is chosen.
/// Ranking is the optional integer `priority` on the rule when present,
/// otherwise `depth * 10` ("the deepest one will be chosen", with room to
/// slot values between levels). Equal ranks keep the later match, matching
/// the previous depth-only `>=` comparison.
///
/// Performance:
/// 1. Linear regex rules are compiled into a cached `regex::RegexSet` multi-pattern
///    DFA per key-group (with `fancy_regex` fallback only for lookaround/backref
///    rules), evaluating hundreds of rules in a single pass per string value.
/// 2. Compiled plans and per-event classifications are cached across queries (LRU),
///    fronted by an allocation-free per-call cache keyed on length-prefixed string
///    fields instead of per-event `serde_json::to_string`.
pub fn categorize(mut events: Vec<Event>, rules: &[CategoryRule]) -> Vec<Event> {
    let plan = get_or_compile_category_plan(rules);
    let mut local_cache: HashMap<Vec<u8>, serde_json::Value> = HashMap::new();
    let mut key_buf: Vec<u8> = Vec::with_capacity(256);

    for event in &mut events {
        fill_event_string_key(&mut key_buf, &event.data);
        let category_val = if let Some(val) = local_cache.get(key_buf.as_slice()) {
            val.clone()
        } else {
            let cacheable_globally = key_buf.len() <= CROSS_QUERY_MEMO_MAX_KEY_BYTES;
            let val = if cacheable_globally {
                let mut memo = plan.memo.lock().unwrap();
                memo.get(key_buf.as_slice()).cloned()
            } else {
                None
            };
            let val = match val {
                Some(hit) => hit,
                None => {
                    let computed = plan.evaluate(event);
                    if cacheable_globally {
                        let mut memo = plan.memo.lock().unwrap();
                        memo.put(key_buf.clone(), computed.clone());
                    }
                    computed
                }
            };
            local_cache.insert(key_buf.clone(), val.clone());
            val
        };
        event.data.insert("$category".into(), category_val);
    }
    events
}

/// Tags a list of events
///
/// An event can have many tags (as opposed to only one category) which will be put into the `$tags` key of
/// the event data object.
pub fn tag(mut events: Vec<Event>, rules: &[(String, Rule)]) -> Vec<Event> {
    let plan = get_or_compile_tag_plan(rules);
    let mut local_cache: HashMap<Vec<u8>, serde_json::Value> = HashMap::new();
    let mut key_buf: Vec<u8> = Vec::with_capacity(256);

    for event in &mut events {
        fill_event_string_key(&mut key_buf, &event.data);
        let tags_val = if let Some(val) = local_cache.get(key_buf.as_slice()) {
            val.clone()
        } else {
            let cacheable_globally = key_buf.len() <= CROSS_QUERY_MEMO_MAX_KEY_BYTES;
            let val = if cacheable_globally {
                let mut memo = plan.memo.lock().unwrap();
                memo.get(key_buf.as_slice()).cloned()
            } else {
                None
            };
            let val = match val {
                Some(hit) => hit,
                None => {
                    let computed = plan.evaluate(event);
                    if cacheable_globally {
                        let mut memo = plan.memo.lock().unwrap();
                        memo.put(key_buf.clone(), computed.clone());
                    }
                    computed
                }
            };
            local_cache.insert(key_buf.clone(), val.clone());
            val
        };
        event.data.insert("$tags".into(), tags_val);
    }
    events
}

fn _effective_rank(category: &[String], priority: Option<i64>) -> i64 {
    // Integer-only. Default is depth * 10 so explicit priorities can slot
    // between nesting levels (depth 1 → 10, depth 2 → 20). Relative order of
    // unprioritized rules is unchanged.
    // https://github.com/ActivityWatch/aw-server-rust/pull/663#issuecomment-5481349757
    priority.unwrap_or((category.len() as i64) * 10)
}

#[cfg(test)]
fn rule_matches(rule: &impl RuleTrait, event: &Event) -> bool {
    rule.matches(event, &MatchValues::from_event(event))
}

#[test]
fn test_rule() {
    let mut e_match = Event::default();
    e_match
        .data
        .insert("test".into(), serde_json::json!("just a test"));

    let mut e_no_match = Event::default();
    e_no_match
        .data
        .insert("nonono".into(), serde_json::json!("no match!"));

    let rule_from_regex = Rule::from(Regex::new("test").unwrap());
    let rule_from_new = Rule::Regex(RegexRule::new("test", false, None).unwrap());
    let rule_none = Rule::None;
    assert!(rule_matches(&rule_from_regex, &e_match));
    assert!(rule_matches(&rule_from_new, &e_match));
    assert!(!rule_matches(&rule_from_regex, &e_no_match));
    assert!(!rule_matches(&rule_from_new, &e_no_match));

    assert!(!rule_matches(&rule_none, &e_match));
}

#[test]
fn test_rule_lookahead() {
    // Originally requested by a user here, to match aw-server-python: https://canary.discord.com/channels/755040852727955476/755334543891759194/994291987878522961
    let mut e_match = Event::default();
    e_match
        .data
        .insert("test".into(), serde_json::json!("testing lookahead"));

    let rule_from_regex = Rule::from(Regex::new("testing (?!lookahead)").unwrap());
    assert!(!rule_matches(&rule_from_regex, &e_match));
}

#[test]
fn test_rule_select_keys() {
    let mut event = Event::default();
    event
        .data
        .insert("app".into(), serde_json::json!("terminal"));
    event
        .data
        .insert("title".into(), serde_json::json!("just a test"));
    event.data.insert("pid".into(), serde_json::json!(123));

    let title_only =
        Rule::Regex(RegexRule::new("test", false, Some(vec!["title".into()])).unwrap());
    let app_only = Rule::Regex(RegexRule::new("test", false, Some(vec!["app".into()])).unwrap());
    let missing_key =
        Rule::Regex(RegexRule::new("test", false, Some(vec!["missing".into()])).unwrap());
    let non_string_key =
        Rule::Regex(RegexRule::new("123", false, Some(vec!["pid".into()])).unwrap());

    assert!(rule_matches(&title_only, &event));
    assert!(!rule_matches(&app_only, &event));
    assert!(!rule_matches(&missing_key, &event));
    assert!(!rule_matches(&non_string_key, &event));
}

#[test]
fn test_rule_select_keys_empty_list() {
    // An empty select_keys list should return an error rather than
    // silently producing a rule that never matches anything.
    let result = RegexRule::new("test", false, Some(vec![]));
    assert!(result.is_err());
}

#[test]
fn test_empty_regex_never_matches() {
    // An empty pattern compiles to a match-all regex in fancy_regex. aw-core's
    // Python `Rule` deliberately never matches on an empty regex (it would
    // "erroneously match everything"); aw-server-rust must agree, or the two
    // servers categorize the same rule set differently.
    let mut event = Event::default();
    event
        .data
        .insert("test".into(), serde_json::json!("just a test"));

    let no_select_keys = Rule::Regex(RegexRule::new("", false, None).unwrap());
    assert!(!rule_matches(&no_select_keys, &event));

    let with_select_keys =
        Rule::Regex(RegexRule::new("", false, Some(vec!["test".into()])).unwrap());
    assert!(!rule_matches(&with_select_keys, &event));

    // The public `Rule::from(Regex)` conversion must not bypass the guard:
    // `Regex::new("")` compiles to a match-all regex, so the derived flag has
    // to come from the source pattern, not default to `false`.
    let via_from = Rule::from(Regex::new("").unwrap());
    assert!(!rule_matches(&via_from, &event));

    // Also verify it never matches via the public `categorize` entry point.
    let events = categorize(
        vec![event],
        &[CategoryRule::new(
            vec!["Everything".into()],
            Rule::Regex(RegexRule::new("", false, None).unwrap()),
        )],
    );
    assert_eq!(
        category_of(&events),
        &serde_json::json!(vec!["Uncategorized"])
    );
}
#[test]
fn test_categorize() {
    let mut e = Event::default();
    e.data
        .insert("test".into(), serde_json::json!("just a test"));

    let mut events = vec![e];
    let rules: Vec<CategoryRule> = vec![
        CategoryRule::new(
            vec!["Test".into()],
            Rule::from(Regex::new(r"test").unwrap()),
        ),
        CategoryRule::new(
            vec!["Test".into(), "Subtest".into()],
            Rule::from(Regex::new(r"test").unwrap()),
        ),
        CategoryRule::new(
            vec!["Other".into()],
            Rule::from(Regex::new(r"nonmatching").unwrap()),
        ),
    ];
    events = categorize(events, &rules);

    assert_eq!(events.len(), 1);
    assert_eq!(
        events.first().unwrap().data.get("$category").unwrap(),
        &serde_json::json!(vec!["Test", "Subtest"])
    );
}

#[test]
fn test_categorize_uncategorized() {
    // Checks that the category correctly becomes uncategorized when no category matches
    let mut e = Event::default();
    e.data
        .insert("test".into(), serde_json::json!("just a test"));

    let mut events = vec![e];
    let rules: Vec<CategoryRule> = vec![CategoryRule::new(
        vec!["Non-matching".into(), "test".into()],
        Rule::from(Regex::new(r"not going to match").unwrap()),
    )];
    events = categorize(events, &rules);

    assert_eq!(events.len(), 1);
    assert_eq!(
        events.first().unwrap().data.get("$category").unwrap(),
        &serde_json::json!(vec!["Uncategorized"])
    );
}

#[cfg(test)]
fn event_with_data(value: &str) -> Event {
    let mut e = Event::default();
    e.data.insert("test".into(), serde_json::json!(value));
    e
}

#[cfg(test)]
fn category_of(events: &[Event]) -> &serde_json::Value {
    events.first().unwrap().data.get("$category").unwrap()
}

#[test]
fn test_categorize_depth_wins_without_priority() {
    // Reported scenario from ActivityWatch/aw-server-rust#597: a deeper nested
    // match still beats a shallower match when neither rule sets priority.
    // Category A (depth 1) and Category B → B1 (depth 2) both match.
    let events = categorize(
        vec![event_with_data("just a test")],
        &[
            CategoryRule::new(vec!["A".into()], Rule::from(Regex::new(r"test").unwrap())),
            CategoryRule::new(
                vec!["B".into(), "B1".into()],
                Rule::from(Regex::new(r"test").unwrap()),
            ),
        ],
    );
    assert_eq!(category_of(&events), &serde_json::json!(vec!["B", "B1"]));
}

#[test]
fn test_categorize_explicit_priority_overrides_depth() {
    // The same #597 tree, but A is given a higher priority than B1's default
    // (depth 2 → 20). Organizational nesting no longer forces B1 to win.
    let events = categorize(
        vec![event_with_data("just a test")],
        &[
            CategoryRule::new(vec!["A".into()], Rule::from(Regex::new(r"test").unwrap()))
                .with_priority(25),
            CategoryRule::new(
                vec!["B".into(), "B1".into()],
                Rule::from(Regex::new(r"test").unwrap()),
            ),
        ],
    );
    assert_eq!(category_of(&events), &serde_json::json!(vec!["A"]));
}

#[test]
fn test_categorize_inter_level_priority() {
    // depth * 10 leaves integers between levels: 15 beats a depth-1 default
    // (10) but loses to a depth-2 default (20).
    let between = categorize(
        vec![event_with_data("just a test")],
        &[
            CategoryRule::new(vec!["A".into()], Rule::from(Regex::new(r"test").unwrap())),
            CategoryRule::new(vec!["A2".into()], Rule::from(Regex::new(r"test").unwrap()))
                .with_priority(15),
        ],
    );
    assert_eq!(category_of(&between), &serde_json::json!(vec!["A2"]));

    let still_loses_to_deeper = categorize(
        vec![event_with_data("just a test")],
        &[
            CategoryRule::new(vec!["A2".into()], Rule::from(Regex::new(r"test").unwrap()))
                .with_priority(15),
            CategoryRule::new(
                vec!["B".into(), "B1".into()],
                Rule::from(Regex::new(r"test").unwrap()),
            ),
        ],
    );
    assert_eq!(
        category_of(&still_loses_to_deeper),
        &serde_json::json!(vec!["B", "B1"])
    );
}

#[test]
fn test_categorize_lower_priority_loses_to_default_depth() {
    // A deep rule can also be demoted below a shallow rule's default
    // (depth * 10) by setting an explicit lower priority on the deep rule.
    let events = categorize(
        vec![event_with_data("just a test")],
        &[
            CategoryRule::new(vec!["A".into()], Rule::from(Regex::new(r"test").unwrap())),
            CategoryRule::new(
                vec!["B".into(), "B1".into()],
                Rule::from(Regex::new(r"test").unwrap()),
            )
            .with_priority(0),
        ],
    );
    assert_eq!(category_of(&events), &serde_json::json!(vec!["A"]));
}

#[test]
fn test_categorize_equal_priority_keeps_later_match() {
    // Preserve the historical `>=` later-wins rule when ranks tie.
    let events = categorize(
        vec![event_with_data("just a test")],
        &[
            CategoryRule::new(
                vec!["First".into()],
                Rule::from(Regex::new(r"test").unwrap()),
            )
            .with_priority(5),
            CategoryRule::new(
                vec!["Second".into()],
                Rule::from(Regex::new(r"test").unwrap()),
            )
            .with_priority(5),
        ],
    );
    assert_eq!(category_of(&events), &serde_json::json!(vec!["Second"]));
}

#[test]
fn test_categorize_negative_priority_still_beats_uncategorized() {
    let events = categorize(
        vec![event_with_data("just a test")],
        &[
            CategoryRule::new(vec!["Low".into()], Rule::from(Regex::new(r"test").unwrap()))
                .with_priority(-100),
        ],
    );
    assert_eq!(category_of(&events), &serde_json::json!(vec!["Low"]));
}

#[test]
fn test_categorize_empty_category_keeps_uncategorized() {
    // Empty path used to lose to Uncategorized (depth 0 < 1). The MIN-rank
    // sentinel must not let it replace the fallback.
    let events = categorize(
        vec![event_with_data("just a test")],
        &[CategoryRule::new(
            vec![],
            Rule::from(Regex::new(r"test").unwrap()),
        )],
    );
    assert_eq!(
        category_of(&events),
        &serde_json::json!(vec!["Uncategorized"])
    );
}

#[test]
fn test_categorize_cache_correctness() {
    // Verifies that the deduplication cache produces the same result as
    // per-event categorization when many events share the same data.
    let mut base = Event::default();
    base.data.insert("app".into(), serde_json::json!("firefox"));
    base.data
        .insert("title".into(), serde_json::json!("GitHub"));

    let mut other = Event::default();
    other
        .data
        .insert("app".into(), serde_json::json!("terminal"));
    other.data.insert("title".into(), serde_json::json!("bash"));

    // 50 events with same data, then 1 different event, then 50 more same
    let mut events: Vec<Event> = std::iter::repeat_n(base.clone(), 50)
        .chain(std::iter::once(other.clone()))
        .chain(std::iter::repeat_n(base.clone(), 50))
        .collect();

    let rules: Vec<CategoryRule> = vec![
        CategoryRule::new(
            vec!["Browser".into()],
            Rule::Regex(RegexRule::new("firefox", true, Some(vec!["app".into()])).unwrap()),
        ),
        CategoryRule::new(
            vec!["Terminal".into()],
            Rule::Regex(RegexRule::new("terminal", true, Some(vec!["app".into()])).unwrap()),
        ),
    ];

    events = categorize(events, &rules);

    assert_eq!(events.len(), 101);
    // All firefox events → Browser
    for e in events.iter().take(50) {
        assert_eq!(
            e.data.get("$category").unwrap(),
            &serde_json::json!(vec!["Browser"])
        );
    }
    // The single terminal event → Terminal
    assert_eq!(
        events[50].data.get("$category").unwrap(),
        &serde_json::json!(vec!["Terminal"])
    );
    // Remaining firefox events → Browser (cache hit path)
    for e in events.iter().skip(51) {
        assert_eq!(
            e.data.get("$category").unwrap(),
            &serde_json::json!(vec!["Browser"])
        );
    }
}

#[test]
fn test_tag() {
    let mut e = Event::default();
    e.data
        .insert("test".into(), serde_json::json!("just a test"));

    let mut events = vec![e];
    let rules: Vec<(String, Rule)> = vec![
        ("test".into(), Rule::from(Regex::new(r"test").unwrap())),
        ("test-2".into(), Rule::from(Regex::new(r"test").unwrap())),
        (
            "nomatch".into(),
            Rule::from(Regex::new(r"nomatch").unwrap()),
        ),
    ];
    events = tag(events, &rules);

    assert_eq!(events.len(), 1);

    let event = events.first().unwrap();
    let tags = event.data.get("$tags").unwrap();
    assert_eq!(tags, &serde_json::json!(vec!["test", "test-2"]));
}

/// Verify that syntactically invalid regex patterns are rejected by RegexRule::new()
/// rather than panicking or silently succeeding.
///
/// Note: fancy_regex supports possessive quantifiers (e.g. `++`, `**`) which standard
/// Python `re` does not. The original ActivityWatch#1340 bug (`Notepad++` → 500 error)
/// only affected the Python aw-server; in aw-server-rust `Notepad++` is a valid
/// possessive quantifier and is accepted. Users wanting a literal `+` must escape it:
/// `Notepad\+\+`.
#[test]
fn test_invalid_regex_patterns_are_rejected() {
    let invalid_patterns = [
        "***",       // no target for first `*` quantifier
        "???",       // no target for first `?` quantifier
        "[unclosed", // unclosed character class
        "(",         // unclosed group
        "(?P<name",  // malformed named capturing group
        "\\",        // lone backslash (incomplete escape sequence)
        "(?i",       // incomplete flag group (no closing parenthesis)
    ];
    for pattern in &invalid_patterns {
        let result = RegexRule::new(pattern, false, None);
        assert!(
            result.is_err(),
            "Expected pattern {:?} to be rejected as invalid regex, but it was accepted",
            pattern
        );
    }
}

/// Verify that valid patterns — including possessive quantifiers and lookaheads — are
/// accepted. These cover the correct workaround for ActivityWatch#1340 and other
/// patterns users commonly write.
#[test]
fn test_valid_regex_patterns_are_accepted() {
    let valid_patterns = [
        r"Notepad\+\+", // literal `+` match — correct workaround for #1340
        "Notepad++",    // possessive quantifier (valid in fancy_regex, unlike Python re)
        r"test.*value",
        r"(?i)case.insensitive",
        r"^start",
        r"end$",
        r"\d+",
        r"[a-z]+",
        r"(group1|group2)",
        r"look(?=ahead)",
        r"look(?!ahead)",
    ];
    for pattern in &valid_patterns {
        let result = RegexRule::new(pattern, false, None);
        assert!(
            result.is_ok(),
            "Expected pattern {:?} to be accepted as valid regex, but it was rejected: {:?}",
            pattern,
            result.err()
        );
    }
}

/// Deterministic xorshift RNG, so the randomized equivalence test below is
/// reproducible without adding a `rand` dependency.
#[cfg(test)]
struct Rng(u64);

#[cfg(test)]
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Independent old-style matching for the test oracle: deliberately does NOT
/// use the shared `MatchValues` extraction or `RuleTrait::matches`, so a
/// regression in that path cannot make both sides of the equivalence test
/// agree on the same wrong answer.
#[cfg(test)]
fn naive_rule_matches(rule: &Rule, event: &Event) -> bool {
    match rule {
        Rule::None => false,
        Rule::Regex(r) => {
            if r.never_matches {
                return false;
            }
            let matches_value = |v: &serde_json::Value| {
                v.as_str()
                    .map(|s| r.regex.is_match(s).unwrap_or(false))
                    .unwrap_or(false)
            };
            match &r.select_keys {
                Some(keys) => keys
                    .iter()
                    .filter_map(|key| event.data.get(key))
                    .any(matches_value),
                None => event.data.values().any(matches_value),
            }
        }
    }
}

/// The previous best-of-all implementation, kept as the reference oracle for
/// the randomized equivalence test.
#[cfg(test)]
fn naive_pick_category(event: &Event, rules: &[CategoryRule]) -> Vec<String> {
    let mut category: Vec<String> = vec!["Uncategorized".into()];
    let mut rank = i64::MIN;
    for class in rules {
        if class.category.is_empty() {
            continue;
        }
        if naive_rule_matches(&class.rule, event) {
            let item_rank = _effective_rank(&class.category, class.priority);
            if item_rank >= rank {
                category = class.category.clone();
                rank = item_rank;
            }
        }
    }
    category
}

#[test]
fn test_categorize_matches_naive_best_of_all() {
    // Randomized cross-check: the dual-engine RegexSet + fancy fallback + rank-ordered
    // early exit must select exactly the category the old best-of-all (`>=`, later-wins)
    // loop selected — including ties, explicit priorities, empty paths, `select_keys`,
    // `ignore_case`, `Rule::None`, and lookahead (fancy-only) patterns.
    const PATTERNS: [&str; 8] = [
        "firefox",
        "chrome",
        "^term",
        "code$",
        "note|slack",
        "no-match-xyz",
        "fire(?!fox-blocked)",
        "",
    ];
    const KEYS: [&str; 3] = ["app", "title", "pid"];

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..200 {
        let rule_count = 1 + rng.below(12) as usize;
        let mut rules: Vec<CategoryRule> = Vec::with_capacity(rule_count);
        for _ in 0..rule_count {
            let rule = if rng.below(10) == 0 {
                Rule::None
            } else {
                let pattern = PATTERNS[rng.below(PATTERNS.len() as u64) as usize];
                let ignore_case = rng.below(2) == 0;
                let select_keys = if rng.below(2) == 0 {
                    None
                } else {
                    Some(vec![KEYS[rng.below(KEYS.len() as u64) as usize].to_string()])
                };
                Rule::Regex(RegexRule::new(pattern, ignore_case, select_keys).unwrap())
            };
            let depth = 1 + rng.below(3) as usize;
            let category: Vec<String> = (0..depth).map(|i| format!("Cat{case}_{i}")).collect();
            let mut cr = CategoryRule::new(category, rule);
            // Mix unprioritized rules (depth * 10) with explicit priorities,
            // deliberately including values that collide (ties).
            if rng.below(2) == 0 {
                cr = cr.with_priority(rng.below(41) as i64 - 10);
            }
            rules.push(cr);
        }

        let event_count = 1 + rng.below(10) as usize;
        let events: Vec<Event> = (0..event_count)
            .map(|_| {
                let mut e = Event::default();
                for key in KEYS {
                    if rng.below(3) == 0 {
                        continue; // sometimes omit a key
                    }
                    let value = if key == "pid" {
                        serde_json::json!(rng.below(1000))
                    } else {
                        serde_json::json!(PATTERNS[rng.below(PATTERNS.len() as u64) as usize])
                    };
                    e.data.insert(key.into(), value);
                }
                e
            })
            .collect();

        let expected: Vec<Vec<String>> = events
            .iter()
            .map(|e| naive_pick_category(e, &rules))
            .collect();
        let actual: Vec<Vec<String>> = categorize(events.clone(), &rules)
            .iter()
            .map(|e| {
                serde_json::from_value(e.data.get("$category").unwrap().clone())
                    .expect("$category must be a category array")
            })
            .collect();

        assert_eq!(
            actual, expected,
            "case {case}: rank-ordered pick diverged from best-of-all"
        );
    }
}

#[test]
fn test_tag_matches_naive_oracle() {
    const PATTERNS: [&str; 7] = [
        "firefox",
        "chrome",
        "^term",
        "code$",
        "note|slack",
        "fire(?!blocked)",
        "",
    ];
    const KEYS: [&str; 3] = ["app", "title", "pid"];

    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for case in 0..100 {
        let rule_count = 1 + rng.below(12) as usize;
        let mut rules: Vec<(String, Rule)> = Vec::with_capacity(rule_count);
        for i in 0..rule_count {
            let rule = if rng.below(8) == 0 {
                Rule::None
            } else {
                let pattern = PATTERNS[rng.below(PATTERNS.len() as u64) as usize];
                let ignore_case = rng.below(2) == 0;
                let select_keys = if rng.below(2) == 0 {
                    None
                } else {
                    Some(vec![KEYS[rng.below(KEYS.len() as u64) as usize].to_string()])
                };
                Rule::Regex(RegexRule::new(pattern, ignore_case, select_keys).unwrap())
            };
            rules.push((format!("tag_{}", i % 5), rule));
        }

        let events: Vec<Event> = (0..8)
            .map(|_| {
                let mut e = Event::default();
                for key in KEYS {
                    if rng.below(3) == 0 {
                        continue;
                    }
                    let value = if key == "pid" {
                        serde_json::json!(rng.below(100))
                    } else {
                        serde_json::json!(PATTERNS[rng.below(PATTERNS.len() as u64) as usize])
                    };
                    e.data.insert(key.into(), value);
                }
                e
            })
            .collect();

        let expected: Vec<Vec<String>> = events
            .iter()
            .map(|e| {
                let mut t: Vec<String> = rules
                    .iter()
                    .filter(|(_, r)| naive_rule_matches(r, e))
                    .map(|(name, _)| name.clone())
                    .collect();
                t.sort_unstable();
                t.dedup();
                t
            })
            .collect();

        let actual: Vec<Vec<String>> = tag(events.clone(), &rules)
            .iter()
            .map(|e| {
                serde_json::from_value(e.data.get("$tags").unwrap().clone())
                    .expect("$tags must be a string array")
            })
            .collect();

        assert_eq!(
            actual, expected,
            "case {case}: tag diverged from naive oracle"
        );
    }
}

#[test]
fn test_possessive_quantifiers_match_fancy_regex_semantics() {
    let patterns = [
        r"^a++a$",
        r"^a*+a$",
        r"^a?+a$",
        r"^a{1,2}+a$",
        r"(?x)^a+ +a$",
        "(?x)# [\n^a++a$",
        r"(?i)^x#a++a$",
        r"(?i)^#xa++a$",
        r"(?x)(?-x)^#a++a$",
        "(?x:# [\n)^#a++a$",
    ];
    let inputs = ["a", "aa", "aaa", "ab", "x#aa", "#xaa", "#aa"];

    for pat in patterns {
        let re = Regex::new(pat).unwrap();
        let rules_from_new = vec![CategoryRule::new(
            vec!["Possessive".to_string()],
            Rule::Regex(RegexRule::new(pat, false, None).unwrap()),
        )];
        let rules_from_regex = vec![CategoryRule::new(
            vec!["Possessive".to_string()],
            Rule::from(re.clone()),
        )];
        let tag_rules_from_new = vec![(
            "possessive".to_string(),
            Rule::Regex(RegexRule::new(pat, false, None).unwrap()),
        )];
        let tag_rules_from_regex = vec![("possessive".to_string(), Rule::from(re.clone()))];

        for text in inputs {
            let expected_match = re.is_match(text).unwrap();
            let mut e = Event::default();
            e.data
                .insert("title".into(), serde_json::Value::String(text.into()));

            for (label, rules) in [
                ("RegexRule::new", &rules_from_new),
                ("Rule::from(Regex)", &rules_from_regex),
            ] {
                let out = categorize(vec![e.clone()], rules);
                let expected_cat = if expected_match {
                    serde_json::json!(["Possessive"])
                } else {
                    serde_json::json!(["Uncategorized"])
                };
                assert_eq!(
                    out[0].data.get("$category").unwrap(),
                    &expected_cat,
                    "categorize mismatch for {label} pattern {pat:?} on {text:?}"
                );
            }

            for (label, rules) in [
                ("RegexRule::new", &tag_rules_from_new),
                ("Rule::from(Regex)", &tag_rules_from_regex),
            ] {
                let out = tag(vec![e.clone()], rules);
                let expected_tags = if expected_match {
                    serde_json::json!(["possessive"])
                } else {
                    serde_json::json!([])
                };
                assert_eq!(
                    out[0].data.get("$tags").unwrap(),
                    &expected_tags,
                    "tag mismatch for {label} pattern {pat:?} on {text:?}"
                );
            }
        }
    }
}

#[test]
fn test_from_regex_preserves_builder_flags_and_isolates_plan_cache() {
    let case_sensitive = Regex::new("firefox").unwrap();
    let case_insensitive = RegexBuilder::new("firefox")
        .case_insensitive(true)
        .build()
        .unwrap();

    let mut ev = Event::default();
    ev.data
        .insert("app".into(), serde_json::Value::String("Firefox".into()));

    let cs_cat = vec![CategoryRule::new(
        vec!["Browser".to_string()],
        Rule::from(case_sensitive.clone()),
    )];
    let ci_cat = vec![CategoryRule::new(
        vec!["Browser".to_string()],
        Rule::from(case_insensitive.clone()),
    )];

    assert_eq!(
        categorize(vec![ev.clone()], &cs_cat)[0]
            .data
            .get("$category")
            .unwrap(),
        &serde_json::json!(["Uncategorized"])
    );
    assert_eq!(
        categorize(vec![ev.clone()], &ci_cat)[0]
            .data
            .get("$category")
            .unwrap(),
        &serde_json::json!(["Browser"])
    );
    // Re-running case-sensitive after case-insensitive must still not match.
    assert_eq!(
        categorize(vec![ev.clone()], &cs_cat)[0]
            .data
            .get("$category")
            .unwrap(),
        &serde_json::json!(["Uncategorized"])
    );

    let cs_tag = vec![("browser".to_string(), Rule::from(case_sensitive))];
    let ci_tag = vec![("browser".to_string(), Rule::from(case_insensitive))];
    assert_eq!(
        tag(vec![ev.clone()], &cs_tag)[0].data.get("$tags").unwrap(),
        &serde_json::json!([])
    );
    assert_eq!(
        tag(vec![ev.clone()], &ci_tag)[0].data.get("$tags").unwrap(),
        &serde_json::json!(["browser"])
    );
}
