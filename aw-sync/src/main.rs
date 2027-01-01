#![cfg(feature = "cli")]

// What needs to be done:
//  - [x] Setup local sync bucket
//  - [x] Import local buckets and sync events from aw-server (either through API or through creating a read-only Datastore)
//  - [x] Import buckets and sync events from remotes
//  - [x] Add CLI arguments
//     - [x] For which local server to use
//     - [x] For which sync dir to use
//     - [x] Date to start syncing from

#[macro_use]
extern crate log;
extern crate chrono;
extern crate serde;
extern crate serde_json;

use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use std::error::Error;
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

use aw_client_rust::blocking::AwClient;
use aw_client_rust::single_instance::SingleInstanceError;

mod accessmethod;
mod checkpoint;
mod dedupe;
mod dirs;
mod legacy_clean;
mod report;
mod status;
mod sync;
mod sync_wrapper;
mod util;

#[derive(Parser)]
#[clap(version = "0.1", author = "Erik Bjäreholt")]
struct Opts {
    #[clap(subcommand)]
    command: Option<Commands>,

    /// Host of instance to connect to.
    #[clap(long, default_value = "127.0.0.1")]
    host: String,

    /// Port of instance to connect to.
    #[clap(long)]
    port: Option<u16>,

    /// Path to the local aw-server config file.
    #[clap(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Named instance profile (e.g. "default", "testing", "research").
    /// `--testing` is an alias for `--profile testing`. Also reads AW_PROFILE,
    /// which aw-qt exports for the modules it spawns.
    #[clap(long)]
    profile: Option<String>,

    /// Convenience option for using the default testing host and port.
    /// Alias for `--profile testing`.
    #[clap(long)]
    testing: bool,

    /// Full path to sync directory.
    /// If not specified, use AW_SYNC_DIR, then config.toml sync_dir, then ~/ActivityWatchSync
    #[clap(long)]
    sync_dir: Option<PathBuf>,

    /// Enable debug logging.
    #[clap(long)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Daemon subcommand
    /// Starts aw-sync as a daemon, which will sync every 5 minutes.
    Daemon {
        /// Date to start syncing from.
        /// If not specified, start from beginning.
        /// Format: YYYY-MM-DD
        #[clap(long, value_parser=parse_start_date)]
        start_date: Option<DateTime<Utc>>,

        /// Specify buckets to sync using a comma-separated list.
        /// End an entry with `*` for all buckets that start with it.
        /// By default, all buckets are synced.
        #[clap(long, value_parser=parse_bucket_patterns)]
        buckets: Option<::std::vec::Vec<String>>,

        /// Specify buckets to leave out using a comma-separated list, such as
        /// "aw-notify_*,aw-watcher-utilization_*". Applies to push and pull, and
        /// wins over --buckets. What was synced before stays where it is.
        #[clap(long, value_parser=parse_bucket_patterns)]
        exclude_buckets: Option<::std::vec::Vec<String>>,

        /// Mode to sync in. Can be "push", "pull", or "both".
        /// If not given, follows aw-sync's own config.toml: push-only unless
        /// `pull = true` is set there (ActivityWatch/aw-server-rust#714).
        #[clap(long)]
        mode: Option<sync::SyncMode>,

        /// Full path to sync db file
        /// Useful for syncing buckets from a specific db file in the sync directory.
        /// Must be a valid absolute path to a file in the sync directory.
        #[clap(long)]
        sync_db: Option<PathBuf>,
    },

