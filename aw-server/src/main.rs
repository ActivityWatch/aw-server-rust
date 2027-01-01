#[macro_use]
extern crate log;

use std::env;
use std::path::PathBuf;

/// What a pre-bind probe of the configured address found.
#[derive(Debug)]
enum PortProbe {
    /// Nothing accepted a connection (or the address is not an IP literal):
    /// let Rocket bind and report any error itself.
    NotListening,
    /// An ActivityWatch server answered; the message says how to reach it.
    ActivityWatch(String),
    /// Something else owns the port.
    Other,
}

/// Probe `host:port` to see whether ActivityWatch is already listening there.
///
/// Uses a single connection, so a listener that vanishes between a separate
/// "is anything there?" connect and the identifying request cannot turn a
/// now-free port into a spurious "in use" exit. Sends a plain HTTP/1.0 GET to
/// `/api/0/info` using only std networking (no extra dependency).
fn probe_port(host: &str, port: u16) -> PortProbe {
    use std::net::{IpAddr, SocketAddr, TcpStream};
    use std::time::Duration;

    // Rocket binds `address` as an IpAddr, so parse it the same way. This also
    // handles IPv6 literals, which the previous `format!("{host}:{port}")` form
    // could not parse and therefore silently skipped.
    let Ok(ip) = host.parse::<IpAddr>() else {
        return PortProbe::NotListening;
    };
    let addr = SocketAddr::new(ip, port);
    match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
        Ok(stream) => {
            identify_aw(stream, addr, port).map_or(PortProbe::Other, PortProbe::ActivityWatch)
        }
        Err(_) => PortProbe::NotListening,
    }
}

/// Returns a human-readable message if the connected listener responds as an
/// ActivityWatch server; `None` when it is something unrecognised.
fn identify_aw(
    mut stream: std::net::TcpStream,
    addr: std::net::SocketAddr,
    port: u16,
) -> Option<String> {
    use std::io::{Read, Write};
    use std::net::IpAddr;
    use std::time::{Duration, Instant};

    // A per-read/write timeout bounds each operation, not the whole exchange; the
    // response read below is additionally size- and deadline-bounded so a chatty
    // listener cannot stall startup, and the write timeout stops a listener that accepts but never reads
    // from blocking us in write_all.
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_millis(500)))
        .ok()?;

    // IPv6 literals must be bracketed in the Host header (RFC 7230).
    let host_header = match addr.ip() {
        IpAddr::V6(_) => format!("[{}]", addr.ip()),
        ip => ip.to_string(),
    };
    let req = format!(
        "GET /api/0/info HTTP/1.0\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;

    // `set_read_timeout` applies to each read, not the whole response, so a listener
    // trickling one byte per read would otherwise keep us here for hours. Bound both
    // the bytes buffered and the total time spent reading.
    const MAX_RESPONSE: usize = 16 * 1024;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    while buf.len() < MAX_RESPONSE {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        stream
            .set_read_timeout(Some(remaining.min(Duration::from_millis(500))))
            .ok()?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n.min(MAX_RESPONSE - buf.len())]),
            // A slow response may pause between chunks without exceeding the
            // overall deadline. Keep waiting, but never reset that deadline.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
    let buf = String::from_utf8_lossy(&buf);

    // Only a successful info response identifies a server: an error page from
    // another service may carry similar JSON fields.
    let mut status = buf.lines().next()?.split_whitespace();
    if !status.next()?.starts_with("HTTP/") || status.next()? != "200" {
        return None;
    }
    // Body starts after the first blank line; tolerate bare-LF servers.
    let (_, body) = buf
        .split_once("\r\n\r\n")
        .or_else(|| buf.split_once("\n\n"))?;
    let v: serde_json::Value = serde_json::from_str(body.trim()).ok()?;

    // Verify it looks like an ActivityWatch info payload. Requiring the
    // AW-specific hostname/device_id fields (not just a version substring)
    // avoids misreading an unrelated service that happens to serve JSON.
    // Python servers and Rust version overrides need not include a language suffix.
    let version = v["version"].as_str()?;
    let hostname = v["hostname"].as_str()?;
    v["device_id"].as_str()?;

    let display_host = display_host(addr.ip());
    Some(format!(
        "ActivityWatch server {version} ({hostname}) is already running on \
         port {port}; open http://{display_host}:{port} in your browser or stop it first"
    ))
}

