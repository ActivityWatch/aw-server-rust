use std::collections::{BTreeMap, HashMap};
use std::fmt;

use super::functions;
use super::QueryError;
use aw_models::Event;
use aw_transform::classify::{CategoryRule, LogicalOperator, LogicalRule, RegexRule, Rule};

use serde::{Serialize, Serializer};
use serde_json::value::Value;
use serde_json::Number;

// TODO: greater/less comparisons

#[derive(Clone, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum DataType {
    None(),
    Bool(bool),
    Number(f64),
    String(String),
    Event(Event),
    List(Vec<DataType>),
    #[serde(serialize_with = "serialize_dict_sorted")]
    Dict(HashMap<String, DataType>),
    #[serde(serialize_with = "serialize_function")]
    Function(String, functions::QueryFn),
    #[serde(serialize_with = "serialize_function")]
    ReadOnlyFunction(String, functions::ReadOnlyQueryFn),
}

// Query results are serialized straight to the response body, so HashMap
// iteration order would leak into the output. Sort keys to keep responses
// deterministic (and identical to the previous serde_json::Value round-trip).
fn serialize_dict_sorted<S>(
    dict: &HashMap<String, DataType>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let sorted: BTreeMap<&String, &DataType> = dict.iter().collect();
    sorted.serialize(serializer)
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn serialize_function<S, F>(_element: &str, _fun: &F, _serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    Err(serde::ser::Error::custom(
        "Query function cannot be serialized; call it instead",
    ))
}

// Needed because of a limitation in rust where you cannot derive(Debug) on a
// enum which has a fn with reference parameters which our QueryFn has
// https://stackoverflow.com/questions/53380040/function-pointer-with-a-reference-argument-cannot-derive-debug
impl fmt::Debug for DataType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            DataType::None() => write!(f, "None()"),
            DataType::Bool(b) => write!(f, "Bool({b})"),
            DataType::Number(n) => write!(f, "Number({n})"),
            DataType::String(s) => write!(f, "String({s})"),
            DataType::Event(e) => write!(f, "Event({e:?})"),
            DataType::List(l) => write!(f, "List({l:?})"),
            DataType::Dict(d) => write!(f, "Dict({d:?})"),
            DataType::Function(name, _fun) => write!(f, "Function({name})"),
            DataType::ReadOnlyFunction(name, _fun) => write!(f, "Function({name})"),
        }
    }
}

impl DataType {
    /// Short description of the value's type for error messages. Unlike Debug, it
    /// never includes the contents, which for event lists can be very large.
    pub fn describe(&self) -> String {
        match self {
            DataType::None() => "None".to_string(),
            DataType::Bool(_) => "Bool".to_string(),
            DataType::Number(_) => "Number".to_string(),
            DataType::String(_) => "String".to_string(),
            DataType::Event(_) => "Event".to_string(),
            DataType::List(l) if l.len() == 1 => "List of 1 item".to_string(),
            DataType::List(l) => format!("List of {} items", l.len()),
            DataType::Dict(d) if d.len() == 1 => "Dict of 1 entry".to_string(),
            DataType::Dict(d) => format!("Dict of {} entries", d.len()),
            DataType::Function(name, _) | DataType::ReadOnlyFunction(name, _) => {
                format!("Function({name})")
            }
        }
    }
}

/* Like eq, but raises an error when comparing between different types.
 * Should be used as often as possible */
