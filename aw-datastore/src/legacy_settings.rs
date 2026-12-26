//! Carries the Python aw-server's settings (categories, start of day, start of
//! week, landing page, ...) over as part of the legacy import.
//!
//! The Python server keeps them in `settings.json` in its config directory,
//! this server keeps each one as `settings.<key>` in the datastore.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::datastore::DatastoreInstance;

/// Where python aw-server keeps its settings: platformdirs
/// `user_config_dir("activitywatch")`, which on Windows is
/// `%LOCALAPPDATA%\\activitywatch\\activitywatch` and on macOS the same
/// `Application Support` directory as its data.
///
/// Like the legacy database, this is always the default profile's file.
fn default_settings_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let root = dirs::data_local_dir()?
        .join("activitywatch")
        .join("activitywatch");
    #[cfg(not(windows))]
    let root = dirs::config_dir()?.join("activitywatch");
    Some(root.join("aw-server").join("settings.json"))
}

/// Imports the Python server's settings, if there are any and this datastore
/// has none of its own. Problems are logged, never returned: a bad settings
/// file must not cost the user the event import.
pub(crate) fn import_legacy_settings(ds: &DatastoreInstance, conn: &Connection) {
    match default_settings_path() {
        Some(path) => import_settings_file(ds, conn, &path),
        None => warn!("Unable to find the user config dir, legacy settings not imported"),
    }
}

fn import_settings_file(ds: &DatastoreInstance, conn: &Connection, path: &Path) {
    match ds.get_key_values(conn, "settings.%") {
        Ok(existing) if existing.is_empty() => {}
        Ok(_) => {
            info!("Settings already exist, not importing legacy settings");
            return;
        }
        Err(err) => {
            warn!("Unable to read settings, legacy settings not imported: {err:?}");
            return;
        }
    }

    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            info!("No legacy settings found at {}", path.display());
            return;
        }
        Err(err) => {
            warn!(
                "Unable to read legacy settings at {}, not imported: {err}",
                path.display()
            );
            return;
        }
    };
    let settings: serde_json::Map<String, serde_json::Value> = match serde_json::from_str(&contents)
    {
        Ok(settings) => settings,
        Err(err) => {
            warn!(
                "Unable to parse legacy settings at {}, not imported: {err}",
                path.display()
            );
            return;
        }
    };

    let mut imported = 0;
    for (key, value) in &settings {
        // Same limit as the settings endpoint in aw-server.
        if key.len() >= 128 {
            warn!("Skipping legacy setting with too long key: {key}");
            continue;
        }
        match ds.insert_key_value(conn, &format!("settings.{key}"), &value.to_string()) {
            Ok(()) => imported += 1,
            Err(err) => warn!("Failed to import legacy setting '{key}': {err:?}"),
        }
    }
    info!(
        "Imported {imported} legacy setting(s) from {}",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_datastore() -> (Connection, DatastoreInstance) {
        let conn = Connection::open_in_memory().unwrap();
        let ds = DatastoreInstance::new(&conn, true).unwrap();
        (conn, ds)
    }

    fn write_settings(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(&path, contents).unwrap();
        (tmp, path)
    }

    #[test]
    fn existing_settings_are_never_overwritten() {
        let (conn, ds) = new_datastore();
        ds.insert_key_value(&conn, "settings.startOfDay", r#""05:00""#)
            .unwrap();
        let (_tmp, path) = write_settings(r#"{"startOfDay": "09:00", "startOfWeek": "Sunday"}"#);

        import_settings_file(&ds, &conn, &path);

        let settings = ds.get_key_values(&conn, "settings.%").unwrap();
        assert_eq!(settings.len(), 1);
        assert_eq!(settings["settings.startOfDay"], r#""05:00""#);
    }

    #[test]
    fn broken_or_missing_file_imports_nothing() {
        let (conn, ds) = new_datastore();
        for contents in ["{not json", "[1, 2]", ""] {
            let (_tmp, path) = write_settings(contents);
            import_settings_file(&ds, &conn, &path);
        }
        import_settings_file(&ds, &conn, Path::new("/nonexistent/settings.json"));

        assert!(ds.get_key_values(&conn, "settings.%").unwrap().is_empty());
    }

    /// Pins where python aw-server's settings are looked for, derived from the
    /// environment rather than the `dirs` crate (see
    /// `test_legacy_dbfile_path_is_pinned`).
    #[test]
    fn legacy_settings_path_is_pinned() {
        #[cfg(windows)]
        let expected = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap())
            .join("activitywatch")
            .join("activitywatch");
        #[cfg(target_os = "macos")]
        let expected = PathBuf::from(std::env::var("HOME").unwrap())
            .join("Library/Application Support/activitywatch");
        #[cfg(target_os = "linux")]
        let expected = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".config"))
            .join("activitywatch");
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        assert_eq!(
            default_settings_path().unwrap(),
            expected.join("aw-server").join("settings.json")
        );
    }
}
