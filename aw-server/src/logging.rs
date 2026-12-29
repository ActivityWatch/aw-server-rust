use std::fs;
use std::path::PathBuf;

use fern::colors::{Color, ColoredLevelConfig};

use crate::dirs;

/// Replace the API key in a log line with `***`.
///
/// At debug level Rocket logs each request with its headers and address, and
/// people attach these logs to bug reports. The key is found by its place, not
/// by its value: the logger starts before the config is read, and an old or
/// mistyped key should not be logged either.
fn hide_api_key(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    // ASCII lowercasing keeps the byte offsets. Build it only once, and scan
    // forward for any marker rather than searching each remaining suffix.
    let lower = line.to_ascii_lowercase();
    let mut offset = 0;
    loop {
        let rest = &line[offset..];
        let next = lower[offset..].char_indices().find_map(|(at, _)| {
            ["bearer ", "?token=", "&token="]
                .into_iter()
                .find(|mark| lower[offset + at..].starts_with(mark))
                .map(|mark| (at + mark.len(), mark))
        });
        let Some((start, mark)) = next else {
            out.push_str(rest);
            return out;
        };
        let value = &rest[start..];
        let end = if mark == "bearer " {
            // A quoted header value: up to the closing quote, not an escaped one.
            let mut escaped = false;
            value.find(|c| {
                let closes = c == '\n' || (c == '"' && !escaped);
                escaped = c == '\\' && !escaped;
                closes
            })
        } else {
            // Query values in serialized headers can contain escaped quotes too.
            let mut escaped = false;
            value.find(|c: char| {
                let closes = c.is_whitespace() || matches!(c, '&' | '#') || (c == '"' && !escaped);
                escaped = c == '\\' && !escaped;
                closes
            })
        }
        .unwrap_or(value.len());
        out.push_str(&rest[..start]);
        if end > 0 {
            out.push_str("***");
        }
        offset += start + end;
    }
}

/// Render a single log line.
///
/// `level` is taken as a `Display` so the caller decides whether it is colored:
/// stdout passes a colorized level, the logfile passes the plain one.
fn format_log_line(
    level: &dyn std::fmt::Display,
    target: &str,
    message: &std::fmt::Arguments,
) -> String {
    format!(
        "[{}][{}][{}]: {}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        level,
        target,
        hide_api_key(&message.to_string()),
    )
}