impl DataType {
    pub fn query_eq(&self, other: &DataType) -> Result<bool, QueryError> {
        match (self, other) {
            // TODO: Comparisons of bool == num, bool == str
            // None is equal to itself, matching the PartialEq impl below.
            (DataType::None(), DataType::None()) => Ok(true),
            (DataType::Bool(b1), DataType::Bool(b2)) => Ok(b1 == b2),
            (DataType::Number(n1), DataType::Number(n2)) => Ok(n1 == n2),
            (DataType::String(s1), DataType::String(s2)) => Ok(s1 == s2),
            (DataType::Event(e1), DataType::Event(e2)) => Ok(e1 == e2),
            (DataType::List(l1), DataType::List(l2)) => Ok(l1 == l2),
            (DataType::Dict(d1), DataType::Dict(d2)) => Ok(d1 == d2),
            // We do not care about comparing functions
            _ => Err(QueryError::InvalidType(format!(
                "Cannot compare values of different types {} and {}",
                self.describe(),
                other.describe()
            ))),
        }
    }
}

/* Required for query_eq when comparing two dicts */
impl PartialEq for DataType {
    fn eq(&self, other: &DataType) -> bool {
        match (self, other) {
            (DataType::None(), DataType::None()) => true,
            // TODO: Comparisons of bool == num, bool == str
            (DataType::Bool(b1), DataType::Bool(b2)) => b1 == b2,
            (DataType::Number(n1), DataType::Number(n2)) => n1 == n2,
            (DataType::String(s1), DataType::String(s2)) => s1 == s2,
            (DataType::Event(e1), DataType::Event(e2)) => e1 == e2,
            (DataType::List(l1), DataType::List(l2)) => l1 == l2,
            (DataType::Dict(d1), DataType::Dict(d2)) => d1 == d2,
            // We do not care about comparing functions
            _ => false,
        }
    }
}

/* Conversions out of DataType.
 *
 * The by-value impls move the contained data out and are what query functions
 * should use, since functions own their argument vector. The by-ref impls
 * delegate via a clone and only exist for callers that cannot give up
 * ownership — going through them deep-copies every contained event. */

impl TryFrom<DataType> for Vec<DataType> {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        match value {
            DataType::List(s) => Ok(s),
            invalid_type => Err(QueryError::InvalidFunctionParameters(format!(
                "Expected function parameter of type List, got {}",
                invalid_type.describe()
            ))),
        }
    }
}

impl TryFrom<&DataType> for Vec<DataType> {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

impl TryFrom<DataType> for String {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        match value {
            DataType::String(s) => Ok(s),
            invalid_type => Err(QueryError::InvalidFunctionParameters(format!(
                "Expected function parameter of type String, list contains {}",
                invalid_type.describe()
            ))),
        }
    }
}

impl TryFrom<&DataType> for String {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

impl TryFrom<DataType> for Vec<String> {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        let tagged_strings: Vec<DataType> = value.try_into()?;
        let mut strings = Vec::with_capacity(tagged_strings.len());
        for string in tagged_strings {
            strings.push(string.try_into()?);
        }
        Ok(strings)
    }
}

impl TryFrom<&DataType> for Vec<String> {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

impl TryFrom<DataType> for Vec<Event> {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        let tagged_events: Vec<DataType> = value.try_into()?;
        let mut events = Vec::with_capacity(tagged_events.len());
        for event in tagged_events {
            match event {
                DataType::Event(e) => events.push(e),
                invalid_type => {
                    return Err(QueryError::InvalidFunctionParameters(format!(
                        "Expected function parameter of type List of Events, list contains {}",
                        invalid_type.describe()
                    )))
                }
            }
        }
        Ok(events)
    }
}

