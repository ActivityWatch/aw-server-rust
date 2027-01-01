use std::{collections::HashMap, error::Error};

use chrono::{DateTime, Utc};

use aw_models::{Bucket, BucketsExport, Event};

use super::AwClient as AsyncAwClient;

pub struct AwClient {
    client: AsyncAwClient,
    runtime: tokio::runtime::Runtime,
    pub baseurl: reqwest::Url,
    pub name: String,
    pub hostname: String,
}

impl std::fmt::Debug for AwClient {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "AwClient(baseurl={:?})", self.client.baseurl)
    }
}

macro_rules! proxy_method
{
    ($name:tt, $ret:ty, $($v:ident: $t:ty),*) => {
        pub fn $name(&self, $($v: $t),*) -> Result<$ret, reqwest::Error>
        { self.runtime.block_on(self.client.$name($($v),*)) }
    };
}

impl AwClient {
    pub fn new(host: &str, port: u16, name: &str) -> Result<AwClient, Box<dyn Error>> {
        Self::new_with_api_key(host, port, name, None)
    }

    pub fn from_config(
        name: &str,
        testing: bool,
        api_key: Option<String>,
    ) -> Result<AwClient, Box<dyn Error>> {
        let config = crate::config::load_config(testing);
        Self::new_with_api_key(&config.hostname, config.port, name, api_key)
    }

    pub fn new_with_api_key(
        host: &str,
        port: u16,
        name: &str,
        api_key: Option<String>,
    ) -> Result<AwClient, Box<dyn Error>> {
        Self::new_with_protocol("http", host, port, name, api_key)
    }

    pub fn new_with_protocol(
        protocol: &str,
        host: &str,
        port: u16,
        name: &str,
        api_key: Option<String>,
    ) -> Result<AwClient, Box<dyn Error>> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let async_client = AsyncAwClient::new_with_protocol(protocol, host, port, name, api_key)?;
        let baseurl = async_client.baseurl.clone();
        let name = async_client.name.clone();
        let hostname = async_client.hostname.clone();

        Ok(AwClient {
            client: async_client,
            runtime,
            baseurl,
            name,
            hostname,
        })
    }

    proxy_method!(get_bucket, Bucket, bucketname: &str);
    proxy_method!(get_buckets, HashMap<String, Bucket>,);
    proxy_method!(create_bucket, (), bucket: &Bucket);
    proxy_method!(create_bucket_simple, (), bucketname: &str, buckettype: &str);
    proxy_method!(delete_bucket, (), bucketname: &str);
    proxy_method!(
        get_events,
        Vec<Event>,
        bucketname: &str,
        start: Option<DateTime<Utc>>,
        stop: Option<DateTime<Utc>>,
        limit: Option<u64>
    );
    proxy_method!(export_all, BucketsExport,);
    proxy_method!(export_bucket, BucketsExport, bucketname: &str);
    proxy_method!(import_bucket, (), bucket: &Bucket);
    proxy_method!(
        query,
        Vec<serde_json::Value>,
        query: &str,
        timeperiods: Vec<(DateTime<Utc>, DateTime<Utc>)>
    );
    proxy_method!(get_event, Option<Event>, bucketname: &str, event_id: i64);
    proxy_method!(
        query_cached,
        Vec<serde_json::Value>,
        query: &str,
        timeperiods: Vec<(DateTime<Utc>, DateTime<Utc>)>,
        name: &str
    );
    proxy_method!(insert_event, (), bucketname: &str, event: &Event);
    proxy_method!(insert_events, (), bucketname: &str, events: Vec<Event>);
    proxy_method!(
        heartbeat,
        (),
        bucketname: &str,
        event: &Event,
        pulsetime: f64
    );
    proxy_method!(delete_event, (), bucketname: &str, event_id: i64);
    proxy_method!(
        get_event_count,
        i64,
        bucketname: &str,
        start: Option<DateTime<Utc>>,
        stop: Option<DateTime<Utc>>
    );
    proxy_method!(get_info, aw_models::Info,);
    proxy_method!(get_setting, serde_json::Value, setting: &str);
    proxy_method!(
        set_setting,
        (),
        setting: &str,
        value: &serde_json::Value
    );
    proxy_method!(get_settings, aw_models::Settings,);

    pub fn request_queue(&self, testing: bool) -> std::io::Result<crate::queue::RequestQueue> {
        self.client.request_queue(testing)
    }

    pub fn request_queue_at(
        &self,
        path: std::path::PathBuf,
    ) -> std::io::Result<crate::queue::RequestQueue> {
        self.client.request_queue_at(path)
    }

    pub fn get_classes(&self) -> Vec<(crate::classes::CategoryId, crate::classes::CategorySpec)> {
        self.runtime.block_on(self.client.get_classes())
    }

    pub fn wait_for_start(&self) -> Result<(), Box<dyn Error>> {
        self.runtime.block_on(self.client.wait_for_start())
    }
}

