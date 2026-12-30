//! One-time exchange codes, so a launcher can open the dashboard without
//! putting the API key in the address.
//!
//! A launcher that holds the API key (aw-tauri in mini mode) calls
//! `POST /api/0/auth/code` with its Bearer key and gets a short-lived,
//! single-use code. It appends `#code=<code>` to its existing dashboard URL,
//! preserving the host chosen to reach its own server. In particular, aw-tauri
//! must not replace its explicit loopback address with `localhost`.
//! The page `POST`s the code to `/api/0/auth/exchange` (public, since
//! the browser has no key yet) and receives the key, then drops the fragment.
//! What stays in `/proc/<pid>/cmdline` and browser history is a code that no
//! longer works.
//!
//! Codes live in memory only, expire after [`CODE_TTL`], and work once.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rocket::data::{Data, ToByteUnit};
use rocket::http::Status;
use rocket::serde::json::Json;
use rocket::State;
use serde::{Deserialize, Serialize};

use crate::config::AWConfig;
use crate::endpoints::HttpErrorJson;

/// How long a minted code stays valid.
const CODE_TTL: Duration = Duration::from_secs(30);

/// Most codes alive at once. A launcher mints one per click; a larger number
/// means something is looping, so refuse rather than grow without bound.
const MAX_LIVE_CODES: usize = 16;

/// Largest exchange request, in bytes. The caller has not shown a key, so the
/// server-wide JSON limit (sized for imports) would let anyone fill the memory.
const MAX_EXCHANGE_BODY: u64 = 1024;

#[derive(Default)]
pub struct AuthCodes {
    codes: Mutex<HashMap<String, Instant>>,
}

impl AuthCodes {
    fn mint(&self, now: Instant) -> Option<String> {
        let mut codes = self.codes.lock().unwrap_or_else(|e| e.into_inner());
        codes.retain(|_, expires| *expires > now);
        if codes.len() >= MAX_LIVE_CODES {
            return None;
        }
        // 122 random bits from the OS generator; not guessable within the TTL.
        let code = uuid::Uuid::new_v4().simple().to_string();
        codes.insert(code.clone(), now + CODE_TTL);
        Some(code)
    }

    /// Consume `code`. True exactly once, and only before it expires.
    fn redeem(&self, code: &str, now: Instant) -> bool {
        let mut codes = self.codes.lock().unwrap_or_else(|e| e.into_inner());
        codes.retain(|_, expires| *expires > now);
        codes.remove(code).is_some()
    }
}

#[derive(Serialize)]
pub struct MintedCode {
    code: String,
    expires_in_secs: u64,
}

#[derive(Deserialize)]
pub struct ExchangeRequest {
    code: String,
}

#[derive(Serialize)]
pub struct ExchangedToken {
    token: String,
}

fn configured_key(config: &AWConfig) -> Option<&str> {
    config.auth.api_key.as_deref().filter(|k| !k.is_empty())
}

/// Mint a code. Reaches this handler only with a valid key (not a public path).
#[post("/code")]
pub fn code_mint(
    config: &State<AWConfig>,
    codes: &State<AuthCodes>,
) -> Result<Json<MintedCode>, HttpErrorJson> {
    if configured_key(config).is_none() {
        return Err(HttpErrorJson::new(
            Status::NotFound,
            "No API key is configured, so there is nothing to exchange.".to_string(),
        ));
    }
    match codes.mint(Instant::now()) {
        Some(code) => Ok(Json(MintedCode {
            code,
            expires_in_secs: CODE_TTL.as_secs(),
        })),
        None => Err(HttpErrorJson::new(
            Status::TooManyRequests,
            "Too many unused codes. Wait for them to expire.".to_string(),
        )),
    }
}