impl TryFrom<&DataType> for Vec<Event> {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

impl TryFrom<&DataType> for Vec<(String, Rule)> {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

impl TryFrom<DataType> for Vec<(String, Rule)> {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        let tagged_lists: Vec<DataType> = value.try_into()?;
        let mut lists: Vec<(String, Rule)> = Vec::with_capacity(tagged_lists.len());
        for list in tagged_lists {
            match list {
                DataType::List(ref l) => {
                    let tag: String = match l.first() {
                        Some(tag) => tag.try_into()?,
                        None => return Err(QueryError::InvalidFunctionParameters(
                            format!("Expected function parameter of type list of (tag, rule) tuples, got {}", list.describe())))
                    };
                    let rule: Rule = match l.get(1) {
                        Some(rule) => rule.try_into()?,
                        None => return Err(QueryError::InvalidFunctionParameters(
                            format!("Expected function parameter of type list of (tag, rule) tuples, got {}", list.describe())))
                    };
                    lists.push((tag, rule));
                }
                ref invalid_type => {
                    return Err(QueryError::InvalidFunctionParameters(format!(
                        "Expected function parameter of type list of (tag, rule) tuples, got {}",
                        invalid_type.describe()
                    )))
                }
            }
        }
        Ok(lists)
    }
}

impl TryFrom<&DataType> for Vec<CategoryRule> {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

fn parse_optional_priority(rule: &DataType) -> Result<Option<i64>, QueryError> {
    let obj = match rule {
        DataType::Dict(dict) => dict,
        _ => return Ok(None),
    };
    let val = match obj.get("priority").or_else(|| obj.get("weight")) {
        Some(v) => v,
        None => return Ok(None),
    };
    match val {
        DataType::Number(n) => {
            if !n.is_finite() {
                return Err(QueryError::InvalidFunctionParameters(
                    "priority/weight must be a finite integer".to_string(),
                ));
            }
            let as_int = *n as i64;
            if (as_int as f64) != *n {
                return Err(QueryError::InvalidFunctionParameters(
                    "priority/weight must be an integer".to_string(),
                ));
            }
            Ok(Some(as_int))
        }
        _ => Err(QueryError::InvalidFunctionParameters(
            "priority/weight must be an integer".to_string(),
        )),
    }
}

impl TryFrom<DataType> for Vec<CategoryRule> {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        let tagged_lists: Vec<DataType> = value.try_into()?;
        let mut lists: Vec<CategoryRule> = Vec::with_capacity(tagged_lists.len());
        for list in tagged_lists {
            match list {
                DataType::List(ref l) => {
                    let category: Vec<String> = match l.first() {
                        Some(category) => category.try_into()?,
                        None => return Err(QueryError::InvalidFunctionParameters(
                            format!("Expected function parameter of type list of (category, rule) tuples, got {}", list.describe())))
                    };
                    let rule_data = match l.get(1) {
                        Some(rule) => rule,
                        None => return Err(QueryError::InvalidFunctionParameters(
                            format!("Expected function parameter of type list of (category, rule) tuples, got {}", list.describe())))
                    };
                    let priority = parse_optional_priority(rule_data)?;
                    let rule: Rule = rule_data.try_into()?;
                    lists.push(CategoryRule {
                        category,
                        rule,
                        priority,
                    });
                }
                ref invalid_type => {
                    return Err(QueryError::InvalidFunctionParameters(format!(
                    "Expected function parameter of type list of (category, rule) tuples, got {}",
                    invalid_type.describe()
                )))
                }
            }
        }
        Ok(lists)
    }
}

impl TryFrom<&DataType> for f64 {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        match value {
            DataType::Number(f) => Ok(*f),
            invalid_type => Err(QueryError::InvalidFunctionParameters(format!(
                "Expected function parameter of type Number, got {}",
                invalid_type.describe()
            ))),
        }
    }
}

impl TryFrom<DataType> for f64 {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        (&value).try_into()
    }
}

impl TryFrom<&DataType> for usize {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        let f: f64 = value.try_into()?;
        Ok(f as usize)
    }
}

impl TryFrom<DataType> for usize {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        (&value).try_into()
    }
}

impl DataType {
    /// Whether this value is, or contains, a function. Functions can't be serialized,
    /// so such a value can't be returned from a query.
    pub(crate) fn contains_function(&self) -> bool {
        match self {
            DataType::Function(..) | DataType::ReadOnlyFunction(..) => true,
            DataType::List(l) => l.iter().any(DataType::contains_function),
            DataType::Dict(d) => d.values().any(DataType::contains_function),
            _ => false,
        }
    }
}

