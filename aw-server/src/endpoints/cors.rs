use rocket::fairing::{Fairing, Info};
use rocket::http::Method;
use rocket::{Build, Data, Request, Response, Rocket};
use rocket_cors::{AllowedHeaders, AllowedOrigins};
use std::net::IpAddr;

use crate::config::AWConfig;
use crate::endpoints::hostcheck::{host_without_port, normalize_configured_hostname};

/// Whether the request comes from a page this server delivered: its `Origin` is
/// `http://` followed by the `Host` the request was sent to, and that host is an
/// IP address, `localhost` or a name in `hostnames` (normalized). A website can set
/// neither header. Any other DNS name is not enough: a foreign site can point
/// its own name at this computer (DNS rebinding), and then `Origin` and `Host`
/// agree too.
fn is_own_page(request: &Request<'_>, hostnames: &[String]) -> bool {
    // Preflights keep going through rocket_cors; a page never sends one to itself.
    if request.method() == rocket::http::Method::Options {
        return false;
    }
    let headers = request.headers();
    let (Some(origin), Some(host)) = (headers.get_one("origin"), headers.get_one("host")) else {
        return false;
    };
    origin
        .strip_prefix("http://")
        .is_some_and(|page| page.eq_ignore_ascii_case(host))
        && host_without_port(host).is_some_and(|name| {
            let name = name.strip_suffix('.').unwrap_or(name);
            name.eq_ignore_ascii_case("localhost")
                || name.parse::<IpAddr>().is_ok()
                || hostnames.iter().any(|h| h.eq_ignore_ascii_case(name))
        })
}

struct OwnPage(bool);

/// `rocket_cors` with one exception: requests from the server's own page skip
/// it. Its allow-list is fixed at startup and only knows `127.0.0.1` and
/// `localhost`, so a server bound to `0.0.0.0` answered 403 to every POST of its
/// own web UI when that was opened by IP address.
pub struct OwnPageCors {
    cors: rocket_cors::Cors,
    hostnames: Vec<String>,
}

impl OwnPageCors {
    pub fn new(cors: rocket_cors::Cors, config: &AWConfig) -> OwnPageCors {
        OwnPageCors {
            cors,
            // Read as the Host check reads them, or a page it serves can't write.
            hostnames: config
                .hostnames
                .iter()
                .map(|hostname| normalize_configured_hostname(hostname).0)
                .collect(),
        }
    }
}

#[rocket::async_trait]
impl Fairing for OwnPageCors {
    fn info(&self) -> Info {
        self.cors.info()
    }

    async fn on_ignite(&self, rocket: Rocket<Build>) -> rocket::fairing::Result {
        self.cors.on_ignite(rocket).await
    }

    async fn on_request(&self, request: &mut Request<'_>, data: &mut Data<'_>) {
        // Decided once, before later fairings may rewrite the request.
        let own_page = is_own_page(request, &self.hostnames);
        request.local_cache(|| OwnPage(own_page));
        if !own_page {
            self.cors.on_request(request, data).await;
        }
    }

