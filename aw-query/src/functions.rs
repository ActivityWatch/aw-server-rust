use crate::DataType;
use crate::QueryError;
use crate::VarEnv;
use aw_datastore::Datastore;

pub type QueryFn =
    fn(args: Vec<DataType>, env: &VarEnv, ds: &Datastore) -> Result<DataType, QueryError>;

pub type ReadOnlyQueryFn =
    fn(args: &[&DataType], env: &VarEnv, ds: &Datastore) -> Result<DataType, QueryError>;

/// Returns `true` when `fun` is one of the built-in transform functions whose
/// implementation does not read user bindings from `env`. Used by the
/// interpreter's self-reassignment move optimization (`x = f(x)`) so custom
/// `QueryFn` callbacks registered in `env` never observe `x` missing from `env`.
pub(crate) fn is_env_independent_builtin(fun: QueryFn) -> bool {
    let addr = fun as usize;
    const BUILTINS: &[QueryFn] = &[
        qfunctions::sort_by_duration,
        qfunctions::sort_by_timestamp,
        qfunctions::limit_events,
        qfunctions::flood,
        qfunctions::merge_events_by_keys,
        qfunctions::merge_subwatcher_fields,
        qfunctions::chunk_events_by_key,
        qfunctions::exclude_keyvals,
        qfunctions::filter_keyvals,
        qfunctions::filter_keyvals_regex,
        qfunctions::filter_period_intersect,
        qfunctions::split_url_events,
        qfunctions::concat,
        qfunctions::categorize,
        qfunctions::tag,
        qfunctions::period_union,
        qfunctions::union_no_overlap,
    ];
    BUILTINS.iter().any(|&b| b as usize == addr)
}

pub fn fill_env(env: &mut VarEnv) {
    env.insert(
        "print".to_string(),
        DataType::ReadOnlyFunction("print".to_string(), qfunctions::print),
    );
    env.insert(
        "query_bucket".to_string(),
        DataType::Function("query_bucket".to_string(), qfunctions::query_bucket),
    );
    env.insert(
        "query_bucket_names".to_string(),
        DataType::Function(
            "query_bucket_names".to_string(),
            qfunctions::query_bucket_names,
        ),
    );
    env.insert(
        "sort_by_duration".to_string(),
        DataType::Function("sort_by_duration".to_string(), qfunctions::sort_by_duration),
    );
    env.insert(
        "sort_by_timestamp".to_string(),
        DataType::Function(
            "sort_by_timestamp".to_string(),
            qfunctions::sort_by_timestamp,
        ),
    );
    env.insert(
        "sum_durations".to_string(),
        DataType::ReadOnlyFunction("sum_durations".to_string(), qfunctions::sum_durations),
    );
    env.insert(
        "limit_events".to_string(),
        DataType::Function("limit_events".to_string(), qfunctions::limit_events),
    );
    env.insert(
        "contains".to_string(),
        DataType::ReadOnlyFunction("contains".to_string(), qfunctions::contains),
    );
    env.insert(
        "flood".to_string(),
        DataType::Function("flood".to_string(), qfunctions::flood),
    );
    env.insert(
        "find_bucket".to_string(),
        DataType::Function("find_bucket".to_string(), qfunctions::find_bucket),
    );
    env.insert(
        "merge_events_by_keys".to_string(),
        DataType::Function(
            "merge_events_by_keys".to_string(),
            qfunctions::merge_events_by_keys,
        ),
    );
    env.insert(
        "merge_subwatcher_fields".to_string(),
        DataType::Function(
            "merge_subwatcher_fields".to_string(),
            qfunctions::merge_subwatcher_fields,
        ),
    );
    env.insert(
        "chunk_events_by_key".to_string(),
        DataType::Function(
            "chunk_events_by_key".to_string(),
            qfunctions::chunk_events_by_key,
        ),
    );
    env.insert(
        "exclude_keyvals".to_string(),
        DataType::Function("exclude_keyvals".to_string(), qfunctions::exclude_keyvals),
    );
    env.insert(
        "filter_keyvals".to_string(),
        DataType::Function("filter_keyvals".to_string(), qfunctions::filter_keyvals),
    );
    env.insert(
        "filter_keyvals_regex".to_string(),
        DataType::Function(
            "filter_keyvals_regex".to_string(),
            qfunctions::filter_keyvals_regex,
        ),
    );
    env.insert(
        "filter_period_intersect".to_string(),
        DataType::Function(
            "filter_period_intersect".to_string(),
            qfunctions::filter_period_intersect,
        ),
    );
    env.insert(
        "split_url_events".to_string(),
        DataType::Function("split_url_events".to_string(), qfunctions::split_url_events),
    );
    env.insert(
        "concat".to_string(),
        DataType::Function("concat".to_string(), qfunctions::concat),
    );
    env.insert(
        "categorize".to_string(),
        DataType::Function("categorize".into(), qfunctions::categorize),
    );
    env.insert(
        "tag".to_string(),
        DataType::Function("tag".into(), qfunctions::tag),
    );
    env.insert(
        "period_union".to_string(),
        DataType::Function("period_union".into(), qfunctions::period_union),
    );
    env.insert(
        "union_no_overlap".to_string(),
        DataType::Function("union_no_overlap".into(), qfunctions::union_no_overlap),
    );
}

