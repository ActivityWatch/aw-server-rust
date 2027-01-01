use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rocket::config::Config;
use rocket::data::{Limits, ToByteUnit};
use rocket::log::LogLevel;
use serde::{Deserialize, Serialize};

use crate::dirs;

static PROFILE: OnceLock<String> = OnceLock::new();

/// Return the current profile name (default: "default").
pub fn get_profile() -> &'static str {
    PROFILE.get().map(|s| s.as_str()).unwrap_or("default")
}

/// Set the profile. Idempotent for the same value; panics if called with
/// a conflicting value (would silently redirect to a different datastore).
pub fn set_profile(profile: String) {
    // Use the atomic OnceLock::set result to avoid a TOCTOU race: two callers
    // with different values could both see get()==None before either sets it,
    // causing the loser to silently proceed under the wrong profile.
    match PROFILE.set(profile.clone()) {
        Ok(()) => {} // we set it atomically, done
        Err(_) => {
            // Already set — verify no conflict (duplicate or concurrent same-value call is fine)
            let existing = PROFILE
                .get()
                .expect("set returned Err but get returned None");
            if existing != &profile {
                panic!(
                    "set_profile called with conflicting value: existing={existing:?}, new={profile:?}"
                );
            }
            // same value — idempotent, no action needed
        }
    }
}

/// True when running in the legacy "testing" profile or in debug builds.
pub fn is_testing() -> bool {
    get_profile() == "testing"
}

/// Backwards-compat shim: callers that still use set_testing(bool) convert
/// true → profile "testing" and false → profile "default".
pub fn set_testing(testing: bool) {
    let profile = if testing { "testing" } else { "default" };
    set_profile(profile.to_string());
}

/// Authentication configuration, serialised as `[auth]` in config.toml.
#[derive(Serialize, Deserialize, Default)]
pub struct AWAuthConfig {
    /// Optional API key for Bearer-token authentication.
    /// When set, all `/api/*` endpoints except `/api/0/info` require:
    ///   Authorization: Bearer <api_key>
    /// Leave unset (default) to disable authentication.
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct AWConfig {
    #[serde(default = "default_address")]
    pub address: String,

    #[serde(default = "default_port")]
    pub port: u16,

    #[serde(skip, default = "default_testing")]
    pub testing: bool, // This is not written to the config file (serde(skip))

    #[serde(default = "default_cors")]
    pub cors: Vec<String>,

    #[serde(default = "default_cors")]
    pub cors_regex: Vec<String>,

    /// Hostnames accepted in the `Host` header in addition to IP literals and
    /// `localhost` (a root-level key, like `address` and `port`). Needed when
    /// the server is reached through a name (reverse proxy, container DNS)
    /// rather than an address.
    #[serde(default = "default_cors")]
    pub hostnames: Vec<String>,

    // Authentication settings — serialised as [auth] section.
    #[serde(default)]
    pub auth: AWAuthConfig,

    // A mapping of watcher names to paths where the
    // custom visualizations are located.
    #[serde(default = "default_custom_static")]
    pub custom_static: std::collections::HashMap<String, String>,

    /// Cache query results for finished past periods in memory.
    /// See `endpoints::query_cache`. Set to false to disable.
    #[serde(default = "default_true")]
    pub query_cache: bool,

    /// Time budget for one `/api/0/query` request, in seconds; 0 disables it.
    /// Rocket does not stop a handler when the client disconnects, so without
    /// a budget a query the client already gave up on (web UI timeout, user
    /// navigated away) runs to completion and the retry stacks on top of it
    /// (ActivityWatch/aw-server-rust#805). The budget is checked between
    /// query statements, so one statement always finishes.
    #[serde(default = "default_query_timeout_secs")]
    pub query_timeout_secs: u64,
}

fn default_query_timeout_secs() -> u64 {
    300
}

impl AWConfig {
    /// `query_timeout_secs` as a duration; `None` when disabled (0).
    pub fn query_timeout(&self) -> Option<std::time::Duration> {
        match self.query_timeout_secs {
            0 => None,
            secs => Some(std::time::Duration::from_secs(secs)),
        }
    }
}

impl Default for AWConfig {
    fn default() -> AWConfig {
        AWConfig {
            address: default_address(),
            port: default_port(),
            testing: default_testing(),
            auth: AWAuthConfig::default(),
            cors: default_cors(),
            cors_regex: default_cors(),
            hostnames: default_cors(),
            custom_static: default_custom_static(),
            query_cache: true,
            query_timeout_secs: default_query_timeout_secs(),
        }
    }
}

impl AWConfig {
    /// Makes `address` something the server can listen on, so that a hostname there
    /// doesn't stop it from starting. `localhost` means 127.0.0.1. Any other name
    /// also becomes 127.0.0.1, with an error in the log: that never opens the server
    /// to more of the network than was asked for.
    pub fn check_address(&mut self) {
        if self.address.parse::<std::net::IpAddr>().is_ok() {
            return;
        }
        if !self.address.eq_ignore_ascii_case("localhost") {
            error!(
                "Can't listen on address {:?}: not an IP address. Listening on 127.0.0.1, which only this computer can reach. For every network of this computer use \"0.0.0.0\".",
                self.address
            );
        }
        self.address = default_address();
    }

