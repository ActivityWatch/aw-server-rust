use std::borrow::Cow;

use crate::DataType;
use crate::QueryError;
use crate::VarEnv;
use aw_datastore::Datastore;

pub type QueryFn =
    fn(args: Vec<DataType>, env: &VarEnv, ds: &Datastore) -> Result<DataType, QueryError>;

/// Takes variables by reference and computed arguments by value, so a function
/// can still move out of a value nobody else holds.
pub type ReadOnlyQueryFn =
    fn(args: Vec<Cow<'_, DataType>>, env: &VarEnv, ds: &Datastore) -> Result<DataType, QueryError>;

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
        DataType::ReadOnlyFunction(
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
        "simplify_window_titles".to_string(),
        DataType::Function(
            "simplify_window_titles".to_string(),
            qfunctions::simplify_window_titles,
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
    use std::borrow::Cow;

    use super::validate;
    use crate::DataType;
    use crate::QueryError;
    use crate::VarEnv;

    pub fn print(
        args: Vec<Cow<'_, DataType>>,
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
        let mut ret = Vec::new();
        for event in events {
            ret.push(DataType::Event(event));
        }
        Ok(DataType::List(ret))
    }

    pub fn query_bucket_names(
        args: Vec<DataType>,
        _env: &VarEnv,
        ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        validate::args_length(&args, 0)?;
        let mut bucketnames: Vec<DataType> = Vec::new();
        let buckets = match ds.get_buckets() {
            Ok(buckets) => buckets,
            Err(e) => {
                return Err(QueryError::BucketQueryError(format!(
                    "Failed to query bucket names: {e:?}"
                )))
            }
        };
        for bucketname in buckets.keys() {
            bucketnames.push(DataType::String(bucketname.to_string()));
        }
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
        args: Vec<Cow<'_, DataType>>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        match args[0].as_ref() {
            DataType::List(list) => Ok(DataType::Bool(list.contains(args[1].as_ref()))),
            DataType::Dict(dict) => {
                let s = match args[1].as_ref() {
                    DataType::String(s) => s.as_str(),
                    _ => {
                        return Err(QueryError::InvalidFunctionParameters(format!(
                            "function contains got second argument {}, expected type String",
                            args[1].describe()
                        )))
                    }
                };
                Ok(DataType::Bool(dict.contains_key(s)))
            }
            _ => Err(QueryError::InvalidFunctionParameters(format!(
                "function contains got first argument {}, expected type List or Dict",
                args[0].describe()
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
        let mut flooded_events = aw_transform::flood(events, pulsetime);
        // Put events back into DataType::Event container
        let mut tagged_flooded_events = Vec::new();
        for event in flooded_events.drain(..) {
            tagged_flooded_events.push(DataType::Event(event));
        }
        Ok(DataType::List(tagged_flooded_events))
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
        let mut flooded_events = aw_transform::classify::categorize(events, &rules);
        // Put events back into DataType::Event container
        let mut tagged_flooded_events = Vec::new();
        for event in flooded_events.drain(..) {
            tagged_flooded_events.push(DataType::Event(event));
        }
        Ok(DataType::List(tagged_flooded_events))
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
        // Run categorize
        let mut flooded_events = aw_transform::classify::tag(events, &rules);
        // Put events back into DataType::Event container
        let mut tagged_flooded_events = Vec::new();
        for event in flooded_events.drain(..) {
            tagged_flooded_events.push(DataType::Event(event));
        }
        Ok(DataType::List(tagged_flooded_events))
    }

    pub fn sort_by_duration(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1)?;
        let events: Vec<Event> = args.into_iter().next().unwrap().try_into()?;

        // Sort by duration
        let mut sorted_events = aw_transform::sort_by_duration(events);
        // Put events back into DataType::Event container
        let mut tagged_sorted_events = Vec::new();
        for event in sorted_events.drain(..) {
            tagged_sorted_events.push(DataType::Event(event));
        }
        Ok(DataType::List(tagged_sorted_events))
    }

    pub fn limit_events(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let mut events: Vec<Event> = args.next().unwrap().try_into()?;
        let mut limit: usize = args.next().unwrap().try_into()?;

        if events.len() < limit {
            limit = events.len()
        }
        let mut limited_tagged_events = Vec::new();
        for event in events.drain(0..limit) {
            limited_tagged_events.push(DataType::Event(event));
        }
        Ok(DataType::List(limited_tagged_events))
    }

    pub fn sort_by_timestamp(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1)?;
        let events: Vec<Event> = args.into_iter().next().unwrap().try_into()?;

        // Sort by duration
        let mut sorted_events = aw_transform::sort_by_timestamp(events);
        // Put events back into DataType::Event container
        let mut tagged_sorted_events = Vec::new();
        for event in sorted_events.drain(..) {
            tagged_sorted_events.push(DataType::Event(event));
        }
        Ok(DataType::List(tagged_sorted_events))
    }

    pub fn sum_durations(
        args: Vec<Cow<'_, DataType>>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1)?;
        let events = match args[0].as_ref() {
            DataType::List(events) => events,
            invalid_type => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "Expected function parameter of type List, got {}",
                    invalid_type.describe()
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
                invalid_type => {
                    return Err(QueryError::InvalidFunctionParameters(format!(
                        "Expected function parameter of type List of Events, list contains {}",
                        invalid_type.describe()
                    )))
                }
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
        args: Vec<Cow<'_, DataType>>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let not_events = |found: &DataType| {
            QueryError::InvalidFunctionParameters(format!(
                "Expected function parameter of type List of Events, list contains {}",
                found.describe()
            ))
        };
        let mut args = args.into_iter();
        let events: Vec<Cow<'_, Event>> = match args.next().unwrap() {
            Cow::Borrowed(DataType::List(items)) => items
                .iter()
                .map(|item| match item {
                    DataType::Event(event) => Ok(Cow::Borrowed(event)),
                    other => Err(not_events(other)),
                })
                .collect::<Result<_, _>>()?,
            Cow::Owned(DataType::List(items)) => items
                .into_iter()
                .map(|item| match item {
                    DataType::Event(event) => Ok(Cow::Owned(event)),
                    other => Err(not_events(&other)),
                })
                .collect::<Result<_, _>>()?,
            invalid_type => {
                return Err(QueryError::InvalidFunctionParameters(format!(
                    "Expected function parameter of type List, got {}",
                    invalid_type.describe()
                )))
            }
        };
        let keys: Vec<String> = args.next().unwrap().as_ref().try_into()?;

        let merged_events = aw_transform::merge_cow_events_by_keys(events, &keys);
        let merged_tagged_events = merged_events.into_iter().map(DataType::Event).collect();
        Ok(DataType::List(merged_tagged_events))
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
        let base_events: Vec<Event> = (&args[0]).try_into()?;
        let subwatcher_events: Vec<Event> = (&args[1]).try_into()?;
        let keys: Vec<String> = (&args[2]).try_into()?;

        // conflict defaults to "base_wins" matching the Python API
        let conflict = if args.len() >= 4 {
            String::try_from(&args[3])?
        } else {
            "base_wins".to_string()
        };

        let enriched =
            aw_transform::merge_subwatcher_fields(base_events, subwatcher_events, &keys, &conflict)
                .map_err(QueryError::InvalidFunctionParameters)?;

        let mut tagged_events = Vec::new();
        for event in enriched.into_iter() {
            tagged_events.push(DataType::Event(event));
        }
        Ok(DataType::List(tagged_events))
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

        let mut merged_events = aw_transform::chunk_events_by_key(events, &key);
        let mut merged_tagged_events = Vec::new();
        for event in merged_events.drain(..) {
            merged_tagged_events.push(DataType::Event(event));
        }
        Ok(DataType::List(merged_tagged_events))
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

        let mut filtered_events = aw_transform::filter_keyvals(events, &key, &vals);
        let mut filtered_tagged_events = Vec::new();
        for event in filtered_events.drain(..) {
            filtered_tagged_events.push(DataType::Event(event));
        }
        Ok(DataType::List(filtered_tagged_events))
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
        // Composed like the values, or as written if composing breaks it (see compile_pattern)
        let regex = match RegexBuilder::new(&aw_transform::composed(&regex_str))
            .build()
            .or_else(|_| RegexBuilder::new(&regex_str).build())
        {
            Ok(regex) => regex,
            Err(e) => {
                return Err(QueryError::RegexCompileError(format!(
                    "Failed to compile regex string '{regex_str}': {e}"
                )))
            }
        };

        let mut filtered_events = aw_transform::filter_keyvals_regex(events, &key, &regex);
        let mut filtered_tagged_events = Vec::new();
        for event in filtered_events.drain(..) {
            filtered_tagged_events.push(DataType::Event(event));
        }
        Ok(DataType::List(filtered_tagged_events))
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

        let mut filtered_events = aw_transform::exclude_keyvals(events, &key, &vals);
        let mut filtered_tagged_events = Vec::new();
        for event in filtered_events.drain(..) {
            filtered_tagged_events.push(DataType::Event(event));
        }
        Ok(DataType::List(filtered_tagged_events))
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

        let mut filtered_events = aw_transform::filter_period_intersect(events, filter_events);
        let mut filtered_tagged_events = Vec::new();
        for event in filtered_events.drain(..) {
            filtered_tagged_events.push(DataType::Event(event));
        }
        Ok(DataType::List(filtered_tagged_events))
    }

    pub fn simplify_window_titles(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 2)?;
        let mut args = args.into_iter();
        let events: Vec<Event> = args.next().unwrap().try_into()?;
        let key: String = args.next().unwrap().try_into()?;

        let simplified = aw_transform::simplify_string(events, &key);
        Ok(DataType::List(
            simplified.into_iter().map(DataType::Event).collect(),
        ))
    }

    pub fn split_url_events(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        // typecheck
        validate::args_length(&args, 1)?;
        let mut events: Vec<Event> = args.into_iter().next().unwrap().try_into()?;

        aw_transform::split_url_events(&mut events);
        let tagged_split_url_events = events.into_iter().map(DataType::Event).collect();
        Ok(DataType::List(tagged_split_url_events))
    }

    pub fn concat(
        args: Vec<DataType>,
        _env: &VarEnv,
        _ds: &Datastore,
    ) -> Result<DataType, QueryError> {
        let mut event_list = Vec::new();
        for arg in args {
            let mut events: Vec<Event> = arg.try_into()?;
            for event in events.drain(..) {
                event_list.push(DataType::Event(event));
            }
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

        let mut result = aw_transform::period_union(&events1, &events2);
        let mut result_tagged = Vec::new();
        for event in result.drain(..) {
            result_tagged.push(DataType::Event(event));
        }
        Ok(DataType::List(result_tagged))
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

        let mut result = aw_transform::union_no_overlap(events1, events2);
        let mut result_tagged = Vec::new();
        for event in result.drain(..) {
            result_tagged.push(DataType::Event(event));
        }
        Ok(DataType::List(result_tagged))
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
