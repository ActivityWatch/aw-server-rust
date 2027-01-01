//! Own file, and so an own process: the hostname override is global.

use rocket::http::{ContentType, Header, Status};
use rocket::local::blocking::Client;
use serde_json::json;

use aw_server::config::AWConfig;
use aw_server::endpoints::{build_rocket, AssetResolver, ServerState};

/// On macOS a computer can be called "Test Mac", and the desktop watchers send that name.
#[test]
fn watchers_can_record_on_a_computer_with_a_space_in_its_name() {
    aw_server::hostname::set_hostname_override("Test Mac");
    let state = ServerState::new(
        aw_datastore::Datastore::new_in_memory(false),
        AssetResolver::new(None),
        "test_id".to_string(),
    );
    let client = Client::untracked(build_rocket(state, AWConfig::default())).unwrap();
    let create = |hostname: &str| {
        client
            .post(format!(
                "/api/0/buckets/aw-watcher-afk_{}",
                hostname.replace(' ', "%20")
            ))
            .header(ContentType::JSON)
            .header(Header::new("Host", "127.0.0.1:5600"))
            .body(
                json!({"client": "aw-watcher-afk", "type": "afkstatus", "hostname": hostname})
                    .to_string(),
            )
            .dispatch()
            .status()
    };

    assert_eq!(create("Test Mac"), Status::Ok);
    // Still refused: a name with a space that isn't this computer's
    assert_eq!(create("my phone"), Status::BadRequest);
}