/// The address to tell the user to open in a browser.
///
/// A server bound to a specific LAN address does not answer on `localhost`,
/// so only loopback and wildcard bindings map to the friendly name.
fn display_host(ip: std::net::IpAddr) -> String {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(ip) if ip.is_loopback() || ip.is_unspecified() => "localhost".to_string(),
        IpAddr::V6(ip) if ip.is_loopback() || ip.is_unspecified() => "localhost".to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
        ip => ip.to_string(),
    }
}

#[cfg(test)]
mod port_probe_tests {
    use super::{probe_port, PortProbe};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    fn probe_response(body: &str) -> Option<String> {
        probe_delayed_response(body, Duration::ZERO)
    }

    fn probe_delayed_response(body: &str, delay: Duration) -> Option<String> {
        let response = format!(
            "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        probe_raw_response(response, body.len(), delay)
    }

    fn probe_raw_response(response: String, body_len: usize, delay: Duration) -> Option<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let split = response.len() - body_len / 2;
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            assert!(request.starts_with(b"GET /api/0/info HTTP/1.0\r\n"));
            stream.write_all(&response.as_bytes()[..split]).unwrap();
            thread::sleep(delay);
            // The deadline test deliberately closes the client before this write.
            let _ = stream.write_all(&response.as_bytes()[split..]);
        });
        let result = probe_port("127.0.0.1", port);
        server.join().unwrap();
        match result {
            PortProbe::ActivityWatch(msg) => Some(msg),
            PortProbe::Other => None,
            PortProbe::NotListening => panic!("the listener was there"),
        }
    }

    const INFO: &str = r#"{"version":"v0.13.2","hostname":"test-host","device_id":"test-device"}"#;

    #[test]
    fn rejects_info_payload_with_error_status() {
        let response =
            format!("HTTP/1.0 404 Not Found\r\nContent-Type: application/json\r\n\r\n{INFO}");
        assert!(probe_raw_response(response, INFO.len(), Duration::ZERO).is_none());
    }

    #[test]
    fn identifies_bare_lf_response() {
        let response = format!("HTTP/1.0 200 OK\nContent-Type: application/json\n\n{INFO}");
        assert!(probe_raw_response(response, INFO.len(), Duration::ZERO).is_some());
    }

    /// A port nobody accepts on must let Rocket bind, not exit as "in use".
    #[test]
    fn released_port_is_not_reported_in_use() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(matches!(
            probe_port("127.0.0.1", port),
            PortProbe::NotListening
        ));
    }

    #[test]
    fn identifies_response_delayed_past_per_read_timeout() {
        assert!(probe_delayed_response(
            r#"{"version":"v0.13.2","hostname":"test-host","device_id":"test-device"}"#,
            Duration::from_millis(800),
        )
        .is_some());
    }

    #[test]
    fn rejects_response_delayed_past_total_deadline() {
        assert!(probe_delayed_response(
            r#"{"version":"v0.13.2","hostname":"test-host","device_id":"test-device"}"#,
            Duration::from_millis(2500),
        )
        .is_none());
    }

    #[test]
    fn identifies_python_server_without_language_suffix() {
        let result = probe_response(
            r#"{"version":"v0.13.2","hostname":"test-host","device_id":"test-device","testing":false}"#,
        )
        .expect("Python's info payload must be recognised");
        assert!(result.contains("ActivityWatch server v0.13.2 (test-host) is already running"));
    }

    #[test]
    fn display_host_prefers_localhost_for_loopback_and_wildcard() {
        use super::display_host;
        use std::net::IpAddr;
        assert_eq!(display_host("127.0.0.1".parse().unwrap()), "localhost");
        assert_eq!(display_host("0.0.0.0".parse().unwrap()), "localhost");
        assert_eq!(display_host("::1".parse().unwrap()), "localhost");
        assert_eq!(display_host("::".parse().unwrap()), "localhost");
        assert_eq!(
            display_host("192.168.1.10".parse::<IpAddr>().unwrap()),
            "192.168.1.10"
        );
        assert_eq!(display_host("fd00::5".parse().unwrap()), "[fd00::5]");
    }

    #[test]
    fn identifies_rust_server_with_language_suffix() {
        assert!(probe_response(
            r#"{"version":"v0.14.0 (rust)","hostname":"test-host","device_id":"test-device","testing":false}"#,
        )
        .is_some());
    }

    #[test]
    fn rejects_unrelated_or_malformed_info_payloads() {
        for body in [
            r#"{"version":"python 3.11"}"#,
            r#"{"version":"v0.13.2","hostname":"test-host"}"#,
            r#"{"version":13,"hostname":"test-host","device_id":"test-device"}"#,
            "not JSON",
        ] {
            assert!(probe_response(body).is_none(), "unexpected match: {body}");
        }
    }
}

