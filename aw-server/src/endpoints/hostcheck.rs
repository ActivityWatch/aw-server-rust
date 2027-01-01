//! Host header check needs to be performed to protect against DNS poisoning
//! attacks[1].
//!
//! Uses a Request Fairing to intercept the request before it's handled.
//! If the Host header is not valid, the request will be rerouted to a
//! BadRequest
//!
//! The check runs on a loopback bind, and on any other bind once the user has
//! set the root-level `hostnames` config key. A request is then only served
//! when the Host header is an IP literal, `localhost`, or a listed hostname. A
//! name that resolves to the server is exactly what a rebinding page controls.
//! A server bound to a loopback address additionally rejects non-loopback IPs.
//!
//! A non-loopback bind with no `hostnames` serves every Host as before (people
//! reach a container or home server by name), and logs a warning at startup.
//!
//! [1]: https://github.com/ActivityWatch/activitywatch/security/advisories/GHSA-v9fg-6g9j-h4x4
use rocket::fairing::Fairing;
use rocket::http::uri::Origin;
use rocket::http::{Method, Status};
use rocket::route::Outcome;
use rocket::{Data, Request, Rocket, Route};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::config::AWConfig;
use crate::endpoints::HttpErrorJson;

static FAIRING_ROUTE_BASE: &str = "/checkheader_fairing";

pub struct HostCheck {
    /// The server is bound to a loopback address, so only loopback IP literals
    /// are accepted (any loopback address counts: 127.0.0.0/8 and ::1, not
    /// just 127.0.0.1, since a rebinding page reaches ::1 or 127.0.0.2 just as
    /// easily).
    loopback_bind: bool,
    /// The bound address, accepted as a Host in addition to the loopback names
    /// (a server bound to 127.0.0.2 is reached as http://127.0.0.2:5600).
    bound_host: Option<IpAddr>,
    /// Whether Host headers are checked at all: a loopback bind always does, any
    /// other bind only when `hostnames` is set.
    validate: bool,
    /// Hostnames the user explicitly allowed in the root-level `hostnames`
    /// config key, lowercased and without a port.
    allowed_hostnames: Vec<String>,
}

impl HostCheck {
    pub fn new(config: &AWConfig) -> HostCheck {
        let loopback_bind = match config.address.parse::<IpAddr>() {
            // to_canonical: ::ffff:127.0.0.1 is the IPv4 loopback too
            Ok(ip) => ip.to_canonical().is_loopback(),
            Err(_) => config.address.eq_ignore_ascii_case("localhost"),
        };
        let allowed_hostnames: Vec<String> = config
            .hostnames
            .iter()
            .map(|hostname| {
                // The 400 shows the Host with its port, so accept it that way.
                let (normalized, looks_like_url) = normalize_configured_hostname(hostname);
                if looks_like_url {
                    warn!(
                        "Configured `hostnames` entry '{}' looks like a URL rather than a \
                         hostname; use the bare hostname (e.g. \"aw.example.com\") so Host \
                         header matching works.",
                        hostname
                    );
                }
                normalized
            })
            .collect();

        let validate = loopback_bind || !allowed_hostnames.is_empty();
        if !validate {
            warn!(
                "Server bound to {} (not loopback) with no `hostnames` configured: \
                 Host header validation is turned off, which exposes the server to \
                 DNS rebinding. List the names it is reached by in the root-level \
                 `hostnames` config key to turn it on.",
                config.address
            );
        }

        HostCheck {
            validate,
            loopback_bind,
            bound_host: config
                .address
                .parse::<IpAddr>()
                .ok()
                .map(|ip| ip.to_canonical()),
            allowed_hostnames,
        }
    }