    pub fn to_rocket_config(&self) -> rocket::Config {
        let mut config;
        if self.testing {
            config = Config::debug_default();
            config.log_level = LogLevel::Debug;
        } else {
            config = Config::release_default()
        };

        // Needed for bucket imports
        let limits = Limits::default()
            .limit("json", 1000u64.megabytes())
            .limit("data-form", 1000u64.megabytes());

        config.address = self.address.parse().unwrap();
        config.port = self.port;
        config.limits = limits;

        config
    }
}

fn default_address() -> String {
    "127.0.0.1".to_string()
}

fn default_cors() -> Vec<String> {
    Vec::<String>::new()
}

fn default_testing() -> bool {
    is_testing()
}

fn default_port() -> u16 {
    if is_testing() {
        5666
    } else {
        5600
    }
}

fn default_custom_static() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::new()
}

fn default_true() -> bool {
    true
}

/// Config filename for a profile.
///
/// Isolated profile roots (including new-style `activitywatch-testing/`) use
/// bare `config.toml` — the directory already isolates. Suffixed
/// `config-testing.toml` remains only in the legacy shared-root layout so
/// existing testing config is not orphaned.
pub fn config_filename(profile: &str) -> String {
    crate::dirs::config_filename(profile)
}

fn get_config_path(profile: &str, config_override: Option<&Path>) -> PathBuf {
    if let Some(config_path) = config_override {
        return config_path.to_path_buf();
    }

    let mut config_path = dirs::get_config_dir().unwrap();
    config_path.push(config_filename(profile));
    config_path
}

/// On top of a new config file. The first three lines are the same as in aw-core's
/// `config.py`; the rest is needed because the section names are commented out here.
const HOW_TO_CHANGE: &str = "\
# These are the default settings, switched off by the # in front of them.
# To change one, remove the # in front of its line, change the value,
# save this file and restart ActivityWatch.
# A name in [brackets] starts a section. To set something in a section,
# remove the # in front of its name too, and write the setting below it.

";

pub fn create_config(profile: &str, config_override: Option<&Path>) -> AWConfig {
    set_profile(profile.to_string());
    let config_path = get_config_path(profile, config_override);
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).expect("Unable to create config dir");
    }

    /* If there is no config file, create a new config file with default values but every value is
     * commented out by default in case we would change a default value at some point in the future */
    if !config_path.is_file() {
        debug!("Writing default commented out config at {:?}", config_path);
        let mut wfile = File::create(config_path.clone()).expect("Unable to create config file");
        let default_config = AWConfig::default();
        let default_config_str =
            toml::to_string(&default_config).expect("Failed to convert default config to string");
        let mut default_config_str_commented = String::new();
        default_config_str_commented.push_str(HOW_TO_CHANGE);
        for line in default_config_str.lines() {
            // Section names too: below an active one, a setting added at the end of the
            // file would belong to that section, and a second [auth] would be an error.
            let hash = if line.is_empty() { "" } else { "#" };
            default_config_str_commented.push_str(&format!("{hash}{line}\n"));
        }
        wfile
            .write_all(&default_config_str_commented.into_bytes())
            .expect("Failed to write config to file");
        wfile.sync_all().expect("Unable to sync config file");
    }

    debug!("Reading config at {:?}", config_path);
    let mut rfile = File::open(config_path).expect("Failed to open config file for reading");
    let mut content = String::new();
    rfile
        .read_to_string(&mut content)
        .expect("Failed to read config as a string");
    let mut aw_config: AWConfig = toml::from_str(&content).expect("Failed to parse config file");
    aw_config.check_address();

    aw_config
}