    /// Sync subcommand
    ///
    /// Syncs data between local aw-server and sync directory.
    /// First pulls remote buckets from the sync directory to the local aw-server.
    /// Then pushes local buckets from the aw-server to the local sync directory.
    Sync {
        /// Host(s) to pull from, comma separated or repeated. Pulls all hosts if omitted.
        #[clap(long, value_delimiter = ',')]
        host: Option<Vec<String>>,

        /// Date to start syncing from.
        /// If not specified, start from beginning.
        /// Format: YYYY-MM-DD
        #[clap(long, value_parser=parse_start_date)]
        start_date: Option<DateTime<Utc>>,

        /// Specify buckets to sync using a comma-separated list.
        /// End an entry with `*` for all buckets that start with it.
        /// By default, all buckets are synced.
        #[clap(long, value_parser=parse_bucket_patterns)]
        buckets: Option<::std::vec::Vec<String>>,

        /// Specify buckets to leave out using a comma-separated list, such as
        /// "aw-notify_*,aw-watcher-utilization_*". Applies to push and pull, and
        /// wins over --buckets. What was synced before stays where it is.
        #[clap(long, value_parser=parse_bucket_patterns)]
        exclude_buckets: Option<::std::vec::Vec<String>>,

        /// Mode to sync in. Can be "push", "pull", or "both".
        /// Defaults to "both". Implies advanced sync mode (see below),
        /// since the simple host-based sync mode always does both.
        #[clap(long)]
        mode: Option<sync::SyncMode>,

        /// Full path to sync db file
        /// Useful for syncing buckets from a specific db file in the sync directory.
        /// Must be a valid absolute path to a file in the sync directory.
        #[clap(long)]
        sync_db: Option<PathBuf>,
    },
    /// List buckets and their sync status.
    List {},
    /// Doctor: classify every entry in the sync folder and say why pull is empty.
    ///
    /// 3-level peers come from the same `RemoteDb` walker `pull_all` uses;
    /// 2-level leftovers and unrecognised entries sit on top of that list.
    /// Also prints the last persisted `SyncReport` (what the previous pass did).
    /// Does not create staging files.
    Status {
        /// After the report, delete re-exported `-synced-from-` buckets from
        /// this device's own staging databases (leftovers from before #648;
        /// every reader already ignores them). Peers' files are never touched.
        /// The deletion replicates to every device sharing the sync folder.
        #[clap(long)]
        clean_legacy: bool,

        /// With --clean-legacy: list what would be pruned, change nothing.
        #[clap(long, requires = "clean_legacy")]
        dry_run: bool,
    },
    /// One-off cleanup: collapse exact-duplicate events in `-synced-from-`
    /// buckets (accumulated by pre-#713 pull passes that re-imported the
    /// resume-boundary event on every run).
    ///
    /// Only ever touches buckets carrying the `-synced-from-` marker; a
    /// host's own first-hand buckets are never candidates. Duplicates are
    /// exact matches on (timestamp, duration, data); the lowest-id (first
    /// imported) copy of each group is kept.
    ///
    /// `-synced-from-` is an ID convention, not a bucket type bucket creation
    /// reserves (#649 tracks moving provenance to metadata instead), so
    /// deleting from every matching bucket unattended is refused: without
    /// `--dry-run`, `--bucket` is required, naming buckets you reviewed.
    ///
    /// Note: each duplicate is removed with an individual HTTP call, so
    /// cleaning up tens of thousands of duplicates can take a long time.
    Dedupe {
        /// Restrict to specific bucket id(s), comma separated. Every
        /// `-synced-from-` bucket is checked with `--dry-run`; deleting
        /// requires naming buckets here explicitly.
        #[clap(long, value_parser=parse_list)]
        bucket: Option<::std::vec::Vec<String>>,

        /// Report duplicate counts without deleting anything.
        #[clap(long)]
        dry_run: bool,
    },
}

impl Commands {
    /// Whether the command changes nothing, so that it may run beside the daemon.
    fn is_read_only(&self) -> bool {
        matches!(
            self,
            Commands::Status {
                clean_legacy: false,
                ..
            } | Commands::Status { dry_run: true, .. }
                | Commands::Dedupe { dry_run: true, .. }
        )
    }
}

fn parse_start_date(arg: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    chrono::NaiveDate::parse_from_str(arg, "%Y-%m-%d")
        .map(|nd| nd.and_time(chrono::NaiveTime::MIN).and_utc())
}