    /// True if the (port-stripped) Host header value may be served.
    fn is_allowed_host(&self, host: &str) -> bool {
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        if self
            .allowed_hostnames
            .iter()
            .any(|hostname| hostname == &host.to_ascii_lowercase())
        {
            return true;
        }
        match host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical()) {
            // An IP literal cannot be controlled by a rebinding page. On a
            // loopback bind only the loopback addresses and the bound address
            // are served; on a public bind any literal is legitimate.
            Some(ip) => {
                !self.loopback_bind
                    || ip == IpAddr::V4(Ipv4Addr::LOCALHOST)
                    || ip == IpAddr::V6(Ipv6Addr::LOCALHOST)
                    || Some(ip) == self.bound_host
            }
            // A DNS name is not accepted: rebinding is served under one.
            None => false,
        }
    }
}

/// Normalize a configured `hostnames` entry: trim whitespace, strip an
/// optional `:port`, drop one trailing dot, and lowercase. Also reports
/// whether the raw entry looks like a URL (contains `://` or `/`).
pub(super) fn normalize_configured_hostname(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let looks_like_url = trimmed.contains("://") || trimmed.contains('/');
    let without_port = host_without_port(trimmed).unwrap_or(trimmed);
    let normalized = without_port
        .strip_suffix('.')
        .unwrap_or(without_port)
        .to_ascii_lowercase();
    (normalized, looks_like_url)
}

/// Strip the port from a Host header value, keeping IPv6 literals intact:
/// `[::1]:5600` -> `::1`, `localhost:5600` -> `localhost`.
pub(super) fn host_without_port(hostheader: &str) -> Option<&str> {
    match hostheader.strip_prefix('[') {
        Some(rest) => {
            let (host, after) = rest.split_once(']')?;
            host.parse::<Ipv6Addr>().ok()?;
            if !after.is_empty() {
                let port = after.strip_prefix(':')?;
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
            }
            Some(host)
        }
        None => match hostheader.split_once(':') {
            Some((host, port)) => {
                (!port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())).then_some(host)
            }
            None => Some(hostheader),
        },
    }
}

/// Explain a rejected request in terms the operator can act on.
///
/// The `Host` header is user-controlled, so the value is only echoed after
/// control characters are stripped and the length is capped.
fn rejection_message(request: &Request<'_>) -> String {
    const HINT: &str = "If the server is reached by that name, add it to the \
                        root-level `hostnames` config key.";
    match request.headers().get_one("host") {
        None => format!("Missing 'Host' header. {HINT}"),
        Some(hostheader) => {
            let shown: String = hostheader
                .chars()
                .filter(|c| !c.is_control())
                .take(100)
                .collect();
            if host_without_port(hostheader).is_some() {
                format!("Host header '{shown}' is not allowed. {HINT}")
            } else {
                format!("Host header '{shown}' is malformed. {HINT}")
            }
        }
    }
}

/// Create a `Handler` for Fairing error handling
#[derive(Clone)]
struct FairingErrorRoute {}

#[rocket::async_trait]
impl rocket::route::Handler for FairingErrorRoute {
    async fn handle<'r>(
        &self,
        request: &'r Request<'_>,
        _: rocket::Data<'r>,
    ) -> rocket::route::Outcome<'r> {
        let err = HttpErrorJson::new(Status::BadRequest, rejection_message(request));
        Outcome::from(request, err)
    }
}

/// Create a new `Route` for Fairing handling
fn fairing_route() -> Route {
    Route::ranked(1, Method::Get, "/", FairingErrorRoute {})
}

fn redirect_bad_request(request: &mut Request) {
    let uri = FAIRING_ROUTE_BASE.to_string();
    let origin = Origin::parse_owned(uri).unwrap();
    request.set_method(Method::Get);
    request.set_uri(origin);
}

#[rocket::async_trait]
impl Fairing for HostCheck {
    fn info(&self) -> rocket::fairing::Info {
        rocket::fairing::Info {
            name: "HostCheck",
            kind: rocket::fairing::Kind::Ignite | rocket::fairing::Kind::Request,
        }
    }

    async fn on_ignite(&self, rocket: Rocket<rocket::Build>) -> rocket::fairing::Result {
        match self.validate {
            true => Ok(rocket.mount(FAIRING_ROUTE_BASE, vec![fairing_route()])),
            false => Ok(rocket),
        }
    }