impl TryFrom<DataType> for Value {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        match value {
            DataType::None() => Ok(Value::Null),
            DataType::Bool(b) => Ok(Value::Bool(b)),
            DataType::Number(n) => Number::from_f64(n)
                .map(Value::Number)
                .ok_or_else(|| QueryError::InvalidType(format!("Number {n} is not finite"))),
            DataType::String(s) => Ok(Value::String(s)),
            DataType::List(l) => {
                let mut values: Vec<Value> = Vec::with_capacity(l.len());
                for value in l {
                    values.push(value.try_into()?);
                }
                Ok(Value::Array(values))
            }
            invalid_type => Err(QueryError::InvalidFunctionParameters(format!(
                "Query2 support for parsing values is limited, does not support parsing {}",
                invalid_type.describe()
            ))),
        }
    }
}

impl TryFrom<&DataType> for Value {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

impl TryFrom<DataType> for Vec<Value> {
    type Error = QueryError;
    fn try_from(value: DataType) -> Result<Self, Self::Error> {
        let tagged_values: Vec<DataType> = value.try_into()?;
        let mut values: Vec<Value> = Vec::with_capacity(tagged_values.len());
        for value in tagged_values {
            values.push(value.try_into()?);
        }
        Ok(values)
    }
}

impl TryFrom<&DataType> for Vec<Value> {
    type Error = QueryError;
    fn try_from(value: &DataType) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

/// Maximum nesting depth of `all`/`any` rule groups.
///
/// Rule parsing recurses once per nesting level, so an unbounded expression
/// would overflow the stack. The limit matches the one the extended rule
/// engine proposed in ActivityWatch/activitywatch#1360 uses, so both parsers
/// accept the same expressions.
const MAX_RULE_DEPTH: usize = 32;

impl TryFrom<&DataType> for Rule {
    type Error = QueryError;

