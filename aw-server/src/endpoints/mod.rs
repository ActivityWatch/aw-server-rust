use rust_embed::RustEmbed;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use rocket::fs::FileServer;
use rocket::http::uri::Origin;
use rocket::http::{ContentType, Status};
use rocket::request::Request;
use rocket::serde::json::Json;
use rocket::State;

use crate::config::AWConfig;

use aw_datastore::Datastore;
use aw_models::Info;

#[derive(RustEmbed)]
#[folder = "$AW_WEBUI_DIR"]
struct EmbeddedAssets;

pub struct AssetResolver {
    asset_path: Option<PathBuf>,
}

impl AssetResolver {
    pub fn new(asset_path: Option<PathBuf>) -> Self {
        Self { asset_path }
    }

    fn resolve(&self, file_path: &str) -> Option<Vec<u8>> {
        if let Some(asset_path) = &self.asset_path {
            let content = std::fs::read(asset_path.join(file_path));
            if let Ok(data) = content {
                return Some(data);
            }
        }
        Some(EmbeddedAssets::get(file_path)?.data.to_vec())
    }

    /// Whether `index.html` resolves, from `--webpath` or the embedded bundle.
    pub fn has_index(&self) -> bool {
        self.resolve("index.html").is_some()
    }

    /// The web UI entry point, or an explanatory page (503) when this build
    /// has no web UI assets, instead of Rocket's bare 404.
    fn index_or_placeholder(&self) -> (Status, ContentType, Vec<u8>) {
        match self.resolve("index.html") {
            Some(data) => (Status::Ok, ContentType::HTML, data),
            None => {
                let checked = self
                    .asset_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(none; --webpath not set)".to_string());
                let html = missing_index_html(&checked);
                (
                    Status::ServiceUnavailable,
                    ContentType::HTML,
                    html.into_bytes(),
                )
            }
        }
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn missing_index_html(checked_path: &str) -> String {
    let escaped = html_escape(checked_path);
    format!(
        "<!DOCTYPE html><html><head><title>ActivityWatch: web UI missing</title></head>\
<body><h1>The web UI is not installed</h1>\
<p>aw-server is running, but this build has no <code>index.html</code>, \
neither embedded nor in the <code>--webpath</code> directory that was checked: \
<code>{escaped}</code>.</p>\
<p>The API still works: <a href=\"/api/0/info\">/api/0/info</a>. \
Build with <code>AW_WEBUI_DIR</code> pointing at a built aw-webui, or pass \
<code>--webpath</code>. See the <a href=\"https://docs.activitywatch.net/\">docs</a>.</p>\
</body></html>"
    )
}

/// Acquire one of `ServerState`'s request-ordering mutexes, recovering from
/// poisoning.
///
/// `write_lock` and `flush_lock` guard only the ordering of a read-record-write
/// sequence; they protect no data that a panic could leave inconsistent. A
/// panic while a handler held one of them (a bug, or untrusted input reaching
/// an arithmetic overflow, see #873) used to poison the `Mutex`, after which
/// every later `.lock().unwrap()` panicked too — turning one bad request into
/// permanent 500s until restart. Recovering the guard keeps the failure local
/// to the request that caused it.
pub fn lock_ignoring_poison<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// The Datastore is just a cheap handle to the DB worker thread (a crossbeam
// channel sender), which serializes all DB access internally. No mutex is
// needed here — wrapping it in one would serialize all HTTP requests, letting
// a slow query block every heartbeat.
pub struct ServerState {
    pub datastore: Datastore,
    /// Read-only handle on the same database for `/api/0/query`, so query
    /// reads never queue behind heartbeats on the writer's worker (#805).
    /// `None` for in-memory or encrypted databases; queries then use
    /// `datastore`. See `query_datastore`.
    pub reader: Option<Datastore>,
    pub asset_resolver: AssetResolver,
    pub device_id: String,
    /// Cache of query results for finished past periods (see `query_cache`).
    pub query_cache: std::sync::Arc<query_cache::QueryCache>,
    /// Set to false via config (`query_cache = false`) to bypass the cache.
    pub query_cache_enabled: bool,
    /// Time budget for one query request (`query_timeout_secs` in the config);
    /// `None` means unlimited.
    pub query_timeout: Option<std::time::Duration>,
    /// Serializes the read-modify-invalidate sequence in the event write
    /// handlers. Without it, two concurrent replacements of the same event
    /// could each invalidate only their own view of the old range and leave an
    /// intermediate period cached (see `bucket_events_create`).
    pub write_lock: std::sync::Mutex<()>,
    /// Serializes "any pending write overlaps this query? then flush the
    /// writer" in the query endpoint, so a second query cannot slip between a
    /// first one's check and its commit and read the old WAL snapshot.
    pub flush_lock: std::sync::Mutex<()>,
}

impl ServerState {
    /// Build a state with the default (enabled) query cache.
    pub fn new(datastore: Datastore, asset_resolver: AssetResolver, device_id: String) -> Self {
        Self {
            datastore,
            reader: None,
            asset_resolver,
            device_id,
            query_cache: std::sync::Arc::new(query_cache::QueryCache::new()),
            query_cache_enabled: true,
            query_timeout: Some(std::time::Duration::from_secs(300)),
            write_lock: std::sync::Mutex::new(()),
            flush_lock: std::sync::Mutex::new(()),
        }
    }

    /// The datastore queries read from: the reader when there is one.
    pub fn query_datastore(&self) -> &Datastore {
        self.reader.as_ref().unwrap_or(&self.datastore)
    }

    /// Open a read-only WAL handle on `db_path` and attach it as the query
    /// reader, registering it with `query_cache` so uncommitted writes trigger
    /// a flush before overlapping reads (#805, #808).
    ///
    /// Waits for the writer worker to finish opening (migrations and WAL setup)
    /// first. Returns `true` if the reader was attached; on failure logs a
    /// warning and leaves `self.reader` as `None` (falling back to the writer).
    pub fn attach_reader(&mut self, db_path: &str) -> bool {
        if !self.datastore.wait_until_open() {
            warn!("Could not confirm writer datastore opened; keeping queries on the writer");
            return false;
        }
        // Register before flushing so any concurrent write arriving during or
        // after the flush is recorded in `pending_flush`.
        self.query_cache.register_reader();
        if let Err(e) = self.datastore.force_commit() {
            warn!(
                "Could not flush writer datastore before attaching reader, using the writer: {e:?}"
            );
            self.query_cache.unregister_reader();
            return false;
        }
        match Datastore::open_reader(db_path.to_string()) {
            Ok(reader) => {
                self.reader = Some(reader);
                true
            }
            Err(e) => {
                warn!("Could not open a read-only datastore for queries, using the writer: {e:?}");
                self.query_cache.unregister_reader();
                false
            }
        }
    }

    /// Call after anything that creates, deletes, renames or imports buckets:
    /// drops cached query results (the bucket list changed what queries
    /// resolve to). The reader's bucket cache is refreshed lazily on the next
    /// read via the `buckets_changed()` auto-reload in `handle_request`; an
    /// explicit synchronous `reader.reload_buckets()` here would block the
    /// endpoint handler thread waiting for the reader worker, which may be
    /// processing a long-running query.
    pub fn bucket_list_changed(&self) {
        self.query_cache.clear();
    }
}

#[macro_use]
mod util;
mod apikey;
mod authcode;
mod bucket;
mod cors;
mod export;
mod extension_cors;
mod hostcheck;
mod import;
mod query;
pub mod query_cache;
mod settings;

#[cfg(target_os = "android")]
pub(crate) use settings::settings_datastore_key;
pub use util::HttpErrorJson;

#[get("/")]
fn root_index(state: &State<ServerState>) -> (Status, (ContentType, Vec<u8>)) {
    let (status, content_type, body) = state.asset_resolver.index_or_placeholder();
    (status, (content_type, body))
}

#[get("/css/<file..>")]
fn root_css(file: PathBuf, state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file(Path::new("css").join(file), state)
}

#[get("/fonts/<file..>")]
fn root_fonts(file: PathBuf, state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file(Path::new("fonts").join(file), state)
}

#[get("/js/<file..>")]
fn root_js(file: PathBuf, state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file(Path::new("js").join(file), state)
}

#[get("/static/<file..>")]
fn root_static(file: PathBuf, state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file(Path::new("static").join(file), state)
}

#[get("/favicon.ico")]
fn root_favicon(state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file("favicon.ico".into(), state)
}

#[get("/dark.css")]
fn root_dark(state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file("dark.css".into(), state)
}

#[get("/logo.png")]
fn root_logo(state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file("logo.png".into(), state)
}

#[get("/manifest.json")]
fn root_manifest(state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    get_file("manifest.json".into(), state)
}

#[get("/")]
fn server_info(config: &State<AWConfig>, state: &State<ServerState>) -> Json<Info> {
    Json(Info {
        hostname: crate::hostname::hostname_string(),
        version: crate::version::version_string(),
        testing: config.testing,
        profile: crate::config::get_profile().to_string(),
        device_id: state.device_id.clone(),
        writes_failing: state.datastore.writes_failing(),
    })
}

fn get_file(file: PathBuf, state: &State<ServerState>) -> Option<(ContentType, Vec<u8>)> {
    let asset = state.asset_resolver.resolve(&file.display().to_string())?;

    let content_type = file
        .extension()
        .and_then(OsStr::to_str)
        .and_then(ContentType::from_extension)
        .unwrap_or(ContentType::Bytes);

    Some((content_type, asset))
}

pub fn build_rocket(server_state: ServerState, config: AWConfig) -> rocket::Rocket<rocket::Build> {
    info!(
        "Starting aw-server-rust at {}:{}",
        config.address, config.port
    );
    let cors = cors::cors(&config);
    let extension_cors = extension_cors::ExtensionCorsScope::new(&config);
    let hostcheck = hostcheck::HostCheck::new(&config);
    let apikey = apikey::ApiKeyCheck::new(&config);
    let custom_static = config.custom_static.clone();

    let mut rocket = rocket::custom(config.to_rocket_config())
        .attach(cors.clone())
        // Attached before the other request fairings so a blocked extension
        // request is rewritten to the 403 route before they inspect the path.
        .attach(extension_cors)
        .attach(hostcheck)
        .attach(apikey)
        .manage(cors)
        .manage(authcode::AuthCodes::default())
        .manage(server_state)
        .manage(config)
        .mount(
            "/",
            routes![
                root_index,
                root_favicon,
                root_fonts,
                root_css,
                root_js,
                root_static,
                // custom static files
                root_dark,
                root_logo,
                root_manifest
            ],
        )
        .mount("/api/0/info", routes![server_info])
        .mount(
            "/api/0/buckets",
            routes![
                bucket::bucket_new,
                bucket::bucket_delete,
                bucket::buckets_get,
                bucket::bucket_get,
                bucket::bucket_events_get,
                bucket::bucket_events_get_csv,
                bucket::bucket_events_create,
                bucket::bucket_events_heartbeat,
                bucket::bucket_event_count,
                bucket::bucket_events_get_single,
                bucket::bucket_events_delete_by_id,
                bucket::bucket_events_delete_many,
                bucket::bucket_export
            ],
        )
        .mount(
            "/api/0/auth",
            routes![authcode::code_mint, authcode::code_exchange],
        )
        .mount("/api/0/query", routes![query::query])
        .mount(
            "/api/0/import",
            routes![import::bucket_import_json, import::bucket_import_form],
        )
        .mount("/api/0/export", routes![export::buckets_export])
        .mount(
            "/api/0/settings",
            routes![
                settings::setting_get,
                settings::setting_set,
                settings::setting_delete,
                settings::settings_get,
            ],
        )
        .mount("/", rocket_cors::catch_all_options_routes())
        .register(
            "/api",
            catchers![api_bad_request, api_not_found, api_unprocessable],
        );

    // for each custom static directory, mount it at the given name
    for (name, dir) in custom_static {
        let base = format!("/pages/{name}");
        // Rocket panics on both, and a page that can't be shown must not
        // keep the server from recording.
        if !Path::new(&dir).is_dir() {
            error!("Not serving {base}: the custom_static path {dir} is missing, not a folder, or can't be read");
            continue;
        }
        if Origin::parse(&base).is_err() {
            error!("Not serving {base}: the custom_static name can't be used in an address");
            continue;
        }
        info!("Serving {base} custom static directory from {dir}");
        rocket = rocket.mount(base, FileServer::from(dir));
    }
    rocket
}

#[catch(400)]
fn api_bad_request(req: &Request) -> util::HttpErrorJson {
    util::api_error_json(Status::BadRequest, req)
}

#[catch(404)]
fn api_not_found(req: &Request) -> util::HttpErrorJson {
    util::api_error_json(Status::NotFound, req)
}

#[catch(422)]
fn api_unprocessable(req: &Request) -> util::HttpErrorJson {
    util::api_error_json(Status::UnprocessableEntity, req)
}

mod tests {
    #[test]
    fn test_filesystem_resolver() {
        let resolver = super::AssetResolver::new(Some(".".into()));

        let content = resolver.resolve("Cargo.toml").unwrap();

        assert!(String::from_utf8(content).unwrap().contains("aw-server"));
    }

    #[test]
    fn test_missing_index_html_content() {
        // Test the placeholder HTML generation directly — independent of whether
        // this build has embedded assets.
        let html = super::missing_index_html("/nonexistent-webpath");
        assert!(html.contains("/nonexistent-webpath"));
        assert!(html.contains("/api/0/info"));
    }

    #[test]
    fn test_missing_index_html_escapes_path() {
        let html = super::missing_index_html("/path/<evil>&\"chars\"");
        assert!(!html.contains("<evil>"));
        assert!(html.contains("&lt;evil&gt;"));
        assert!(html.contains("&amp;"));
        assert!(html.contains("&quot;"));
    }

    #[test]
    fn test_resolver_without_asset() {
        let resolver = super::AssetResolver::new(Some(".".into()));

        let content = resolver.resolve("Cargo.json");

        assert!(content.is_none());
    }

    #[test]
    fn test_has_index_matches_placeholder() {
        let resolver = super::AssetResolver::new(Some("/nonexistent-webpath".into()));
        let (status, _, _) = resolver.index_or_placeholder();
        assert_eq!(
            resolver.has_index(),
            status == rocket::http::Status::Ok,
            "has_index() must agree with what / serves"
        );
    }

    #[cfg(test)]
    #[test]
    fn attach_reader_opens_wal_reader_and_registers_query_cache() {
        use super::{query_cache::event_range, AssetResolver, ServerState};
        use aw_datastore::Datastore;
        use aw_models::{Bucket, BucketMetadata, Event};
        use chrono::{Duration, Utc};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
        let writer = Datastore::new(db_path.clone(), false);
        let mut state = ServerState::new(writer, AssetResolver::new(None), "test-device".into());

        assert!(state.attach_reader(&db_path));
        assert!(state.reader.is_some());

        let bucket = Bucket {
            bid: None,
            id: "aw-watcher-android".into(),
            _type: "currentwindow".into(),
            client: "aw-android".into(),
            hostname: "phone".into(),
            created: Some(Utc::now()),
            data: serde_json::Map::new(),
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        state.datastore.create_bucket(&bucket).unwrap();
        let event = Event {
            id: None,
            timestamp: Utc::now() - Duration::minutes(30),
            duration: Duration::seconds(42),
            data: serde_json::Map::new(),
        };
        let range = event_range(&event);
        let merged = state.datastore.heartbeat(&bucket.id, event, 5.0).unwrap();
        state
            .query_cache
            .invalidate(vec![event_range(&merged), range]);

        // register_reader() must have run so uncommitted writes mark pending_flush.
        let pending = state.query_cache.pending_overlapping(&[range]);
        assert!(pending.is_some());

        state.datastore.force_commit().unwrap();
        state.query_cache.clear_pending_through(pending.unwrap());
        assert!(state.query_cache.pending_overlapping(&[range]).is_none());

        let events = state
            .query_datastore()
            .get_events(&bucket.id, None, None, None)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].duration, Duration::seconds(42));

        state.reader.as_ref().unwrap().close();
        state.datastore.close();
    }

    #[cfg(test)]
    #[test]
    fn attach_reader_flushes_pre_startup_uncommitted_writes() {
        use super::{query_cache::event_range, AssetResolver, ServerState};
        use aw_datastore::Datastore;
        use aw_models::{Bucket, BucketMetadata, Event};
        use chrono::{Duration, Utc};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
        let writer = Datastore::new(db_path.clone(), false);
        let mut state = ServerState::new(writer, AssetResolver::new(None), "test-device".into());

        let bucket = Bucket {
            bid: None,
            id: "aw-watcher-android".into(),
            _type: "currentwindow".into(),
            client: "aw-android".into(),
            hostname: "phone".into(),
            created: Some(Utc::now()),
            data: serde_json::Map::new(),
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        state.datastore.create_bucket(&bucket).unwrap();
        let event = Event {
            id: None,
            timestamp: Utc::now() - Duration::minutes(30),
            duration: Duration::seconds(17),
            data: serde_json::Map::new(),
        };
        let range = event_range(&event);
        let merged = state.datastore.heartbeat(&bucket.id, event, 5.0).unwrap();
        // Before attach_reader(), has_reader is false so this invalidation does not populate pending_flush.
        state
            .query_cache
            .invalidate(vec![event_range(&merged), range]);
        assert!(state.query_cache.pending_generation().is_none());

        assert!(state.attach_reader(&db_path));

        // Pre-startup uncommitted heartbeat must be immediately visible through the reader without another flush.
        let events = state
            .query_datastore()
            .get_events(&bucket.id, None, None, None)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].duration, Duration::seconds(17));

        state.reader.as_ref().unwrap().close();
        state.datastore.close();
    }

    #[cfg(test)]
    #[test]
    fn attach_reader_returns_false_for_missing_path() {
        use super::{query_cache::event_range, AssetResolver, ServerState};
        use aw_datastore::Datastore;
        use aw_models::Event;
        use chrono::{Duration, Utc};

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.db");
        let writer = Datastore::new_in_memory(false);
        let mut state = ServerState::new(writer, AssetResolver::new(None), "test-device".into());

        assert!(!state.attach_reader(missing.to_str().unwrap()));
        assert!(state.reader.is_none());
        let event = Event {
            id: None,
            timestamp: Utc::now() - Duration::minutes(30),
            duration: Duration::seconds(5),
            data: serde_json::Map::new(),
        };
        state.query_cache.invalidate(vec![event_range(&event)]);
        assert!(state.query_cache.pending_generation().is_none());

        state.datastore.close();
    }
}