    async fn on_request(&self, request: &mut Request<'_>, _: &mut Data<'_>) {
        if !self.validate {
            return;
        }

        // Fetch header
        let hostheader_opt = request.headers().get_one("host");
        if hostheader_opt.is_none() {
            info!("Missing 'Host' header, denying request");
            redirect_bad_request(request);
            return;
        }

        // Parse hostname from host header
        // hostname contains port, which we don't care about and filter out
        let hostheader = hostheader_opt.unwrap();
        let host_opt = host_without_port(hostheader);
        if host_opt.is_none() {
            info!("Host header '{}' not allowed, denying request", hostheader);
            redirect_bad_request(request);
            return;
        }

        // Deny requests to hosts that are neither an IP literal nor allowed
        let host = host_opt.unwrap();
        if !self.is_allowed_host(host) {
            info!("Host header '{}' not allowed, denying request", hostheader);
            redirect_bad_request(request);
        }

        // host header is verified, proceed with request
    }
}

#[cfg(test)]
mod tests {

    use rocket::http::{ContentType, Header, Status};
    use rocket::Rocket;

    use crate::config::AWConfig;
    use crate::endpoints;

    fn setup_testserver(address: String) -> Rocket<rocket::Build> {
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let aw_config = AWConfig {
            address,
            ..AWConfig::default()
        };
        endpoints::build_rocket(state, aw_config)
    }

    fn setup_public_server_with_hostnames(hostnames: Vec<String>) -> Rocket<rocket::Build> {
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let aw_config = AWConfig {
            address: "0.0.0.0".to_string(),
            hostnames,
            ..AWConfig::default()
        };
        endpoints::build_rocket(state, aw_config)
    }

    /// A non-loopback bind with no `hostnames` set keeps serving every Host, as
    /// before: a server reached by name (Docker, a home server) must not lose
    /// its recording on update. Validation turns on only with `hostnames`.
    #[test]
    fn test_public_address_without_hostnames_serves_any_host() {
        let server = setup_testserver("0.0.0.0".to_string());
        let client = rocket::local::blocking::Client::tracked(server).expect("valid instance");

        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .dispatch();
        assert_eq!(res.status(), Status::Ok, "missing Host rejected");

        for host in [
            "aw.example.com:5600",
            "my-nas:5600",
            "rebind.attacker.example",
            "192.168.0.10:5600",
            "localhost:5600",
        ] {
            let res = client
                .get("/api/0/info")
                .header(Header::new("Host", host))
                .dispatch();
            assert_eq!(res.status(), Status::Ok, "Host {host} rejected");
        }
    }

    /// With `hostnames` set on a non-loopback bind, a DNS name that is not
    /// listed (the only thing a rebinding page can serve under) and a missing
    /// Host are refused, and the body names the host and the config key.
    #[test]
    fn test_public_address_with_hostnames_rejects_other_names() {
        let server = setup_public_server_with_hostnames(vec!["aw.example.com".to_string()]);
        let client = rocket::local::blocking::Client::tracked(server).expect("valid instance");

        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest, "missing Host accepted");

        for host in ["rebind.attacker.example:5600", "rebind.attacker.example"] {
            let res = client
                .get("/api/0/info")
                .header(Header::new("Host", host))
                .dispatch();
            assert_eq!(res.status(), Status::BadRequest, "Host {host} accepted");
        }