    fn try_from(data: &DataType) -> Result<Self, Self::Error> {
        rule_from_datatype(data, 0)
    }
}

fn rule_from_datatype(data: &DataType, depth: usize) -> Result<Rule, QueryError> {
    let obj = match data {
        DataType::Dict(dict) => dict,
        _ => {
            return Err(QueryError::InvalidFunctionParameters(format!(
                "Expected rule dict, got {}",
                data.describe()
            )))
        }
    };
    let rtype_val = match obj.get("type") {
        Some(rtype) => rtype,
        None => {
            return Err(QueryError::InvalidFunctionParameters(
                "rule does not have a type".to_string(),
            ))
        }
    };
    let rtype = match rtype_val {
        DataType::String(s) => s,
        _ => {
            return Err(QueryError::InvalidFunctionParameters(
                "rule type is not a string".to_string(),
            ))
        }
    };
    if rtype == "none" {
        Ok(Rule::None)
    } else if rtype == "all" || rtype == "any" {
        if depth >= MAX_RULE_DEPTH {
            warn!("Skipping a rule, it is nested more than {MAX_RULE_DEPTH} levels deep");
            return Ok(Rule::None);
        }
        let operator = if rtype == "all" {
            LogicalOperator::All
        } else {
            LogicalOperator::Any
        };
        let rules = match obj.get("rules") {
            Some(DataType::List(rules)) => rules
                .iter()
                .map(|rule| rule_from_datatype(rule, depth + 1))
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "the rules field of the {rtype} rule is not a list"
                )))
            }
            None => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "{rtype} rule is missing the 'rules' field"
                )))
            }
        };
        // Like a regex that doesn't compile below: a group left without rules
        // matches nothing, it must not fail every other category's rule.
        Ok(match LogicalRule::new(rules, operator) {
            Ok(rule) => Rule::Logical(rule),
            Err(err) => {
                warn!("Skipping an '{rtype}' rule: {err}");
                Rule::None
            }
        })
    } else if rtype == "regex" {
        let ignore_case_val = match obj.get("ignore_case") {
            Some(case_val) => case_val,
            None => &DataType::Bool(false),
        };
        let ignore_case = match ignore_case_val {
            DataType::Bool(b) => b,
            _ => {
                return Err(QueryError::InvalidFunctionParameters(
                    "the ignore_case field of the regex rule is not a bool".to_string(),
                ))
            }
        };
        // Option B for aw-webui#939: per-field patterns on the existing
        // `regex` type instead of a new rule type. A `fields` rule carries
        // no `regex` of its own, so a server that predates it either rejects
        // the rule or (with an empty `regex`) matches nothing for it, rather
        // than misclassifying events.
        if obj.contains_key("fields") {
            return parse_fields_rule(obj, *ignore_case);
        }
        let regex_val = match obj.get("regex") {
            Some(regex_val) => regex_val,
            None => {
                return Err(QueryError::InvalidFunctionParameters(
                    "regex rule is missing the 'regex' field".to_string(),
                ))
            }
        };
        let regex_str = match regex_val {
            DataType::String(s) => s,
            _ => {
                return Err(QueryError::InvalidFunctionParameters(
                    "the regex field of the regex rule is not a string".to_string(),
                ))
            }
        };
        let select_keys =
            match obj.get("select_keys") {
                Some(DataType::List(keys)) => {
                    let mut select_keys = Vec::with_capacity(keys.len());
                    for key in keys {
                        match key {
                            DataType::String(key) => select_keys.push(key.clone()),
                            _ => return Err(QueryError::InvalidFunctionParameters(
                                "the select_keys field of the regex rule must contain only strings"
                                    .to_string(),
                            )),
                        }
                    }
                    Some(select_keys)
                }
                Some(_) => {
                    return Err(QueryError::InvalidFunctionParameters(
                        "the select_keys field of the regex rule is not a list".to_string(),
                    ))
                }
                None => None,
            };
        // A mistake in the query, unlike a pattern the user got wrong.
        if select_keys.as_ref().is_some_and(|keys| keys.is_empty()) {
            return Err(QueryError::InvalidFunctionParameters(
                "the select_keys field of the regex rule must not be empty".to_string(),
            ));
        }
        // Clients send every category rule with every query, so one pattern
        // that doesn't compile must not fail them all. It matches nothing
        // instead, as in aw-core's Python `Rule`.
        Ok(match RegexRule::new(regex_str, *ignore_case, select_keys) {
            Ok(regex_rule) => Rule::Regex(regex_rule),
            Err(err) => {
                warn!("Skipping a rule, its regex '{regex_str}' is invalid: {err}");
                Rule::None
            }
        })
    } else {
        Err(QueryError::InvalidFunctionParameters(format!(
            "Unknown rule type '{rtype}'"
        )))
    }
}

