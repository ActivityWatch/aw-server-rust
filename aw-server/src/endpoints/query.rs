use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rocket::http::Status;
use rocket::response::content::RawJson;
use rocket::State;

use aw_models::Query;
use aw_query::QueryError;

use crate::endpoints::query_cache::CacheKey;
use crate::endpoints::util::ApiJson;
use crate::endpoints::{lock_ignoring_poison, HttpErrorJson, ServerState};

/// Queries slower than this are logged at `info` with their timeperiod and
/// size, so a server that gets bogged down by long-range queries leaves a
/// trace in the log (ActivityWatch/aw-server-rust#805).
const SLOW_QUERY_THRESHOLD: Duration = Duration::from_secs(1);

/// Schedules an allocator trim when a slow request ends, on every return path
/// and after its results are freed.
struct TrimAfterSlowRequest(Instant);

impl Drop for TrimAfterSlowRequest {
    fn drop(&mut self) {
        if self.0.elapsed() >= SLOW_QUERY_THRESHOLD {
            schedule_allocator_trim();
        }
    }
}

/// Ask glibc to return freed heap arenas to the OS. Without this, a single
/// year-scale query leaves 1.8–3.3 GiB of RSS retained indefinitely.
///
/// Runs on a background thread, so the response doesn't wait for it. Other
/// threads can briefly wait for an arena while it is being trimmed.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn schedule_allocator_trim() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    extern "C" {
        fn malloc_trim(pad: usize) -> std::os::raw::c_int;
    }

    static REQUESTS: AtomicUsize = AtomicUsize::new(0);
    if REQUESTS.fetch_add(1, Ordering::AcqRel) > 0 {
        return; // the running trim sees this request and goes again
    }

    let spawned = std::thread::Builder::new()
        .name("malloc-trim".to_string())
        .spawn(|| {
            run_until_no_new_requests(&REQUESTS, || {
                // SAFETY: `malloc_trim(0)` is a thread-safe glibc function with no
                // preconditions; it returns freed heap pages to the OS.
                unsafe {
                    malloc_trim(0);
                }
            })
        });
    if spawned.is_err() {
        REQUESTS.store(0, Ordering::Release);
    }
}