pub fn setup_logger(module: &str, profile: &str, verbose: bool) -> Result<(), fern::InitError> {
    let testing = profile == "testing";
    let mut logfile_path: PathBuf =
        dirs::get_log_dir(module).expect("Unable to get log dir to store logs in");
    fs::create_dir_all(logfile_path.clone()).expect("Unable to create folder for logs");
    // Isolated profile roots (including new-style testing) use a bare filename
    // — the directory already isolates. The `-testing` infix stays only in
    // the legacy shared-root layout so existing log files keep matching.
    let filename = if dirs::legacy_testing_suffix(profile).is_empty() {
        format!("{}_%Y-%m-%dT%H-%M-%S%z.log", module)
    } else {
        format!("{}-testing_%Y-%m-%dT%H-%M-%S%z.log", module)
    };

    logfile_path.push(chrono::Local::now().format(&filename).to_string());

    log_panics::init();

    let colors = ColoredLevelConfig::new()
        .debug(Color::White)
        .info(Color::Green)
        .warn(Color::Yellow)
        .error(Color::Red);

    let default_log_level = if testing || verbose {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Info
    };

    let log_level = std::env::var("LOG_LEVEL").map_or(default_log_level, |level| {
        match level.to_lowercase().as_str() {
            "trace" => log::LevelFilter::Trace,
            "debug" => log::LevelFilter::Debug,
            "info" => log::LevelFilter::Info,
            "warn" => log::LevelFilter::Warn,
            "error" => log::LevelFilter::Error,
            _ => default_log_level,
        }
    });

    let mut dispatch = fern::Dispatch::new().level(log_level);
    // Set some Rocket messages to debug level

    let is_debug = matches!(log_level, log::LevelFilter::Trace | log::LevelFilter::Debug);
    if !is_debug {
        dispatch = dispatch
            .level_for("rocket", log::LevelFilter::Warn)
            // rocket_cors has a lot of unhelpful info messages that spam the log on every request
            // https://github.com/ActivityWatch/activitywatch/issues/975
            .level_for("rocket_cors", log::LevelFilter::Warn)
            .level_for("_", log::LevelFilter::Warn) // Rocket requests
            .level_for("launch_", log::LevelFilter::Warn); // Rocket config info
    }

    dispatch
        // Colored output to stdout
        .chain(
            fern::Dispatch::new()
                .format(move |out, message, record| {
                    out.finish(format_args!(
                        "{}",
                        format_log_line(&colors.color(record.level()), record.target(), message)
                    ))
                })
                .chain(std::io::stdout()),
        )
        // Uncolored output to logfile, so the file doesn't contain ANSI escapes
        .chain(
            fern::Dispatch::new()
                .format(|out, message, record| {
                    out.finish(format_args!(
                        "{}",
                        format_log_line(&record.level(), record.target(), message)
                    ))
                })
                .chain(fern::log_file(logfile_path)?),
        )
        .apply()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{format_log_line, hide_api_key, setup_logger};
    use fern::colors::{Color, ColoredLevelConfig};

    /* disable this test.
     * This is due to it failing in GitHub actions, claiming that the logger
     * has been initialized twice which is not allowed */
    #[ignore]
    #[test]
    fn test_setup_logger() {
        setup_logger("aw-server-rust", "testing", true).unwrap();
    }

    /* The formatting is tested directly rather than through setup_logger, which
     * installs the global logger and so can only ever run once per process. */
    #[test]
    fn test_format_log_line_is_plain_for_logfile() {
        let line = format_log_line(&log::Level::Info, "aw_server::test", &format_args!("hello"));

        assert!(
            !line.contains('\u{1b}'),
            "logfile lines must not contain ANSI escapes, got {line:?}"
        );
        assert!(
            line.ends_with("[INFO][aw_server::test]: hello"),
            "unexpected log line: {line:?}"
        );
    }

    #[test]
    fn test_log_lines_do_not_contain_the_api_key() {
        for (logged, expected) in [
            (
                r#"{"authorization": "Bearer s3cret", "accept": "*/*"}"#,
                r#"{"authorization": "Bearer ***", "accept": "*/*"}"#,
            ),
            // A key with a space, an escaped quote and a backslash in it
            (
                r#"{"authorization": "bearer s3 \"cret\\", "accept": "*/*"}"#,
                r#"{"authorization": "bearer ***", "accept": "*/*"}"#,
            ),
            (
                r#"{"referer": "http://localhost:5600/?token=prefix\"s3cret"}"#,
                r#"{"referer": "http://localhost:5600/?token=***"}"#,
            ),
            (
                r#"{"referer": "http://localhost:5600/?a=1&token=prefix\"s3cret\\", "accept": "*/*"}"#,
                r#"{"referer": "http://localhost:5600/?a=1&token=***", "accept": "*/*"}"#,
            ),
            (
                "GET /?token=s3cret text/html:",
                "GET /?token=*** text/html:",
            ),
            (
                r#""referer": "http://localhost:5600/?a=ü&token=s3%20cret&b=1#/home""#,
                r#""referer": "http://localhost:5600/?a=ü&token=***&b=1#/home""#,
            ),
            (
                "/?token=s3cret Bearer s3cret\nnext line",
                "/?token=*** Bearer ***\nnext line",
            ),
            ("/?token= and nothing else", "/?token= and nothing else"),
            (
                "GET /?token=one&TOKEN=two&token=three&view=é text/html:",
                "GET /?token=***&TOKEN=***&token=***&view=é text/html:",
            ),
            (
                "é /?TOKEN=one&token=&ToKeN=two#尾",
                "é /?TOKEN=***&token=&ToKeN=***#尾",
            ),
        ] {
            assert_eq!(hide_api_key(logged), expected);
            let line = format_log_line(&log::Level::Debug, "_", &format_args!("{logged}"));
            assert!(line.ends_with(expected), "unexpected log line: {line:?}");
        }
    }

    #[test]
    fn test_format_log_line_is_colored_for_stdout() {
        let colors = ColoredLevelConfig::new().info(Color::Green);
        let line = format_log_line(
            &colors.color(log::Level::Info),
            "aw_server::test",
            &format_args!("hello"),
        );

        assert!(
            line.contains('\u{1b}'),
            "stdout lines should keep their color, got {line:?}"
        );
        assert!(line.ends_with("[aw_server::test]: hello"));
    }
}
