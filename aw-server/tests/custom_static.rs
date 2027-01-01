use std::collections::HashMap;

use aw_server::{config::AWConfig, endpoints};
use rocket::http::{Header, Status};
use rocket::local::blocking::Client;

fn client_with_pages(pages: HashMap<String, String>) -> Client {
    let state = endpoints::ServerState::new(
        aw_datastore::Datastore::new_in_memory(false),
        endpoints::AssetResolver::new(None),
        "test_id".to_string(),
    );
    let config = AWConfig {
        custom_static: pages,
        ..AWConfig::default()
    };
    Client::untracked(endpoints::build_rocket(state, config)).unwrap()
}

#[test]
fn unusable_custom_static_entries_do_not_stop_the_server() {
    let dir = std::env::temp_dir().join(format!("aw-custom-static-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.html"), "my page").unwrap();
    let folder = dir.to_str().unwrap().to_string();
    let file = dir.join("index.html").to_str().unwrap().to_string();
    let missing = dir.join("gone").to_str().unwrap().to_string();

    let client = client_with_pages(HashMap::from([
        ("mypage".to_string(), folder.clone()),
        ("gone".to_string(), missing),
        ("file".to_string(), file),
        ("my page".to_string(), folder),
    ]));

    let get = |path| {
        client
            .get(path)
            .header(Header::new("Host", "localhost:5600"))
            .dispatch()
    };
    let response = get("/pages/mypage/");
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(response.into_string().unwrap(), "my page");
    for path in ["/pages/gone/", "/pages/file/", "/pages/my%20page/"] {
        assert_eq!(get(path).status(), Status::NotFound, "{path}");
    }
    assert_eq!(get("/api/0/info").status(), Status::Ok);

    std::fs::remove_dir_all(&dir).unwrap();
}