/// Run `work`, and again if a request arrived meanwhile: a query that ends
/// during a trim may have freed memory the trim had already passed.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn run_until_no_new_requests(requests: &std::sync::atomic::AtomicUsize, mut work: impl FnMut()) {
    use std::sync::atomic::Ordering;

    loop {
        let seen = requests.load(Ordering::Acquire);
        work();
        if requests
            .compare_exchange(seen, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn schedule_allocator_trim() {}

fn query_error_status(e: &QueryError) -> Status {
    match e {
        // BucketQueryError also wraps datastore failures, which are server
        // errors rather than malformed client queries.
        QueryError::BucketQueryError(_) => Status::InternalServerError,
        // The server gave up, not the client's fault: 503 tells it to retry
        // (with a shorter range), like the Python server's busy heartbeat.
        QueryError::TimeBudgetExceeded(_) => Status::ServiceUnavailable,
        QueryError::ParsingError(_)
        | QueryError::EmptyQuery()
        | QueryError::BucketNotFound(_)
        | QueryError::VariableNotDefined(_)
        | QueryError::MathError(_)
        | QueryError::InvalidType(_)
        | QueryError::InvalidFunctionParameters(_)
        | QueryError::TimeIntervalError(_)
        | QueryError::RegexCompileError(_) => Status::BadRequest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn trim_runs_again_for_a_request_that_arrives_during_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let requests = AtomicUsize::new(1);
        let mut runs = 0;
        run_until_no_new_requests(&requests, || {
            runs += 1;
            if runs == 1 {
                // Two queries end during the first trim: one more run covers both.
                requests.fetch_add(2, Ordering::AcqRel);
            }
        });
        assert_eq!(runs, 2);
        assert_eq!(requests.load(Ordering::Acquire), 0); // the next request starts a trim
    }

    #[test]
    fn query_error_status_distinguishes_client_and_server_errors() {
        assert_eq!(
            query_error_status(&QueryError::RegexCompileError("invalid regex".into())),
            Status::BadRequest
        );
        assert_eq!(
            query_error_status(&QueryError::BucketNotFound("missing bucket".into())),
            Status::BadRequest
        );
        assert_eq!(
            query_error_status(&QueryError::BucketQueryError("datastore failure".into())),
            Status::InternalServerError
        );
        assert_eq!(
            query_error_status(&QueryError::TimeBudgetExceeded("budget".into())),
            Status::ServiceUnavailable
        );
    }
}

/// Query endpoint.
///
/// Results for timeperiods that ended at least 10 minutes ago are served from
/// an in-memory cache unless disabled per request with `?cache=false` or
/// globally with `query_cache = false` in the config (see `query_cache`).
///
/// Results are serialized once for the response; the cache stores a compressed
/// copy. A cache miss does not pay a second full JSON serialization.
#[post("/?<cache>", data = "<query_req>", format = "application/json")]
pub fn query(
    query_req: ApiJson<Query>,
    cache: Option<bool>,
    state: &State<ServerState>,
) -> Result<RawJson<String>, HttpErrorJson> {
    let intervals = &query_req.0.timeperiods;
    if intervals.is_empty() {
        return Ok(RawJson("[]".to_string()));
    }
    let query_code = query_req.0.query.join("\n");
    let use_cache = state.query_cache_enabled && cache.unwrap_or(true);
    let datastore = state.query_datastore();
    let request_start = Instant::now();
    // Declared before anything large, so it is dropped after it.
    let _trim = TrimAfterSlowRequest(request_start);
    // Write generation every cached result is checked against. Recorded
    // before the flush below: a write after this point may be missing from
    // what the reader returns (it was not flushed), so `put` must refuse to
    // cache any period it touched. A per-period generation read later would
    // already include such a write and let the stale result through.
    let request_generation = state.query_cache.generation();
    let repairs = state.datastore.repairs();
    // Whether results computed here may be stored. A failed flush leaves
    // overlapping writes invisible to the reader.
    let mut store_results = use_cache;
    // A program that reassigns TIMEINTERVAL reads outside the requested
    // periods, so writes the cache tracks by period can't invalidate it.
    // Reader freshness also needs this check when caching is disabled.
    let reassigns_timeinterval =
        (use_cache || state.reader.is_some()) && aw_query::assigns_timeinterval(&query_code);
    if reassigns_timeinterval {
        store_results = false;
    }
    // The reader only sees committed data, and writes (heartbeats, but also
    // edits to old events and imports) are acknowledged before the writer's
    // batch commits. Flush first when any write since the last flush touched
    // one of the periods; untouched past periods, the bulk of a Year / All
    // time view, skip the fsync. Reassigned ranges are unknown, so any pending
    // write must be flushed for those queries.
    if state.reader.is_some() {
        let periods: Vec<_> = intervals
            .iter()
            .map(|i| (i.start().to_owned(), i.end().to_owned()))
            .collect();
        // Held through the commit: a concurrent query waits here instead of
        // finding nothing pending while the flush is still in progress.
        let _flushing = lock_ignoring_poison(&state.flush_lock);
        let pending = if reassigns_timeinterval {
            state.query_cache.pending_generation()
        } else {
            state.query_cache.pending_overlapping(&periods)
        };
        if let Some(generation) = pending {
            match state.datastore.force_commit() {
                Ok(()) => state.query_cache.clear_pending_through(generation),
                Err(e) => {
                    warn!("Failed to flush writes before query: {e:?}");
                    store_results = false;
                }
            }
        }
    }
    // One budget for the whole request: a client that sends many timeperiods
    // in one request is bounded the same as one that sends one long period.
    // An absurdly large budget that does not fit in an Instant means unlimited.
    let deadline = state
        .query_timeout
        .and_then(|budget| request_start.checked_add(budget));

    let evaluate = |interval: &aw_models::TimeInterval| -> Result<Arc<str>, HttpErrorJson> {
        let started = Instant::now();
        let result = aw_query::query_with_deadline(&query_code, interval, datastore, deadline);
        match result {
            Ok(data) => match serde_json::to_string(&data) {
                Ok(serialized) => {
                    // Serialization of a large result is part of the cost.
                    let elapsed = started.elapsed();
                    if elapsed >= SLOW_QUERY_THRESHOLD {
                        info!(
                            "Slow query ({:.1}s, {} bytes result) for timeperiod {interval}",
                            elapsed.as_secs_f64(),
                            serialized.len()
                        );
                    } else {
                        debug!(
                            "Query took {:.3}s for timeperiod {interval}",
                            elapsed.as_secs_f64()
                        );
                    }
                    Ok(Arc::from(serialized.as_str()))
                }
                Err(e) => {
                    warn!("Failed to serialize query result: {e}");
                    Err(HttpErrorJson::new(
                        Status::InternalServerError,
                        e.to_string(),
                    ))
                }
            },
            Err(e) => {
                warn!(
                    "Query failed after {:.1}s for timeperiod {interval}: {:?}",
                    started.elapsed().as_secs_f64(),
                    e
                );
                Err(HttpErrorJson::new(query_error_status(&e), e.to_string()))
            }
        }
    };

    // The budget also covers cache hits and response assembly: a request
    // that repeats a large cached period many times is bounded too.
    let budget_exceeded = |what: &str| -> HttpErrorJson {
        HttpErrorJson::new(
            Status::ServiceUnavailable,
            format!("query stopped before {what}: time budget exceeded"),
        )
    };
    let past_deadline = || deadline.is_some_and(|d| Instant::now() >= d);

    // Repeated periods share the expanded response within this request, not
    // in the long-lived cache. Avoid allocating/decompressing one copy each.
    let mut expanded: HashMap<CacheKey, Arc<str>> = HashMap::new();
    let mut bodies: Vec<Arc<str>> = Vec::with_capacity(intervals.len());
    for (i, interval) in intervals.iter().enumerate() {
        if past_deadline() {
            return Err(budget_exceeded(&format!(
                "timeperiod {} of {}",
                i + 1,
                intervals.len()
            )));
        }
        let period = (interval.start().to_owned(), interval.end().to_owned());
        if use_cache && state.query_cache.cacheable(period) {
            let key = CacheKey::new(&query_code, period).after_repairs(repairs);
            if let Some(cached) = expanded.get(&key) {
                bodies.push(Arc::clone(cached));
                continue;
            }
            if let Some(cached) = state.query_cache.get(&key) {
                expanded.insert(key, Arc::clone(&cached));
                bodies.push(cached);
                continue;
            }
            let serialized = evaluate(interval)?;
            if store_results
                && state.query_cache.put(
                    key.clone(),
                    period,
                    Arc::clone(&serialized),
                    request_generation,
                )
            {
                expanded.insert(key, Arc::clone(&serialized));
            }
            bodies.push(serialized);
            continue;
        }
        bodies.push(evaluate(interval)?);
    }

    if past_deadline() {
        return Err(budget_exceeded("building the response"));
    }

    // Join the already-serialized results into the JSON array response body.
    // The parts come either from the cache or from a single serialization, so
    // no per-request `Value` copy is built.
    let mut body = String::with_capacity(2 + bodies.len() * 16);
    body.push('[');
    for (i, part) in bodies.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        body.push_str(part);
    }
    body.push(']');
    Ok(RawJson(body))
}