fn parse_list(arg: &str) -> Result<Vec<String>, clap::Error> {
    // If the argument is empty or just whitespace, return an empty Vec
    // This handles the case when --buckets is used without a value
    if arg.trim().is_empty() {
        return Ok(vec![]);
    }

    // Otherwise, split by comma, trim each part, and filter out empty strings
    Ok(arg
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

/// `parse_list` for bucket IDs that may end with `*`. A `*` elsewhere would match
/// nothing, and a bucket meant to be left out would be synced: refuse it.
fn parse_bucket_patterns(arg: &str) -> Result<Vec<String>, String> {
    let patterns = parse_list(arg).map_err(|e| e.to_string())?;
    match patterns
        .iter()
        .find(|p| p.strip_suffix('*').unwrap_or(p).contains('*'))
    {
        Some(p) => Err(format!("\"{p}\": * is only allowed at the end")),
        None => Ok(patterns),
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let opts: Opts = Opts::parse();
    let verbose = opts.verbose;

    info!("Started aw-sync...");

    let env_profile = std::env::var("AW_PROFILE").ok();
    let profile = dirs::resolve_profile(
        opts.profile.as_deref(),
        opts.testing,
        env_profile.as_deref(),
    );
    aw_server::dirs::validate_profile(&profile)
        .unwrap_or_else(|e| panic!("Invalid profile name: {e}"));
    aw_server::config::set_profile(profile.clone());

    aw_server::logging::setup_logger("aw-sync", &profile, verbose)?;

    if opts.testing && opts.profile.as_deref().is_some_and(|p| p != "testing") {
        warn!("--testing and --profile {profile} both given; --profile wins, using '{profile}'");
    }
    if profile != "default" {
        info!("Running aw-sync with profile '{profile}'");
    }

    // if sync_dir, set env var
    if let Some(sync_dir) = opts.sync_dir {
        if !sync_dir.is_absolute() {
            Err("Sync dir must be absolute")?
        }

        info!("Using sync dir: {}", sync_dir.display());
        std::env::set_var("AW_SYNC_DIR", sync_dir);
    }

    // Named profiles (and `--profile testing` without `--testing`) must use the
    // profile's own server config / port default, not the CLI testing bool.
    let testing = profile == "testing";
    let server_config = if util::is_loopback_host(&opts.host) {
        util::get_server_config(testing, opts.config.as_deref())?
    } else {
        util::ServerConfig::default_for(testing)
    };
    let port = opts.port.unwrap_or(server_config.port);

    let api_key = server_config.api_key;
    if api_key.is_some() {
        info!("Using API key from server config for authentication");
    }
    let url_host = util::host_for_url(&opts.host);
    // The client name is also the name of its single-instance lock, which the daemon holds as
    // long as it runs. Commands that only read take another one: `status` is what people are
    // asked to run when sync doesn't do what they expect, and then the daemon is running.
    let read_only = opts.command.as_ref().is_some_and(Commands::is_read_only);
    let client_name = if read_only {
        "aw-sync-status"
    } else {
        "aw-sync"
    };
    let client =
        AwClient::new_with_api_key(&url_host, port, client_name, api_key).map_err(|e| {
            match e.downcast_ref() {
                Some(SingleInstanceError::AlreadyRunning) if read_only => {
                    "Another `aw-sync status` or `--dry-run` is still running. \
                 Wait until it is done."
                        .into()
                }
                Some(SingleInstanceError::AlreadyRunning) => {
                    "aw-sync is already running, probably as a module of ActivityWatch. \
                 Stop it first (tray menu: Modules > aw-sync)."
                        .into()
                }
                _ => e,
            }
        })?;

    // if opts.command is None, then we're using the default subcommand (Daemon)
    match opts.command.unwrap_or(Commands::Daemon {
        start_date: None,
        buckets: None,
        exclude_buckets: None,
        mode: None,
        sync_db: None,
    }) {
        // Start daemon
        Commands::Daemon {
            start_date,
            buckets,
            exclude_buckets,
            mode,
            sync_db,
        } => {
            info!("Starting daemon...");

            let effective_buckets = buckets;

            // An explicit --mode always wins and must not depend on config.toml
            // being readable/writable — only touch the config file when no CLI
            // mode was given.
            let effective_mode = if let Some(explicit_mode) = mode {
                info!(
                    "aw-sync: explicit --mode {} overrides config",
                    explicit_mode.as_str()
                );
                explicit_mode
            } else {
                let sync_config_dir = dirs::get_config_dir()?;
                let (sync_config, sync_config_path) =
                    dirs::load_or_create_sync_config(&sync_config_dir)?;
                let effective_mode = dirs::effective_daemon_mode(None, sync_config.daemon.pull);
                info!(
                    "aw-sync config: {} (pull={}) -> daemon mode: {}",
                    sync_config_path.display(),
                    sync_config.daemon.pull,
                    effective_mode.as_str()
                );
                effective_mode
            };

            daemon(
                &client,
                start_date,
                effective_buckets,
                exclude_buckets.unwrap_or_default(),
                sync_db,
                effective_mode,
            )?;
        }
        // Perform sync
        Commands::Sync {
            host,
            start_date,
            buckets,
            exclude_buckets,
            mode,
            sync_db,
        } => {
            let effective_buckets = buckets;

            // Not one of the advanced options: those sync to another place in the
            // sync folder, so leaving a bucket out would write all others again.
            let exclude_buckets = exclude_buckets.unwrap_or_default();

            // If advanced options are provided, use advanced sync mode
            if start_date.is_some()
                || effective_buckets.is_some()
                || sync_db.is_some()
                || mode.is_some()
            {
                let sync_dir = dirs::get_sync_dir()?;
                if let Some(db_path) = &sync_db {
                    info!("Using sync db: {}", db_path.display());

                    if !db_path.is_absolute() {
                        Err("Sync db path must be absolute")?
                    }
                    if !db_path.starts_with(&sync_dir) {
                        Err("Sync db path must be in sync directory")?
                    }
                }

                let sync_spec = sync::SyncSpec {
                    path: sync_dir,
                    path_db: sync_db,
                    buckets: effective_buckets,
                    exclude_buckets,
                    start: start_date,
                };

                let report =
                    sync::sync_run(&client, &sync_spec, mode.unwrap_or(sync::SyncMode::Both))?;
                info!("{}", report.summary_message());
                aw_sync_persist(&report);
            } else {
                // Simple host-based sync mode (backwards compatibility)
                let mut report = sync::SyncReport::new(sync::SyncMode::Both);
                // Pull. A failed pull must not skip this device's push
                // (ActivityWatch/aw-server-rust#875, item 8): record it, keep
                // going, push, then return the first pull error.
                let mut pull_err: Option<Box<dyn Error>> = None;
                match host {
                    Some(hosts) => {
                        for host in hosts
                            .iter()
                            .map(|host| host.trim())
                            .filter(|host| !host.is_empty())
                        {
                            info!("Pulling from host: {}", host);
                            match sync_wrapper::pull(host, &client, &exclude_buckets) {
                                Ok(one) => report.merge(one),
                                Err(e) => {
                                    warn!("Pull from {} failed, continuing: {}", host, e);
                                    report.record_pull_failure(host, &e);
                                    pull_err.get_or_insert(e);
                                }
                            }
                        }
                    }
                    None => {
                        info!("Pulling from all hosts");
                        match sync_wrapper::pull_all_partial(&client, &exclude_buckets) {
                            Ok((one, failure)) => {
                                report.merge(one);
                                if let Some(e) = failure {
                                    report.record_pull_phase_failure(&e);
                                    pull_err = Some(e.into());
                                }
                            }
                            Err(e) => {
                                report.record_pull_phase_failure(&e);
                                pull_err = Some(e);
                            }
                        }
                    }
                }

                // Push. On failure the pull phase already did real work:
                // persist what was pulled before propagating, so
                // `aw-sync status` shows the pull, not just the push.
                info!("Pushing local data");
                match sync_wrapper::push(&client, &exclude_buckets) {
                    Ok(push_report) => report.merge(push_report),
                    Err(e) => {
                        report.record_push_failure(&e);
                        report.finish();
                        info!("{}", report.summary_message());
                        aw_sync_persist(&report);
                        return Err(match pull_err {
                            Some(p) => format!("pull failed: {p}; push failed: {e}").into(),
                            None => e,
                        });
                    }
                }
                report.finish();
                info!("{}", report.summary_message());
                aw_sync_persist(&report);
                if let Some(e) = pull_err {
                    return Err(e);
                }
            }
        }

        // List all buckets
        Commands::List {} => sync::list_buckets(&client)?,
        Commands::Status {
            clean_legacy,
            dry_run,
        } => {
            status::run_status(&client, &opts.host, port, &profile)?;
            if clean_legacy {
                legacy_clean::run_clean_legacy(&client, dry_run)?;
            }
        }
        Commands::Dedupe { bucket, dry_run } => dedupe::run_dedupe(&client, bucket, dry_run)?,
    }

    // Needed to give the datastores some time to commit before program is shut down.
    // 100ms isn't actually needed, seemed to work fine with as little as 10ms, but I'd rather give
    // it some wiggleroom.
    std::thread::sleep(std::time::Duration::from_millis(100));

    Ok(())
}

fn daemon(
    client: &AwClient,
    start_date: Option<DateTime<Utc>>,
    buckets: Option<Vec<String>>,
    exclude_buckets: Vec<String>,
    sync_db: Option<PathBuf>,
    mode: sync::SyncMode,
) -> Result<(), Box<dyn Error>> {
    let (tx, rx) = channel();

    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })?;

    let sync_dir = dirs::get_sync_dir()?;
    if let Some(db_path) = &sync_db {
        info!("Using sync db: {}", db_path.display());

        if !db_path.is_absolute() {
            Err("Sync db path must be absolute")?
        }
        if !db_path.starts_with(&sync_dir) {
            Err("Sync db path must be in sync directory")?
        }
    }

    let sync_spec = sync::SyncSpec {
        path: sync_dir,
        buckets,
        exclude_buckets,
        path_db: sync_db,
        start: start_date,
    };

    loop {
        match sync::sync_run(client, &sync_spec, mode) {
            Ok(report) => {
                info!("{}", report.summary_message());
                aw_sync_persist(&report);
            }
            Err(e) => {
                // A failed cycle (server not yet listening at login, sync folder
                // briefly unavailable) is retried on the next tick. Exiting here
                // made aw-qt restart the daemon until it gave up with a dialog.
                error!("Error during sync cycle, retrying in 5 minutes: {}", e);
            }
        }

        info!("Sync pass done, sleeping for 5 minutes");

        match rx.recv_timeout(Duration::from_secs(300)) {
            Ok(_) | Err(RecvTimeoutError::Disconnected) => {
                info!("Termination signal received, shutting down.");
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                // Continue the loop if the timeout occurs
            }
        }
    }

    Ok(())
}

fn aw_sync_persist(report: &sync::SyncReport) {
    crate::report::persist_last_report_warn(report);
}

#[cfg(test)]
mod tests {
    use super::*;

    // `value_parser=parse_list` already returns a Vec, so these fields must not
    // be treated by clap as multi-value `Vec<String>` (that panics on access with
    // "Mismatch between definition and access").
    #[test]
    fn list_valued_flags_parse() {
        let opts =
            Opts::try_parse_from(["aw-sync", "sync", "--buckets", "a, b", "--host", "h1,h2"])
                .unwrap();
        match opts.command {
            Some(Commands::Sync { buckets, host, .. }) => {
                assert_eq!(buckets, Some(vec!["a".to_string(), "b".to_string()]));
                assert_eq!(host, Some(vec!["h1".to_string(), "h2".to_string()]));
            }
            _ => panic!("expected sync"),
        }

        let opts = Opts::try_parse_from(["aw-sync", "daemon", "--buckets", "x"]).unwrap();
        match opts.command {
            Some(Commands::Daemon { buckets, .. }) => {
                assert_eq!(buckets, Some(vec!["x".to_string()]))
            }
            _ => panic!("expected daemon"),
        }

        let opts = Opts::try_parse_from(["aw-sync", "dedupe", "--bucket", "y,z"]).unwrap();
        match opts.command {
            Some(Commands::Dedupe { bucket, .. }) => {
                assert_eq!(bucket, Some(vec!["y".to_string(), "z".to_string()]))
            }
            _ => panic!("expected dedupe"),
        }
    }

    #[test]
    fn exclude_buckets_parses_and_refuses_a_star_in_the_middle() {
        for command in ["sync", "daemon"] {
            let parse = |flag, value| Opts::try_parse_from(["aw-sync", command, flag, value]);
            match parse("--exclude-buckets", "aw-notify_*, x")
                .unwrap()
                .command
            {
                Some(Commands::Sync {
                    exclude_buckets, ..
                })
                | Some(Commands::Daemon {
                    exclude_buckets, ..
                }) => assert_eq!(
                    exclude_buckets,
                    Some(vec!["aw-notify_*".to_string(), "x".to_string()])
                ),
                _ => panic!("expected {command}"),
            }
            for flag in ["--buckets", "--exclude-buckets"] {
                assert!(parse(flag, "*").is_ok());
                assert!(parse(flag, "a,*_host").is_err());
            }
        }
    }
}