#[test]
fn test_wait_for_start_blocking_wrapper() {
    use std::io::{BufRead, BufReader, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server =
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            stream
            .write_all(concat!(
                "HTTP/1.1 200 OK\r\nContent-Length: 74\r\nConnection: close\r\n\r\n",
                r#"{"hostname":"host","version":"v0.0.0","testing":true,"device_id":"device"}"#
            ).as_bytes())
            .unwrap();
        });
    let client = AwClient::new("127.0.0.1", port, "test-wait-for-start-blocking").unwrap();
    client.wait_for_start().unwrap();
    server.join().unwrap();
}

#[test]
fn test_blocking_client_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AwClient>();
}

#[test]
fn test_blocking_client_reuses_keep_alive_connection() {
    use std::io::{BufRead, BufReader, Write};
    use std::time::Duration;

    let body = r#"{"hostname":"host","version":"v0.0.0","testing":true,"device_id":"device"}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
        body.len(),
        body
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for _ in 0..2 {
            let mut line = String::new();
            loop {
                let n = reader.read_line(&mut line).unwrap();
                assert!(
                    n > 0,
                    "expected keep-alive connection to carry two requests"
                );
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    let client = AwClient::new("127.0.0.1", port, "test-keep-alive").unwrap();
    assert_eq!(client.get_info().unwrap().device_id, "device");
    assert_eq!(client.get_info().unwrap().device_id, "device");
    server.join().unwrap();
}

#[test]
fn test_blocking_client_concurrent_shared_calls() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    let body = r#"{"hostname":"host","version":"v0.0.0","testing":true,"device_id":"device"}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let arrived = Arc::new((Mutex::new(0usize), Condvar::new()));
    let server = std::thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let resp = response.clone();
            let arrived = Arc::clone(&arrived);
            workers.push(std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                // Wait until both requests have arrived before sending either response,
                // proving overlapping calls on `&AwClient` make progress concurrently.
                let (lock, cvar) = &*arrived;
                let mut count = lock.lock().unwrap();
                *count += 1;
                if *count == 2 {
                    cvar.notify_all();
                } else {
                    let (guard, timeout) = cvar
                        .wait_timeout_while(count, Duration::from_secs(5), |c| *c < 2)
                        .unwrap();
                    assert!(!timeout.timed_out(), "second request never overlapped");
                    drop(guard);
                }
                stream.write_all(resp.as_bytes()).unwrap();
            }));
        }
        for w in workers {
            w.join().unwrap();
        }
    });

    let client = AwClient::new("127.0.0.1", port, "test-concurrent-shared").unwrap();
    std::thread::scope(|s| {
        let a = s.spawn(|| client.get_info().unwrap().device_id);
        let b = s.spawn(|| client.get_info().unwrap().device_id);
        assert_eq!(a.join().unwrap(), "device");
        assert_eq!(b.join().unwrap(), "device");
    });
    server.join().unwrap();
}

#[test]
fn test_blocking_client_keep_alive_does_not_stall_request_queue() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let info_body = r#"{"hostname":"host","version":"v0.0.0","testing":true,"device_id":"device"}"#;
    let info_response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
        info_body.len(),
        info_body
    );
    let ok_response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\n{}";

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (hb_tx, hb_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut workers = Vec::new();
        while Instant::now() < deadline && done_rx.try_recv().is_err() {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let info_resp = info_response.clone();
                    let hb_tx = hb_tx.clone();
                    workers.push(std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        loop {
                            let mut request_line = String::new();
                            match reader.read_line(&mut request_line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                            let mut content_length = 0usize;
                            let mut line = String::new();
                            loop {
                                line.clear();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some(val) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_length = val.trim().parse().unwrap_or(0);
                                }
                            }
                            if content_length > 0 {
                                let mut buf = vec![0u8; content_length];
                                let _ = reader.read_exact(&mut buf);
                            }
                            if request_line.starts_with("GET /api/0/info ") {
                                let _ = stream.write_all(info_resp.as_bytes());
                            } else {
                                if request_line.contains("/heartbeat") {
                                    let _ = hb_tx.send(request_line);
                                }
                                let _ = stream.write_all(ok_response.as_bytes());
                            }
                            let _ = stream.flush();
                        }
                    }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let queue_dir =
        std::env::temp_dir().join(format!("aw-client-queue-keepalive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&queue_dir);
    std::fs::create_dir_all(&queue_dir).unwrap();
    let queue_path = queue_dir.join("queue.v1.jsonl");

    let client = AwClient::new("127.0.0.1", port, "test-queue-keepalive").unwrap();
    // Leave an idle keep-alive connection in the blocking client's pool.
    assert_eq!(client.get_info().unwrap().device_id, "device");

    let queue = client.request_queue_at(queue_path).unwrap();
    queue.register_bucket("test-bucket", "app");
    let event = Event {
        id: None,
        timestamp: Utc::now(),
        duration: chrono::Duration::seconds(1),
        data: serde_json::Map::new(),
    };
    queue.heartbeat("test-bucket", &event, 10.0).unwrap();
    queue.flush().unwrap();

    // Queue must deliver promptly even though `client` stays idle.
    let delivered = hb_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("request queue stalled behind blocking client keep-alive pool");
    assert!(delivered.contains("/buckets/test-bucket/heartbeat"));

    drop(queue);
    let _ = done_tx.send(());
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&queue_dir);
}