/// Returns a per-OS hint for locating the process that owns a port.
fn port_owner_hint(port: u16) -> String {
    if cfg!(target_os = "windows") {
        format!("netstat -ano | findstr :{port}")
    } else if cfg!(target_os = "macos") {
        format!("lsof -i :{port}")
    } else {
        format!("ss -ltnp | grep :{port}  (or: lsof -i :{port})")
    }
}

use clap::crate_version;
use clap::Parser;

use aw_server::*;

#[cfg(target_os = "linux")]
use sd_notify::NotifyState;
#[cfg(all(target_os = "linux", target_arch = "x86"))]
extern crate jemallocator;
#[cfg(all(target_os = "linux", target_arch = "x86"))]
#[global_allocator]
static ALLOC: jemallocator::Jemalloc = jemallocator::Jemalloc;

/// Rust server for ActivityWatch
#[derive(Parser)]
#[clap(version = crate_version!(), author = "Johan Bjäreholt, Erik Bjäreholt, et al.")]
struct Opts {
    /// Named instance profile (e.g. "default", "testing", "research").
    /// Drives the isolated directory root (and legacy testing-filename fallback).
    /// Defaults to "testing" in debug builds, "default" in release builds.
    #[clap(long)]
    profile: Option<String>,

    /// Run in testing mode (alias for --profile testing)
    #[clap(long)]
    testing: bool,

    /// Verbose output
    #[clap(long)]
    verbose: bool,

    /// Address to listen to
    #[clap(long)]
    host: Option<String>,

    /// Port to listen on
    #[clap(long)]
    port: Option<String>,

    /// Path to database override
    /// Also implies --no-legacy-import if no db found
    #[clap(long)]
    dbpath: Option<String>,

    /// Path to config file override
    #[clap(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Path to webui override
    #[clap(long)]
    webpath: Option<String>,

    /// Mapping of custom static paths to serve, in the format: watcher1=/path,watcher2=/path2
    #[clap(long)]
    custom_static: Option<String>,

    /// Device ID override
    #[clap(long)]
    device_id: Option<String>,

    /// Don't import from aw-server-python if no aw-server-rust db found
    #[clap(long)]
    no_legacy_import: bool,

    /// Explicitly (re-)run the legacy (Python aw-server) database import,
    /// even if this datastore was already initialized. Use this when the
    /// automatic import did not run because aw-server-rust had already
    /// started once before (ActivityWatch/aw-server-rust#546), or to pull
    /// in a legacy database with `--dbpath` set (which otherwise implies
    /// `--no-legacy-import`). Re-running is safe: already-imported events
    /// are skipped instead of duplicated.
    #[clap(long)]
    import_legacy: bool,

    /// Override the path to the legacy aw-server (Python) database to
    /// import from. Defaults to the standard
    /// `<data-dir>/activitywatch/aw-server/peewee-sqlite.v2.db` location.
    #[clap(long)]
    legacy_dbpath: Option<String>,

    /// Encryption key for the database (requires 'encryption' feature).
    /// Can also be set via the AW_DB_PASSWORD environment variable.
    /// WARNING: passing a password on the command line may expose it in process listings.
    #[clap(long, env = "AW_DB_PASSWORD")]
    #[cfg(any(feature = "encryption", feature = "encryption-vendored"))]
    db_password: Option<String>,
}