#[cfg(test)]
mod tests {
    use super::create_config;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use uuid::Uuid;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TestConfigPath {
        root: PathBuf,
        config_path: PathBuf,
    }

    impl TestConfigPath {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join("aw-server-config-tests")
                .join(format!("{name}-{}", Uuid::new_v4()));
            let config_path = root.join("config.toml");

            Self { root, config_path }
        }
    }

    impl Drop for TestConfigPath {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn config_filename_isolated_named_profiles_are_bare() {
        // default and named isolated roots are always config.toml. Suffixed
        // config-testing.toml is filesystem-dependent (legacy shared root) and
        // covered in dirs.rs against fake roots.
        assert_eq!(super::config_filename("default"), "config.toml");
        assert_eq!(super::config_filename("research"), "config.toml");
        assert_eq!(super::config_filename("my-profile"), "config.toml");
    }

    #[test]
    fn new_config_file_says_how_to_change_a_setting() {
        let _lock = TEST_LOCK.lock().unwrap();
        let paths = TestConfigPath::new("how-to-change");
        create_config("default", Some(paths.config_path.as_path()));
        let text = fs::read_to_string(&paths.config_path).unwrap();
        assert!(text.contains("remove the #"));

        // Doing what it says works, also for a setting in a section
        let text = text
            .replace("#port = 5600", "port = 5611")
            .replace("#[auth]", "[auth]\napi_key = \"secret\"");
        fs::write(&paths.config_path, text).unwrap();
        let config = create_config("default", Some(paths.config_path.as_path()));
        assert_eq!(config.port, 5611);
        assert_eq!(config.auth.api_key.as_deref(), Some("secret"));
    }

    #[test]
    fn settings_added_at_the_end_of_a_new_config_file_count() {
        let _lock = TEST_LOCK.lock().unwrap();
        let paths = TestConfigPath::new("added-at-the-end");
        create_config("default", Some(paths.config_path.as_path()));
        let mut text = fs::read_to_string(&paths.config_path).unwrap();
        text.push_str("address = \"0.0.0.0\"\nport = 5611\n[auth]\napi_key = \"secret\"\n");
        fs::write(&paths.config_path, text).unwrap();

        let config = create_config("default", Some(paths.config_path.as_path()));

        assert_eq!(config.address, "0.0.0.0");
        assert_eq!(config.port, 5611);
        assert_eq!(config.auth.api_key.as_deref(), Some("secret"));
        assert!(config.custom_static.is_empty());
    }

    #[test]
    fn create_config_uses_override_path() {
        // create_config sets the PROFILE OnceLock, so these tests must not overlap.
        let _lock = TEST_LOCK.lock().unwrap();
        let paths = TestConfigPath::new("override");
        fs::create_dir_all(paths.config_path.parent().unwrap()).unwrap();
        fs::write(&paths.config_path, "address = \"0.0.0.0\"\nport = 5611\n").unwrap();

        let config = create_config("default", Some(paths.config_path.as_path()));

        assert_eq!(config.address, "0.0.0.0");
        assert_eq!(config.port, 5611);
    }

    /// A hostname as `address` used to stop the server from starting.
    #[test]
    fn create_config_replaces_an_address_that_is_no_ip() {
        let _lock = TEST_LOCK.lock().unwrap();
        for (written, used) in [
            ("localhost", "127.0.0.1"),
            ("LocalHost", "127.0.0.1"),
            ("my-nas", "127.0.0.1"),
            ("", "127.0.0.1"),
            ("::1", "::1"),
            ("192.168.1.10", "192.168.1.10"),
        ] {
            let paths = TestConfigPath::new("address");
            fs::create_dir_all(paths.config_path.parent().unwrap()).unwrap();
            fs::write(&paths.config_path, format!("address = {written:?}\n")).unwrap();

            let config = create_config("default", Some(paths.config_path.as_path()));

            assert_eq!(config.address, used, "address = {written:?}");
            // Panics if the address can't be listened on.
            config.to_rocket_config();
        }
    }

    #[test]
    fn create_config_creates_missing_override_file() {
        let _lock = TEST_LOCK.lock().unwrap();
        let paths = TestConfigPath::new("missing");

        let config = create_config("default", Some(paths.config_path.as_path()));

        assert!(paths.config_path.is_file());
        assert_eq!(config.address, "127.0.0.1");
        assert_eq!(config.port, 5600);
    }
}