mod qfunctions {
    use aw_datastore::Datastore;
    use aw_models::Event;
    use aw_transform::classify::{CategoryRule, Rule};

    use super::validate;
    use crate::DataType;
    use crate::QueryError;
    use crate::VarEnv;

    #[inline]
    fn wrap_events(events: Vec<Event>) -> DataType {
        DataType::List(events.into_iter().map(DataType::Event).collect())
    }

    /// Validate that every element in a `DataType::List` is `DataType::Event`,
    /// returning the owned `Vec<DataType>` without unwrapping and re-allocating.
    fn into_event_datatype_list(value: DataType) -> Result<Vec<DataType>, QueryError> {
        let list: Vec<DataType> = value.try_into()?;
        for item in &list {
            if !matches!(item, DataType::Event(_)) {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "Expected function parameter of type List of Events, list contains {item:?}"
                )));
            }
        }
        Ok(list)
    }

    pub fn print(
        args: &[&DataType],
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        for arg in args {
            info!("{:?}", arg);
        }
        Ok(DataType::None())
    }

    pub fn query_bucket(
        args: Vec<DataType>,
        env: &VarEnv,
        ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // Typecheck
        validate::args_length(&args, 1)?;

        let bucket_id: String = args.into_iter().next().unwrap().try_into()?;
        let interval = validate::get_timeinterval(env)?;

        let events = match ds.get_events(
            bucket_id.as_str(),
            Some(*interval.start()),
            Some(*interval.end()),
            None,
        ) {
            Ok(events) => events,
            Err(aw_datastore::DatastoreError::NoSuchBucket(_)) => {
                return Err(QueryError::BucketNotFound(format!(
                    "Failed to find bucket '{bucket_id}'"
                )))
            }
            Err(e) => {
                return Err(QueryError::BucketQueryError(format!(
                    "Failed to query bucket: {e:?}"
                )))
            }
        };
        Ok(wrap_events(events))
    }

    pub fn query_bucket_names(
        args: Vec<DataType>,
        _env: &VarEnv,
        ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        validate::args_length(&args, 0)?;
        let buckets = match ds.get_buckets() {
            Ok(buckets) => buckets,
            Err(e) => {
                return Err(QueryError::BucketQueryError(format!(
                    "Failed to query bucket names: {e:?}"
                )))
            }
        };
        let bucketnames: Vec<DataType> = buckets.into_keys().map(DataType::String).collect();
        Ok(DataType::List(bucketnames))
    }

    pub fn find_bucket(
        args: Vec<DataType>,
        _env: &VarEnv,
        ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        validate::args_length(&args, 1).or_else(|_| validate::args_length(&args, 2))?;

        let mut args = args.into_iter();
        let bucket_filter: String = args.next().unwrap().try_into()?;
        let hostname_filter: Option<String> = match args.next() {
            Some(arg) => Some(arg.try_into()?),
            None => None,
        };

        let buckets = match ds.get_buckets() {
            Ok(buckets) => buckets,
            Err(e) => {
                return Err(QueryError::BucketQueryError(format!(
                    "Failed to query bucket names: {e:?}"
                )))
            }
        };
        let bucketname = match aw_transform::find_bucket(
            &bucket_filter,
            &hostname_filter,
            buckets.values(),
        ) {
            Some(bucketname) => bucketname,
            None => {
                return Err(QueryError::BucketNotFound(match hostname_filter {
                    None => {
                        format!("Failed to find bucket matching filter '{bucket_filter}'")
                    }
                    Some(hostname_filter) => format!(
                        "Failed to find bucket matching filter '{bucket_filter}' and hostname '{hostname_filter}'"
                    ),
                }));
            }
        };
        Ok(DataType::String(bucketname))
    }

    pub fn contains(
        args: &[&DataType],
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(args, 2)?;
        match args[0] {
            DataType::List(list) => Ok(DataType::Bool(list.contains(args[1]))),
            DataType::Dict(ref dict) => {
                let s = match &args[1] {
                    DataType::String(s) => s.as_str(),
                    _ => {
                        return Err(QueryError::InvalidFunctionParameters(format!(
                            "function contains got second argument {:?}, expected type String",
                            args[0]
                        )))
                    }
                };
                Ok(DataType::Bool(dict.contains_key(s)))
            }
            _ => Err(QueryError::InvalidFunctionParameters(format!(
                "function contains got first argument {:?}, expected type List or Dict",
                args[0]
            ))),
        }
    }

    pub fn flood(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1).or_else(|_| validate::args_length(&args, 2))?;
        let mut args = args.into_iter();
        let events: Vec<Event> = args.next().unwrap().try_into()?;
        // Optional pulsetime in seconds, defaults to 5 like aw-core
        let pulsetime_secs: f64 = match args.next() {
            Some(arg) => arg.try_into()?,
            None => 5.0,
        };
        let pulsetime = match aw_models::seconds_to_nanos(pulsetime_secs) {
            // Check the sign of the input, since tiny negative values round to 0 ns
            Some(ns) if pulsetime_secs >= 0.0 => chrono::Duration::nanoseconds(ns),
            _ => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "flood pulsetime must be a non-negative number of seconds (at most ~292 years), got {pulsetime_secs}"
                )))
            }
        };
        // Run flood
        let flooded_events = aw_transform::flood(events, pulsetime);
        Ok(wrap_events(flooded_events))
    }

    pub fn categorize(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events: Vec<Event> = args.next().unwrap().try_into()?;
        let rules: Vec<CategoryRule> = args.next().unwrap().try_into()?;
        // Run categorize
        let categorized_events = aw_transform::classify::categorize(events, &rules);
        Ok(wrap_events(categorized_events))
    }

    pub fn tag(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events: Vec<Event> = args.next().unwrap().try_into()?;
        let rules: Vec<(String, Rule)> = args.next().unwrap().try_into()?;
        // Run tag
        let tagged_events = aw_transform::classify::tag(events, &rules);
        Ok(wrap_events(tagged_events))
    }

    pub fn sort_by_duration(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1)?;
        let mut events = into_event_datatype_list(args.into_iter().next().unwrap())?;
        // Sort in place without unwrapping/re-wrapping Vec<Event> <-> Vec<DataType>.
        // Matches aw_transform::sort_by_duration: descending by duration.
        events.sort_by(|a, b| match (a, b) {
            (DataType::Event(e1), DataType::Event(e2)) => e2.duration.cmp(&e1.duration),
            _ => unreachable!(),
        });
        Ok(DataType::List(events))
    }

    pub fn limit_events(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let mut events = into_event_datatype_list(args.next().unwrap())?;
        let limit: usize = args.next().unwrap().try_into()?;
        events.truncate(limit);
        Ok(DataType::List(events))
    }

    pub fn sort_by_timestamp(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1)?;
        let mut events = into_event_datatype_list(args.into_iter().next().unwrap())?;
        // Sort in place without unwrapping/re-wrapping. Matches aw_transform::sort_by_timestamp:
        // stable ascending sort by timestamp only, preserving input order on ties.
        events.sort_by(|a, b| match (a, b) {
            (DataType::Event(e1), DataType::Event(e2)) => e1.timestamp.cmp(&e2.timestamp),
            _ => unreachable!(),
        });
        Ok(DataType::List(events))
    }

    pub fn sum_durations(
        args: &[&DataType],
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(args, 1)?;
        let events = match args[0] {
            DataType::List(events) => events,
            invalid_type => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "Expected function parameter of type List, got {invalid_type:?}"
                )))
            }
        };
        let mut sum_durations = chrono::Duration::zero();
        for event in events {
            match event {
                DataType::Event(event) => {
                    sum_durations = sum_durations.checked_add(&event.duration).ok_or_else(|| {
                        QueryError::InvalidFunctionParameters(
                            "sum_durations overflowed".to_string(),
                        )
                    })?
                }
                invalid_type => return Err(QueryError::InvalidFunctionParameters(format!(
                    "Expected function parameter of type List of Events, list contains {invalid_type:?}"
                ))),
            }
        }
        // Nanosecond precision, like event durations are serialized. Flooring to milliseconds made
        // totals come out up to 1 ms low (ActivityWatch/aw-server-rust#745).
        let seconds = match sum_durations.num_nanoseconds() {
            Some(ns) => ns as f64 / 1_000_000_000.0,
            // Only for sums beyond ~292 years
            None => sum_durations.num_milliseconds() as f64 / 1000.0,
        };
        Ok(DataType::Number(seconds))
    }

    pub fn merge_events_by_keys(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events: Vec<Event> = args.next().unwrap().try_into()?;
        let keys: Vec<String> = args.next().unwrap().try_into()?;

        let merged_events = aw_transform::merge_events_by_keys(events, keys);
        Ok(wrap_events(merged_events))
    }

    pub fn merge_subwatcher_fields(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        if args.len() != 3 && args.len() != 4 {
            return Err(QueryError::InvalidFunctionParameters(format!(
                "Expected 3 or 4 parameters in function, got {}",
                args.len()
            )));
        }
        // Move arguments by value instead of borrowing (&args[i]), avoiding deep clones
        // of both base and subwatcher event lists.
        let mut args = args.into_iter();
        let base_events: Vec<Event> = args.next().unwrap().try_into()?;
        let subwatcher_events: Vec<Event> = args.next().unwrap().try_into()?;
        let keys: Vec<String> = args.next().unwrap().try_into()?;

        // conflict defaults to "base_wins" matching the Python API
        let conflict = match args.next() {
            Some(arg) => String::try_from(arg)?,
            None => "base_wins".to_string(),
        };

        let enriched =
            aw_transform::merge_subwatcher_fields(base_events, subwatcher_events, &keys, &conflict)
                .map_err(QueryError::InvalidFunctionParameters)?;

        Ok(wrap_events(enriched))
    }

    #[allow(deprecated)]
    pub fn chunk_events_by_key(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // Queries run repeatedly (e.g. on every dashboard refresh): warn once.
        static DEPRECATION_WARNING: std::sync::Once = std::sync::Once::new();
        DEPRECATION_WARNING.call_once(|| {
            log::warn!(
                "chunk_events_by_key is deprecated and will be removed. There is no drop-in \
                 replacement: merge_events_by_keys merges all events with the same value \
                 (also across gaps)."
            );
        });
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events: Vec<Event> = args.next().unwrap().try_into()?;
        let key: String = args.next().unwrap().try_into()?;

        let merged_events = aw_transform::chunk_events_by_key(events, &key);
        Ok(wrap_events(merged_events))
    }

    pub fn filter_keyvals(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 3)?;
        let mut args = args.into_iter();
        let events = args.next().unwrap().try_into()?;
        let key: String = args.next().unwrap().try_into()?;
        let vals: Vec<_> = args.next().unwrap().try_into()?;

        let filtered_events = aw_transform::filter_keyvals(events, &key, &vals);
        Ok(wrap_events(filtered_events))
    }

    use fancy_regex::RegexBuilder;

    pub fn filter_keyvals_regex(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 3)?;
        let mut args = args.into_iter();
        let events = args.next().unwrap().try_into()?;
        let key: String = args.next().unwrap().try_into()?;
        let regex_str: String = args.next().unwrap().try_into()?;
        let regex = match RegexBuilder::new(&regex_str).build() {
            Ok(regex) => regex,
            Err(e) => {
                return Err(QueryError::RegexCompileError(format!(
                    "Failed to compile regex string '{regex_str}': {e}"
                )))
            }
        };

        let filtered_events = aw_transform::filter_keyvals_regex(events, &key, &regex);
        Ok(wrap_events(filtered_events))
    }

    pub fn exclude_keyvals(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 3)?;
        let mut args = args.into_iter();
        let events = args.next().unwrap().try_into()?;
        let key: String = args.next().unwrap().try_into()?;
        let vals: Vec<_> = args.next().unwrap().try_into()?;

        let filtered_events = aw_transform::exclude_keyvals(events, &key, &vals);
        Ok(wrap_events(filtered_events))
    }

    pub fn filter_period_intersect(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events: Vec<Event> = args.next().unwrap().try_into()?;
        let filter_events: Vec<Event> = args.next().unwrap().try_into()?;

        let filtered_events = aw_transform::filter_period_intersect(events, filter_events);
        Ok(wrap_events(filtered_events))
    }

    pub fn split_url_events(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1)?;
        let mut events = into_event_datatype_list(args.into_iter().next().unwrap())?;
        for item in &mut events {
            if let DataType::Event(ref mut event) = item {
                aw_transform::split_url_event(event);
            }
        }
        Ok(DataType::List(events))
    }

    pub fn concat(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        let mut lists: Vec<Vec<DataType>> = Vec::with_capacity(args.len());
        let mut total_len = 0usize;
        for arg in args {
            let list = into_event_datatype_list(arg)?;
            total_len += list.len();
            lists.push(list);
        }
        let mut lists_iter = lists.into_iter();
        let mut event_list = match lists_iter.next() {
            Some(mut first) => {
                first.reserve(total_len.saturating_sub(first.len()));
                first
            }
            None => Vec::new(),
        };
        for mut list in lists_iter {
            event_list.append(&mut list);
        }
        Ok(DataType::List(event_list))
    }

    pub fn period_union(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events1: Vec<Event> = args.next().unwrap().try_into()?;
        let events2: Vec<Event> = args.next().unwrap().try_into()?;

        let result = aw_transform::period_union(&events1, &events2);
        Ok(wrap_events(result))
    }

    pub fn union_no_overlap(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events1: Vec<Event> = args.next().unwrap().try_into()?;
        let events2: Vec<Event> = args.next().unwrap().try_into()?;

        let result = aw_transform::union_no_overlap(events1, events2);
        Ok(wrap_events(result))
    }
}

