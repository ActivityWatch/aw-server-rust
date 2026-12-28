use rocket::http::Method;
use rocket_cors::{AllowedHeaders, AllowedOrigins};

use crate::config::AWConfig;

const EXTENSION_SCHEMES: &[&str] = &["chrome-extension://", "moz-extension://"];

/// Makes the user's `cors` and `cors_regex` entries safe to hand to rocket_cors, which
/// refuses the whole configuration, and so the start of the server, over one bad entry.
///
/// A browser extension in `cors` moves to `cors_regex`, as an exact match: rocket_cors
/// only takes extension origins there. An entry that can't be used is skipped with an
/// error in the log.
pub fn check_origins(config: &mut AWConfig) {
    let mut exact = Vec::new();
    for origin in std::mem::take(&mut config.cors) {
        let extension_id = EXTENSION_SCHEMES
            .iter()
            .find_map(|scheme| origin.strip_prefix(scheme))
            .map(|rest| rest.trim_end_matches('/'));
        match extension_id {
            Some(id) if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => {
                let origin = origin.trim_end_matches('/');
                config.cors_regex.push(format!("^{origin}$"));
            }
            _ if is_usable(AllowedOrigins::some_exact(&[&origin])) => exact.push(origin),
            _ => error!(
                "Ignoring {origin:?} in 'cors' in config.toml: not an address like \"http://localhost:3000\". Patterns go in 'cors_regex'."
            ),
        }
    }
    config.cors = exact;

    config.cors_regex.retain(|pattern| {
        let usable = is_usable(AllowedOrigins::some_regex(&[pattern]));
        if !usable {
            error!("Ignoring {pattern:?} in 'cors_regex' in config.toml: not a valid regular expression.");
        }
        usable
    });
}

fn is_usable(allowed_origins: AllowedOrigins) -> bool {
    rocket_cors::CorsOptions {
        allowed_origins,
        ..Default::default()
    }
    .to_cors()
    .is_ok()
}

pub fn cors(config: &AWConfig) -> rocket_cors::Cors {
    let root_url = format!("http://127.0.0.1:{}", config.port);
    let root_url_localhost = format!("http://localhost:{}", config.port);
    let mut allowed_exact_origins = vec![root_url, root_url_localhost];
    allowed_exact_origins.extend(config.cors.clone());

    if config.testing {
        allowed_exact_origins.push("http://127.0.0.1:27180".to_string());
        allowed_exact_origins.push("http://localhost:27180".to_string());
    }
    let mut allowed_regex_origins = vec![
        "chrome-extension://nglaklhklhcoonedhgnpgddginnjdadi".to_string(),
        // Every version of a mozilla extension has its own ID to avoid fingerprinting, so we
        // unfortunately have to allow all extensions to have access to aw-server.
        // The endpoints this wildcard actually reaches are narrowed to the ones
        // aw-watcher-web needs by the ExtensionCorsScope fairing — see
        // endpoints/extension_cors.rs.
        "moz-extension://.*".to_string(),
    ];
    allowed_regex_origins.extend(config.cors_regex.clone());
    if config.testing {
        allowed_regex_origins.push("chrome-extension://.*".to_string());
    }

    let allowed_origins = AllowedOrigins::some(&allowed_exact_origins, &allowed_regex_origins);
    let allowed_methods = vec![Method::Get, Method::Post, Method::Delete]
        .into_iter()
        .map(From::from)
        .collect();
    let allowed_headers = AllowedHeaders::all(); // TODO: is this unsafe?

    // You can also deserialize this
    rocket_cors::CorsOptions {
        allowed_origins,
        allowed_methods,
        allowed_headers,
        allow_credentials: false,
        ..Default::default()
    }
    .to_cors()
    .expect("Failed to set up CORS")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(cors: &[&str], cors_regex: &[&str]) -> AWConfig {
        let mut config = AWConfig {
            cors: cors.iter().map(|s| s.to_string()).collect(),
            cors_regex: cors_regex.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        check_origins(&mut config);
        // Panics if an entry is left that rocket_cors refuses.
        super::cors(&config);
        config
    }

    #[test]
    fn test_usable_entries_are_kept() {
        let config = checked(&["http://localhost:3000"], &["chrome-extension://.*"]);
        assert_eq!(config.cors, ["http://localhost:3000"]);
        assert_eq!(config.cors_regex, ["chrome-extension://.*"]);
    }

    #[test]
    fn test_extension_in_cors_becomes_an_exact_regex() {
        let config = checked(
            &["chrome-extension://abcdef", "moz-extension://12-ab/"],
            &[],
        );
        assert!(config.cors.is_empty());
        assert_eq!(
            config.cors_regex,
            ["^chrome-extension://abcdef$", "^moz-extension://12-ab$"]
        );
    }

    #[test]
    fn test_unusable_entries_are_skipped_and_the_rest_kept() {
        let config = checked(
            &[
                "*",
                "",
                "localhost:3000",
                "chrome-extension://",
                "chrome-extension://.*",
                "http://nas:5600",
            ],
            &["(", "moz-extension://a"],
        );
        assert_eq!(config.cors, ["http://nas:5600"]);
        assert_eq!(config.cors_regex, ["moz-extension://a"]);
    }
}