/// Parse a `regex` rule that carries a per-field `fields` map (Option B for
/// aw-webui#939), for example:
///
/// ```text
/// { "type": "regex", "fields": { "app": "mstsc", "title": "office" } }
/// ```
///
/// Every named field must be present, a string, and match its own pattern
/// (unanchored, like a plain `regex`). `regex` and `select_keys` are rejected
/// when set: silently ignoring them would turn a rule that older servers read
/// as a single-pattern rule into something else. An empty `regex`/`select_keys`
/// counts as unset, matching aw-core's Python `Rule` and keeping such a rule
/// fail-closed on servers that predate the field map.
fn parse_fields_rule(
    obj: &HashMap<String, DataType>,
    ignore_case: bool,
) -> Result<Rule, QueryError> {
    match obj.get("regex") {
        None => {}
        Some(DataType::String(s)) if s.is_empty() => {}
        Some(DataType::String(_)) => {
            return Err(QueryError::InvalidFunctionParameters(
                "a regex rule with 'fields' must not also carry a 'regex' pattern \
                 (an empty string counts as unset)"
                    .to_string(),
            ))
        }
        Some(_) => {
            return Err(QueryError::InvalidFunctionParameters(
                "the regex field of the regex rule is not a string".to_string(),
            ))
        }
    }
    match obj.get("select_keys") {
        None => {}
        Some(DataType::List(keys)) if keys.is_empty() => {}
        Some(DataType::List(_)) => {
            return Err(QueryError::InvalidFunctionParameters(
                "a regex rule with 'fields' must not also carry 'select_keys' \
                 (an empty list counts as unset)"
                    .to_string(),
            ))
        }
        Some(_) => {
            return Err(QueryError::InvalidFunctionParameters(
                "the select_keys field of the regex rule is not a list".to_string(),
            ))
        }
    }
    let fields = match obj.get("fields") {
        Some(DataType::Dict(fields)) => fields,
        Some(_) => {
            return Err(QueryError::InvalidFunctionParameters(
                "the fields of the regex rule is not a dict".to_string(),
            ))
        }
        None => {
            return Err(QueryError::InvalidFunctionParameters(
                "a regex rule with 'fields' is missing the 'fields' map".to_string(),
            ))
        }
    };
    if fields.is_empty() {
        return Err(QueryError::InvalidFunctionParameters(
            "the fields of the regex rule must not be empty".to_string(),
        ));
    }
    let mut patterns = HashMap::with_capacity(fields.len());
    for (field, pattern) in fields {
        let pattern = match pattern {
            DataType::String(pattern) if !pattern.is_empty() => pattern.clone(),
            DataType::String(_) => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "the pattern for field '{field}' in the regex rule is empty"
                )))
            }
            _ => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "the pattern for field '{field}' in the regex rule is not a string"
                )))
            }
        };
        patterns.insert(field.clone(), pattern);
    }
    // Skipped like a plain `regex` rule that doesn't compile. Dropping only the
    // broken field would make the rule match more than the user asked for.
    Ok(match RegexRule::from_fields(patterns, ignore_case) {
        Ok(rule) => Rule::Regex(rule),
        Err((field, err)) => {
            warn!("Skipping a rule, its regex for field '{field}' is invalid: {err}");
            Rule::None
        }
    })
}

#[cfg(test)]
mod serialization_tests {
    use super::{functions, DataType};
    use crate::VarEnv;

    #[test]
    fn serializing_function_values_returns_errors() {
        let mut env = VarEnv::new();
        functions::fill_env(&mut env);
        for name in ["print", "query_bucket"] {
            let function = env.get(name).unwrap().clone();
            assert!(serde_json::to_string(&function).is_err());
            assert!(serde_json::to_value(&function).is_err());
            assert!(serde_json::to_string(&DataType::List(vec![function])).is_err());
        }
    }
}

#[cfg(test)]
mod describe_tests {
    use super::DataType;
    use aw_models::Event;
    use serde_json::Value;

    #[test]
    fn value_conversion_error_does_not_dump_events() {
        let mut event = Event::default();
        event
            .data
            .insert("title".to_string(), Value::String("x".repeat(1000)));
        let err = Value::try_from(DataType::Event(event)).unwrap_err();
        assert_eq!(
            format!("{err:?}"),
            r#"InvalidFunctionParameters("Query2 support for parsing values is limited, does not support parsing Event")"#
        );
    }

    #[test]
    fn describe_names_types_without_contents() {
        assert_eq!(DataType::None().describe(), "None");
        assert_eq!(DataType::Bool(false).describe(), "Bool");
        assert_eq!(DataType::Number(0.0).describe(), "Number");
        assert_eq!(DataType::String(String::new()).describe(), "String");
        assert_eq!(DataType::List(vec![]).describe(), "List of 0 items");
        assert_eq!(
            DataType::Dict(Default::default()).describe(),
            "Dict of 0 entries"
        );
        assert_eq!(
            DataType::List(vec![DataType::None()]).describe(),
            "List of 1 item"
        );
    }
}