        let res = client
            .get("/api/0/info")
            .header(Header::new("Host", "other.example.com:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);
        let body = res.into_string().unwrap_or_default();
        assert!(body.contains("other.example.com:5600"), "body: {body}");
        assert!(body.contains("hostnames"), "body: {body}");
    }

    /// With `hostnames` set, IP literals and localhost are still served.
    #[test]
    fn test_public_address_with_hostnames_accepts_ip_literals() {
        let server = setup_public_server_with_hostnames(vec!["aw.example.com".to_string()]);
        let client = rocket::local::blocking::Client::tracked(server).expect("valid instance");

        for host in [
            "192.168.0.10:5600",
            "10.1.2.3:5600",
            "127.0.0.1:5600",
            "localhost:5600",
            "[::1]:5600",
            "[2001:db8::1]:5600",
        ] {
            let res = client
                .get("/api/0/info")
                .header(Header::new("Host", host))
                .dispatch();
            assert_eq!(res.status(), Status::Ok, "Host {host} rejected");
        }
    }

    /// The 400 names the rejected host with its port and says to add it, so an
    /// entry copied from there has to work, on any port.
    #[test]
    fn test_configured_hostname_may_include_port() {
        let server = setup_public_server_with_hostnames(vec![" AW.example.com:5600 ".to_string()]);
        let client = rocket::local::blocking::Client::tracked(server).expect("valid instance");

        for (host, status) in [
            ("aw.example.com:5600", Status::Ok),
            ("aw.example.com", Status::Ok),
            ("other.example.com:5600", Status::BadRequest),
        ] {
            let res = client
                .get("/api/0/info")
                .header(Header::new("Host", host))
                .dispatch();
            assert_eq!(res.status(), status, "Host {host}");
        }
    }

    #[test]
    fn test_configured_hostname_trailing_dot_and_url_detection() {
        let (normalized, looks_like_url) =
            super::normalize_configured_hostname(" AW.example.com.:5600 ");
        assert_eq!(normalized, "aw.example.com");
        assert!(!looks_like_url);

        let (_, looks_like_url) =
            super::normalize_configured_hostname("https://aw.example.com:5600");
        assert!(looks_like_url);

        let (_, looks_like_url) = super::normalize_configured_hostname("aw.example.com/api");
        assert!(looks_like_url);

        let server = setup_public_server_with_hostnames(vec!["aw.example.com.".to_string()]);
        let client = rocket::local::blocking::Client::tracked(server).expect("valid instance");

        for (host, status) in [
            ("aw.example.com:5600", Status::Ok),
            ("aw.example.com.:5600", Status::Ok),
            ("aw.example.com", Status::Ok),
            ("other.example.com:5600", Status::BadRequest),
        ] {
            let res = client
                .get("/api/0/info")
                .header(Header::new("Host", host))
                .dispatch();
            assert_eq!(res.status(), status, "Host {host}");
        }
    }

    /// A hostname the user explicitly configured is served, and only that one.
    #[test]
    fn test_configured_hostname_is_allowed() {
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let aw_config = AWConfig {
            address: "0.0.0.0".to_string(),
            hostnames: vec!["aw.example.com".to_string()],
            ..AWConfig::default()
        };
        let client =
            rocket::local::blocking::Client::tracked(endpoints::build_rocket(state, aw_config))
                .expect("valid instance");

        for host in ["aw.example.com:5600", "AW.Example.com:5600"] {
            let res = client
                .get("/api/0/info")
                .header(Header::new("Host", host))
                .dispatch();
            assert_eq!(res.status(), Status::Ok, "Host {host} rejected");
        }

        let res = client
            .get("/api/0/info")
            .header(Header::new("Host", "other.example.com:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);
    }

    #[test]
    fn test_localhost_address() {
        let server = setup_testserver("127.0.0.1".to_string());
        let client = rocket::local::blocking::Client::tracked(server).expect("valid instance");

        // If Host header is missing we should get a BadRequest
        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);

        // If Host header is not 127.0.0.1 or localhost we should get BadRequest
        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .header(Header::new("Host", "192.168.0.1:1234"))
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);

        // A DNS name is rejected even when it is not a public IP literal
        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .header(Header::new("Host", "rebind.attacker.example:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);

        // If Host header is 127.0.0.1:5600 we should get OK
        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::Ok);

        // If Host header is localhost:5600 we should get OK
        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .header(Header::new("Host", "localhost:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::Ok);

        // If Host header is missing port, we should still get OK
        let res = client
            .get("/api/0/info")
            .header(ContentType::JSON)
            .header(Header::new("Host", "localhost"))
            .dispatch();
        assert_eq!(res.status(), Status::Ok);
    }
}
