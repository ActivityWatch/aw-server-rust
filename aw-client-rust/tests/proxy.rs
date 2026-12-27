//! A proxy set for the whole system must not come between a client and a local server.
//!
//! One test in a file of its own: it changes the proxy variables of its process.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use aw_client_rust::blocking::AwClient;

const INFO: &str = r#"{"hostname":"h","version":"v","testing":false,"device_id":"d"}"#;

/// Answer every request with `status` and `body`, and report its request line.
fn serve(listener: TcpListener, status: &'static str, body: &'static str) -> Receiver<String> {
    let (sender, requests) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let Some(Ok(request)) = lines.next() else {
                continue;
            };
            while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
            let _ = sender.send(request);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    requests
}

#[test]
fn only_servers_elsewhere_are_reached_through_the_proxy() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let _server = serve(server, "200 OK", INFO);

    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let proxied = serve(proxy, "403 Forbidden", "");

    for name in ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"] {
        std::env::remove_var(name);
    }
    for name in ["HTTP_PROXY", "http_proxy"] {
        std::env::set_var(name, &proxy_url);
    }

    for host in ["127.0.0.1", "localhost", "LOCALHOST"] {
        let client = AwClient::new(host, port, "aw-client-rust-proxy-test").unwrap();
        if let Err(error) = client.get_info() {
            panic!("{host}: {error}");
        }
        assert!(proxied.try_recv().is_err(), "{host} went to the proxy");
    }

    // Without this, a proxy that is never used at all would pass the test.
    let client = AwClient::new("aw.example", port, "aw-client-rust-proxy-test").unwrap();
    assert!(client.get_info().is_err());
    let request = proxied.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(request.contains("http://aw.example"), "{request}");
}