    async fn on_response<'r>(&self, request: &'r Request<'_>, response: &mut Response<'r>) {
        if !request.local_cache(|| OwnPage(false)).0 {
            self.cors.on_response(request, response).await;
        }
    }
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
    use rocket::http::{ContentType, Header, Method, Status};
    use rocket::local::blocking::Client;

    use crate::config::AWConfig;
    use crate::endpoints;

    fn client(address: &str, cors: &[&str]) -> Client {
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let config = AWConfig {
            address: address.to_string(),
            cors: cors.iter().map(|origin| origin.to_string()).collect(),
            ..AWConfig::default()
        };
        Client::tracked(endpoints::build_rocket(state, config)).expect("valid instance")
    }

    fn request(
        client: &Client,
        method: Method,
        origin: &'static str,
        host: Option<&'static str>,
    ) -> Status {
        let mut request = client
            .req(method, "/api/0/buckets/test")
            .header(ContentType::JSON)
            .header(Header::new("Origin", origin))
            .body(r#"{"type":"test","client":"test","hostname":"test"}"#);
        if let Some(host) = host {
            request.add_header(Header::new("Host", host));
        }
        request.dispatch().status()
    }

    /// Status of creating a bucket from a page at `origin`, on a server open to
    /// the network.
    fn create(origin: &'static str, host: Option<&'static str>) -> Status {
        request(&client("0.0.0.0", &[]), Method::Post, origin, host)
    }

    #[test]
    fn own_page_by_address_may_write_and_delete() {
        for (origin, host) in [
            ("http://192.168.1.50:5600", "192.168.1.50:5600"),
            ("http://[fd00::50]:5600", "[fd00::50]:5600"),
            // port 80 is left out of both headers
            ("http://192.168.1.50", "192.168.1.50"),
        ] {
            let client = client("0.0.0.0", &[]);
            let created = request(&client, Method::Post, origin, Some(host));
            assert_eq!(created, Status::Ok, "{origin}");
            let deleted = request(&client, Method::Delete, origin, Some(host));
            assert_eq!(deleted, Status::Ok, "{origin}");
        }
    }

    #[test]
    fn another_port_on_the_same_address_is_refused() {
        let status = create("http://192.168.1.50:8000", Some("192.168.1.50:5600"));
        assert_eq!(status, Status::Forbidden);
        let status = create("http://192.168.1.50", Some("192.168.1.50:5600"));
        assert_eq!(status, Status::Forbidden);
    }

    #[test]
    fn another_address_is_refused() {
        let status = create("http://192.168.1.51:5600", Some("192.168.1.50:5600"));
        assert_eq!(status, Status::Forbidden);
    }

    #[test]
    fn a_dns_name_is_refused_even_when_it_matches_the_host() {
        for (origin, host) in [
            ("http://evil.example:5600", "evil.example:5600"),
            (
                "http://192.168.1.50.nip.io:5600",
                "192.168.1.50.nip.io:5600",
            ),
            (
                "http://localhost.evil.example:5600",
                "localhost.evil.example:5600",
            ),
        ] {
            // Without `hostnames` the Host check is off, so CORS has to refuse it.
            assert_eq!(create(origin, Some(host)), Status::Forbidden, "{origin}");
        }
    }

    fn client_with_hostname(hostname: &str) -> Client {
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let config = AWConfig {
            address: "0.0.0.0".to_string(),
            hostnames: vec![hostname.to_string()],
            ..AWConfig::default()
        };
        Client::tracked(endpoints::build_rocket(state, config)).expect("valid instance")
    }

    #[test]
    fn a_listed_name_is_read_as_the_host_check_reads_it() {
        for hostname in ["NAS.local", "nas.local:5600", "nas.local."] {
            let status = request(
                &client_with_hostname(hostname),
                Method::Post,
                "http://nas.local:5600",
                Some("nas.local:5600"),
            );
            assert_eq!(status, Status::Ok, "{hostname}");
        }
        let status = request(
            &client_with_hostname("nas.local"),
            Method::Post,
            "http://nas.local.:5600",
            Some("nas.local.:5600"),
        );
        assert_eq!(status, Status::Ok);
    }

    #[test]
    fn a_name_listed_in_hostnames_may_write() {
        let client = client_with_hostname("nas.local");
        let unlisted = request(
            &client,
            Method::Post,
            "http://evil.example:5600",
            Some("evil.example:5600"),
        );
        assert_eq!(unlisted, Status::BadRequest);
        let listed = request(
            &client,
            Method::Post,
            "http://nas.local:5600",
            Some("nas.local:5600"),
        );
        assert_eq!(listed, Status::Ok);
        let other_port = request(
            &client,
            Method::Post,
            "http://nas.local:8000",
            Some("nas.local:5600"),
        );
        assert_eq!(other_port, Status::Forbidden);
    }

    #[test]
    fn another_scheme_is_refused() {
        let status = create("https://192.168.1.50:5600", Some("192.168.1.50:5600"));
        assert_eq!(status, Status::Forbidden);
    }

    #[test]
    fn a_null_origin_is_refused() {
        let status = create("null", Some("192.168.1.50:5600"));
        assert_eq!(status, Status::Forbidden);
    }

    #[test]
    fn an_origin_without_a_host_is_refused() {
        let status = create("http://192.168.1.50:5600", None);
        assert_eq!(status, Status::Forbidden);
    }

    #[test]
    fn a_preflight_is_still_answered_by_the_allow_list() {
        let client = client("0.0.0.0", &[]);
        let response = client
            .options("/api/0/query")
            .header(Header::new("Origin", "http://192.168.1.50:5600"))
            .header(Header::new("Host", "192.168.1.50:5600"))
            .header(Header::new("Access-Control-Request-Method", "POST"))
            .dispatch();
        assert_eq!(response.status(), Status::Forbidden);
    }

    #[test]
    fn a_configured_origin_still_works() {
        let client = client("0.0.0.0", &["http://dashboard.example"]);
        let status = request(
            &client,
            Method::Post,
            "http://dashboard.example",
            Some("192.168.1.50:5600"),
        );
        assert_eq!(status, Status::Ok);
    }

    #[test]
    fn a_loopback_server_still_refuses_a_foreign_host() {
        let client = client("127.0.0.1", &[]);
        let status = request(
            &client,
            Method::Post,
            "http://192.168.1.50:5600",
            Some("192.168.1.50:5600"),
        );
        assert_eq!(status, Status::BadRequest);
    }
}