#[rocket::main]
#[allow(clippy::result_large_err)]
async fn main() -> Result<(), rocket::Error> {
    let opts: Opts = Opts::parse();

    // Clear sensitive env vars immediately after parse, before setup_logger can start
    // background threads (std::env::remove_var is not thread-safe on all platforms).
    #[cfg(any(feature = "encryption", feature = "encryption-vendored"))]
    std::env::remove_var("AW_DB_PASSWORD");

    // Resolve profile: --profile wins; --testing is an alias for "testing";
    // debug builds default to "testing" (preserving prior behaviour).
    let profile: String = match opts.profile {
        Some(p) => {
            if opts.testing && p != "testing" {
                warn!(
                    "--testing and --profile {} both given; --profile wins, using '{}'",
                    p, p
                );
            }
            p
        }
        None => match std::env::var("AW_PROFILE") {
            // aw-qt exports AW_PROFILE for the modules it spawns, so a profile
            // set on the launcher propagates without every module growing a flag.
            Ok(p) if !p.is_empty() => p,
            _ => {
                if opts.testing || cfg!(debug_assertions) {
                    "testing".to_string()
                } else {
                    "default".to_string()
                }
            }
        },
    };

    dirs::validate_profile(&profile).unwrap_or_else(|e| panic!("Invalid profile name: {e}"));
    // set_profile must run before setup_logger: get_log_dir reads the
    // process-global profile via appname(), and named profiles otherwise
    // land in the shared cache dir (ActivityWatch/activitywatch#1399).
    config::set_profile(profile.clone());

    logging::setup_logger("aw-server-rust", &profile, opts.verbose)
        .expect("Failed to setup logging");

    if profile != "default" {
        info!("Running server with profile '{}'", profile);
    }

    let mut config = config::create_config(&profile, opts.config.as_deref());

    // set host if overridden
    if let Some(host) = opts.host {
        config.address = host;
        config.check_address();
    }

    // set port if overridden
    if let Some(port) = opts.port {
        config.port = port.parse().unwrap();
    }

    // set custom_static if overridden, transform into map
    if let Some(custom_static_str) = opts.custom_static {
        let custom_static_map: std::collections::HashMap<String, String> = custom_static_str
            .split(',')
            .map(|s| {
                let mut split = s.split('=');
                let key = split.next().unwrap().to_string();
                let value = split.next().unwrap().to_string();
                (key, value)
            })
            .collect();
        config.custom_static.extend(custom_static_map);

        // validate paths, log error if invalid
        // remove invalid paths
        for (name, path) in config.custom_static.clone().iter() {
            if !std::path::Path::new(path).exists() {
                error!("custom_static path for {} does not exist ({})", name, path);
                config.custom_static.remove(name);
            }
        }
    }

    // If the port is already occupied, emit a helpful message before Rocket
    // produces a generic "Address already in use" IO error. This runs before the
    // datastore is opened so a port conflict never interrupts a legacy import or
    // leaves a half-initialised database behind, and so exit() has nothing to clean up.
    match probe_port(&config.address, config.port) {
        PortProbe::NotListening => {}
        PortProbe::ActivityWatch(msg) => {
            error!("{}", msg);
            std::process::exit(1);
        }
        PortProbe::Other => {
            error!(
                "Port {} is already in use by another program. \
                 To identify it, run: {}",
                config.port,
                port_owner_hint(config.port)
            );
            std::process::exit(1);
        }
    }

    // Set db path if overridden
    let db_path: String = if let Some(dbpath) = opts.dbpath.clone() {
        dbpath
    } else {
        dirs::db_path(&profile)
            .expect("Failed to get db path")
            .to_str()
            .unwrap()
            .to_string()
    };
    info!("Using DB at path {:?}", db_path);

    let asset_path = opts.webpath.map(PathBuf::from);
    info!("Using aw-webui assets at path {:?}", asset_path);

    // Only use legacy import if opts.dbpath is not set and this is the
    // default profile (the python database it reads is the default one, so a
    // fresh named/testing profile would otherwise copy in the user's real
    // data), unless the user explicitly asked for it via --import-legacy.
    let auto_legacy_import = opts.dbpath.is_none() && profile == "default";
    // Windows: a database just migrated out of v0.14.0's Roaming location was
    // created by v0.14.0, whose first-start import looked for the Python
    // database in the wrong place and so imported nothing. Run that import
    // once now (idempotent: events already present are skipped). This can
    // only happen once, since the migration itself only happens once.
    let recover_v0140_import = auto_legacy_import && dirs::migrated_v0140_default_database();
    if recover_v0140_import && !opts.no_legacy_import {
        info!(
            "Database was migrated from the v0.14.0 location; running the Python \
             aw-server import that v0.14.0 skipped (if a Python database exists)"
        );
    }
    let legacy_import_opts = aw_datastore::LegacyImportOptions {
        enabled: !opts.no_legacy_import && (auto_legacy_import || opts.import_legacy),
        force: opts.import_legacy || recover_v0140_import,
        db_path_override: opts.legacy_dbpath.clone(),
        ..Default::default()
    };
    if opts.dbpath.is_some() && !opts.import_legacy {
        info!(
            "Since custom dbpath is set, --no-legacy-import is implied \
             (pass --import-legacy to run it anyway)"
        );
    }

    let device_id: String = if let Some(id) = opts.device_id {
        id
    } else {
        device_id::get_device_id()
    };

    let reader_db_path = db_path.clone();
    #[cfg(any(feature = "encryption", feature = "encryption-vendored"))]
    let reader_supported = opts.db_password.is_none();
    #[cfg(not(any(feature = "encryption", feature = "encryption-vendored")))]
    let reader_supported = true;

    #[cfg(any(feature = "encryption", feature = "encryption-vendored"))]
    let datastore = match opts.db_password {
        Some(key) if key.is_empty() => {
            // SQLCipher silently treats PRAGMA key '' as no encryption — reject early so
            // callers don't end up with a plaintext database while believing it is encrypted.
            panic!("--db-password / AW_DB_PASSWORD must not be empty; aborting to prevent silent plaintext storage");
        }
        Some(key) => {
            info!("Using encrypted database (SQLCipher)");
            aw_datastore::Datastore::new_encrypted_with_legacy_import_opts(
                db_path,
                key,
                legacy_import_opts,
            )
        }
        None => aw_datastore::Datastore::new_with_legacy_import_opts(db_path, legacy_import_opts),
    };
    #[cfg(not(any(feature = "encryption", feature = "encryption-vendored")))]
    {
        if std::env::var("AW_DB_PASSWORD").is_ok() {
            panic!(
                "AW_DB_PASSWORD is set but this binary was not compiled with encryption support. \
                 Refusing to start with an unencrypted database when the user requested encryption. \
                 Rebuild with the 'encryption' or 'encryption-vendored' feature, or unset \
                 AW_DB_PASSWORD to use an unencrypted database."
            );
        }
    }
    #[cfg(not(any(feature = "encryption", feature = "encryption-vendored")))]
    let datastore =
        aw_datastore::Datastore::new_with_legacy_import_opts(db_path, legacy_import_opts);

    // Without a database every request fails and nothing is recorded, while
    // /info still answers. Stop instead, so that whoever started us notices.
    let opened = datastore.wait_until_open();
    // Checked first: the worker sets this before the steps that can panic on a
    // write-protected file, so the hint applies when it died too.
    if datastore.is_write_protected() {
        error!(
            "Could not open the database at {reader_db_path} for writing, so nothing can be \
             recorded. The file or its folder is write-protected (check its permissions or \
             whether it is on a read-only mount). Stopping."
        );
        std::process::exit(1);
    }
    if !opened {
        error!(
            "Could not open the database at {reader_db_path}, so nothing can be recorded. \
             Stopping. The reason is in the error above."
        );
        std::process::exit(1);
    }

    // A second, read-only handle for queries (#805). Opened only once the
    // writer has initialized (migrations, legacy import): any request on it
    // returns after that. Encrypted databases keep using the writer.
    let reader = if reader_supported {
        match aw_datastore::Datastore::open_reader(reader_db_path) {
            Ok(reader) => Some(reader),
            Err(e) => {
                warn!("Could not open a read-only datastore for queries, using the writer: {e:?}");
                None
            }
        }
    } else {
        None
    };

    let asset_resolver = endpoints::AssetResolver::new(asset_path.clone());
    if !asset_resolver.has_index() {
        warn!(
            "No aw-webui index.html found (checked --webpath {:?} and the embedded bundle); \
             the API works, but / will show a 'web UI missing' page. \
             Rebuild with AW_WEBUI_DIR set or pass --webpath.",
            asset_path
        );
    }

    // Rocket owns the server state; keep a handle so the DB can be closed
    // (final commit + WAL checkpoint) after a graceful shutdown.
    let datastore_handle = datastore.clone();
    // The read-only handle (#807) has its own worker; close it too, or that
    // worker logs the same spurious "DB worker quitting" ERROR on shutdown.
    let reader_handle = reader.clone();
    let server_state = endpoints::ServerState {
        reader,
        query_cache_enabled: config.query_cache,
        query_timeout: config.query_timeout(),
        // Even if legacy_import is set to true it is disabled on Android so
        // it will not happen there
        ..endpoints::ServerState::new(datastore, asset_resolver, device_id)
    };
    // Inform the query cache that a reader handle was opened, so pending_flush
    // is populated for write–read race detection (#808).
    if server_state.reader.is_some() {
        server_state.query_cache.register_reader();
    }

    let _rocket = endpoints::build_rocket(server_state, config)
        .ignite()
        .await?;
    #[cfg(target_os = "linux")]
    let _ = sd_notify::notify(true, &[NotifyState::Ready]);
    let launched = _rocket.launch().await;
    // Commit the open batch and checkpoint the WAL before exiting. Otherwise
    // the worker only notices the dropped handles (logging a spurious
    // "DB worker quitting" ERROR) and commits in a race with process exit.
    // Reader first, so the writer's WAL checkpoint is not held back by it.
    if let Some(reader) = &reader_handle {
        reader.close();
    }
    datastore_handle.close();
    launched?;

    Ok(())
}