/// Redeem a code for the API key. Public: the caller has no key yet.
#[post("/exchange", data = "<body>")]
pub async fn code_exchange(
    body: Data<'_>,
    config: &State<AWConfig>,
    codes: &State<AuthCodes>,
) -> Result<Json<ExchangedToken>, HttpErrorJson> {
    let invalid = || {
        HttpErrorJson::new(
            Status::Unauthorized,
            "Invalid, used or expired code.".to_string(),
        )
    };
    let bad_request = || {
        HttpErrorJson::new(
            Status::BadRequest,
            "Expected {\"code\": \"...\"}.".to_string(),
        )
    };
    let key = configured_key(config).ok_or_else(invalid)?;
    let body = body
        .open(MAX_EXCHANGE_BODY.bytes())
        .into_string()
        .await
        .map_err(|_| bad_request())?;
    if !body.is_complete() {
        return Err(HttpErrorJson::new(
            Status::PayloadTooLarge,
            "The request is too large.".to_string(),
        ));
    }
    let req: ExchangeRequest = serde_json::from_str(&body).map_err(|_| bad_request())?;
    if codes.redeem(&req.code, Instant::now()) {
        Ok(Json(ExchangedToken {
            token: key.to_string(),
        }))
    } else {
        Err(invalid())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use rocket::http::{ContentType, Header, Status};
    use rocket::local::blocking::Client;

    use crate::endpoints;

    fn client(api_key: Option<&str>) -> Client {
        let state = endpoints::ServerState::new(
            aw_datastore::Datastore::new_in_memory(false),
            endpoints::AssetResolver::new(None),
            "test_id".to_string(),
        );
        let mut config = AWConfig::default();
        config.auth.api_key = api_key.map(str::to_string);
        Client::tracked(endpoints::build_rocket(state, config)).expect("valid instance")
    }

    fn mint(client: &Client) -> String {
        let res = client
            .post("/api/0/auth/code")
            .header(Header::new("Host", "localhost:5600"))
            .header(Header::new("Authorization", "Bearer secret123"))
            .dispatch();
        assert_eq!(res.status(), Status::Ok);
        let body: serde_json::Value = res.into_json().unwrap();
        body["code"].as_str().unwrap().to_string()
    }

    fn exchange(client: &Client, code: &str) -> (Status, Option<String>) {
        let res = client
            .post("/api/0/auth/exchange")
            .header(ContentType::JSON)
            .header(Header::new("Host", "localhost:5600"))
            .body(format!("{{\"code\":\"{code}\"}}"))
            .dispatch();
        let status = res.status();
        let token = res
            .into_json::<serde_json::Value>()
            .and_then(|b| b["token"].as_str().map(str::to_string));
        (status, token)
    }

    #[test]
    fn a_code_is_exchanged_for_the_key_exactly_once() {
        let client = client(Some("secret123"));
        let code = mint(&client);
        assert_eq!(
            exchange(&client, &code),
            (Status::Ok, Some("secret123".to_string()))
        );
        assert_eq!(exchange(&client, &code), (Status::Unauthorized, None));
    }

    #[test]
    fn exchange_rejects_a_foreign_origin_without_consuming_the_code() {
        let client = client(Some("secret123"));
        let code = mint(&client);
        let res = client
            .post("/api/0/auth/exchange")
            .header(ContentType::JSON)
            .header(Header::new("Host", "localhost:5600"))
            .header(Header::new("Origin", "https://example.invalid"))
            .body(format!("{{\"code\":\"{code}\"}}"))
            .dispatch();
        assert_eq!(res.status(), Status::Forbidden);
        assert_eq!(
            exchange(&client, &code),
            (Status::Ok, Some("secret123".to_string()))
        );
    }

    #[test]
    fn exchange_rejects_an_unrecognized_host_without_consuming_the_code() {
        let client = client(Some("secret123"));
        let code = mint(&client);
        let res = client
            .post("/api/0/auth/exchange")
            .header(ContentType::JSON)
            .header(Header::new("Host", "example.invalid:5600"))
            .body(format!("{{\"code\":\"{code}\"}}"))
            .dispatch();
        assert_eq!(res.status(), Status::BadRequest);
        assert_eq!(
            exchange(&client, &code),
            (Status::Ok, Some("secret123".to_string()))
        );
    }

    #[test]
    fn exchange_subpaths_still_require_the_key() {
        let client = client(Some("secret123"));
        let res = client
            .post("/api/0/auth/exchange/x")
            .header(ContentType::JSON)
            .header(Header::new("Host", "localhost:5600"))
            .body("{\"code\":\"synthetic-code\"}")
            .dispatch();
        assert_eq!(res.status(), Status::Unauthorized);
    }

    #[test]
    fn minting_needs_the_key() {
        let client = client(Some("secret123"));
        let res = client
            .post("/api/0/auth/code")
            .header(Header::new("Host", "localhost:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::Unauthorized);
    }

    #[test]
    fn an_unknown_code_is_refused() {
        let client = client(Some("secret123"));
        assert_eq!(exchange(&client, "nope"), (Status::Unauthorized, None));
    }

    /// Nobody has shown a key yet at this point, so the import-sized JSON limit of the
    /// other endpoints must not apply.
    #[test]
    fn a_large_body_is_refused_before_it_is_parsed() {
        let client = client(Some("secret123"));
        let code = mint(&client);
        let padded = |padding: usize| {
            client
                .post("/api/0/auth/exchange")
                .header(ContentType::JSON)
                .header(Header::new("Host", "localhost:5600"))
                .body(format!("{{\"code\":\"{code}\"{}}}", " ".repeat(padding)))
                .dispatch()
                .status()
        };
        assert_eq!(padded(2000), Status::PayloadTooLarge);
        // The code was not consumed by the refused request.
        assert_eq!(padded(100), Status::Ok);
    }

    #[test]
    fn a_malformed_body_is_a_bad_request() {
        let client = client(Some("secret123"));
        for body in ["", "not json", "{\"nope\":1}"] {
            let res = client
                .post("/api/0/auth/exchange")
                .header(ContentType::JSON)
                .header(Header::new("Host", "localhost:5600"))
                .body(body)
                .dispatch();
            assert_eq!(res.status(), Status::BadRequest, "{body}");
        }
    }

    #[test]
    fn nothing_to_exchange_without_a_configured_key() {
        let client = client(None);
        let res = client
            .post("/api/0/auth/code")
            .header(Header::new("Host", "localhost:5600"))
            .dispatch();
        assert_eq!(res.status(), Status::NotFound);
        assert_eq!(exchange(&client, "anything"), (Status::Unauthorized, None));
    }

    #[test]
    fn a_code_expires() {
        let codes = AuthCodes::default();
        let t0 = Instant::now();
        let code = codes.mint(t0).unwrap();
        assert!(!codes.redeem(&code, t0 + CODE_TTL + Duration::from_secs(1)));
        let code = codes.mint(t0).unwrap();
        assert!(codes.redeem(&code, t0 + CODE_TTL - Duration::from_secs(1)));
    }

    #[test]
    fn unused_codes_are_capped_and_expired_ones_make_room() {
        let codes = AuthCodes::default();
        let t0 = Instant::now();
        for _ in 0..MAX_LIVE_CODES {
            assert!(codes.mint(t0).is_some());
        }
        assert!(codes.mint(t0).is_none());
        assert!(codes.mint(t0 + CODE_TTL + Duration::from_secs(1)).is_some());
    }
}