mod validate {
    use crate::{DataType, QueryError, VarEnv};
    use aw_models::TimeInterval;

    pub fn args_length<T>(args: &[T], len: usize) -> Result<(), QueryError> {
        if args.len() != len {
            return Err(QueryError::InvalidFunctionParameters(format!(
                "Expected {} parameters in function, got {}",
                len,
                args.len()
            )));
        }
        Ok(())
    }

    pub fn get_timeinterval(env: &VarEnv) -> Result<TimeInterval, QueryError> {
        let interval_str = match env.get("TIMEINTERVAL") {
            Some(data_ti) => match data_ti {
                DataType::String(ti_str) => ti_str,
                _ => {
                    return Err(QueryError::TimeIntervalError(
                        "TIMEINTERVAL is not of type string!".to_string(),
                    ))
                }
            },
            None => {
                return Err(QueryError::TimeIntervalError(
                    "TIMEINTERVAL not defined!".to_string(),
                ))
            }
        };
        match TimeInterval::new_from_string(interval_str) {
            Ok(ti) => Ok(ti),
            Err(_e) => Err(QueryError::TimeIntervalError(format!(
                "Failed to parse TIMEINTERVAL: {interval_str}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::qfunctions;
    use crate::{DataType, VarEnv};
    use aw_datastore::Datastore;
    use aw_models::Event;
    use chrono::{Duration, Utc};

    #[test]
    fn sort_by_timestamp_preserves_input_order_on_equal_timestamps() {
        let ts = Utc::now();
        let make_event = |dur_secs: i64, label: &str| {
            let mut e = Event {
                id: None,
                timestamp: ts,
                duration: Duration::seconds(dur_secs),
                data: serde_json::Map::new(),
            };
            e.data.insert("label".into(), serde_json::json!(label));
            DataType::Event(e)
        };

        let ds = Datastore::new_in_memory(false);
        let env = VarEnv::new();

        // Longest-first order (as produced by sort_by_duration) must be preserved
        // when events share the same timestamp.
        let input = DataType::List(vec![
            make_event(30, "longest"),
            make_event(10, "shortest"),
            make_event(20, "middle"),
        ]);
        let sorted = qfunctions::sort_by_timestamp(vec![input], &env, &ds).unwrap();
        let labels: Vec<String> = match sorted {
            DataType::List(items) => items
                .into_iter()
                .map(|item| match item {
                    DataType::Event(e) => e.data["label"].as_str().unwrap().to_string(),
                    _ => panic!("expected Event"),
                })
                .collect(),
            _ => panic!("expected List"),
        };
        assert_eq!(labels, vec!["longest", "shortest", "middle"]);
    }
}
