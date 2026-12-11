//! Whether this process owns the local server's listening socket.
//!
//! The Android app talks to its embedded server over loopback and sends the API
//! key with each request. An HTTP 200 from the port does not show who answered:
//! another app can bind it between the app's port check and Rocket's own bind.
//! Rocket's liftoff callback runs only after its bind succeeded, so recording it
//! tells the app that the port is ours without sending anything to it.
//!
//! Platform-independent so it can be tested on the host.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

use rocket::fairing::{Fairing, Info, Kind};
use rocket::{Build, Orbit, Rocket};

/// The loopback port a server in this process listens on; 0 when there is none.
pub struct ListeningPort(AtomicU16);

/// State for the server started through JNI.
pub static EMBEDDED_SERVER: ListeningPort = ListeningPort::new();

impl ListeningPort {
    pub const fn new() -> Self {
        ListeningPort(AtomicU16::new(0))
    }

    /// Whether this process is listening on 127.0.0.1:`port`.
    pub fn is_listening(&self, port: u16) -> bool {
        port != 0 && self.0.load(Ordering::SeqCst) == port
    }

    /// Launch `rocket`, recording its port until shutdown starts. The record is
    /// also cleared when the launch future panics or is dropped.
    pub async fn launch(&'static self, rocket: Rocket<Build>) -> Result<(), Box<rocket::Error>> {
        // Dropped with the launch, so it only ever clears this launch's record:
        // a launch that failed to bind must not hide one that is running.
        let record = Arc::new(Record {
            target: self,
            port: AtomicU16::new(0),
        });
        let _clear = ClearOnDrop(record.clone());
        rocket.attach(OnLiftoff(record)).launch().await?;
        Ok(())
    }
}

impl Default for ListeningPort {
    fn default() -> Self {
        Self::new()
    }
}

struct Record {
    target: &'static ListeningPort,
    port: AtomicU16,
}

struct ClearOnDrop(Arc<Record>);

impl Record {
    fn clear(&self) {
        // Take this launch's record once: its later drop must not clear a
        // replacement server that bound the same port during shutdown.
        let port = self.port.swap(0, Ordering::SeqCst);
        if port != 0 {
            let _ = self
                .target
                .0
                .compare_exchange(port, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }
}

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.clear();
    }
}

struct OnLiftoff(Arc<Record>);

#[rocket::async_trait]
impl Fairing for OnLiftoff {
    fn info(&self) -> Info {
        Info {
            name: "Listening port record",
            kind: Kind::Liftoff | Kind::Shutdown,
        }
    }

    async fn on_liftoff(&self, rocket: &Rocket<Orbit>) {
        // Set by Rocket from the bound socket's local address.
        let config = rocket.config();
        if covers_loopback(config.address) {
            self.0.port.store(config.port, Ordering::SeqCst);
            self.0.target.0.store(config.port, Ordering::SeqCst);
        }
    }

    async fn on_shutdown(&self, _rocket: &Rocket<Orbit>) {
        // Rocket can release the listener while draining existing connections,
        // before launch() returns and the drop guard runs.
        self.0.clear();
    }
}

/// Whether a socket bound to `address` owns 127.0.0.1 on its port. `[::]` is
/// left out because it may be IPv6-only.
fn covers_loopback(address: IpAddr) -> bool {
    address == Ipv4Addr::LOCALHOST || address == Ipv4Addr::UNSPECIFIED
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn rocket_on(port: u16) -> Rocket<Build> {
        rocket::custom(rocket::Config {
            port,
            address: Ipv4Addr::LOCALHOST.into(),
            log_level: rocket::config::LogLevel::Off,
            shutdown: rocket::config::Shutdown {
                ctrlc: false,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn state() -> &'static ListeningPort {
        Box::leak(Box::new(ListeningPort::new()))
    }

    /// Reading the kind also keeps Rocket's error from panicking when dropped.
    fn assert_bind_error(result: Result<(), Box<rocket::Error>>) {
        let error = result.expect_err("the port is taken");
        assert!(matches!(error.kind(), rocket::error::ErrorKind::Bind(_)));
    }

    async fn wait_for_port(state: &ListeningPort) -> u16 {
        for _ in 0..500 {
            let port = state.0.load(Ordering::SeqCst);
            if port != 0 {
                return port;
            }
            rocket::tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("server did not start listening");
    }

    #[test]
    fn port_held_by_another_listener_is_not_ours() {
        let squatter = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = squatter.local_addr().unwrap().port();
        let state = state();

        rocket::async_test(async {
            assert_bind_error(state.launch(rocket_on(port)).await);
        });

        assert!(!state.is_listening(port));
    }

    #[test]
    fn listening_until_shutdown() {
        let state = state();
        rocket::async_test(async {
            assert!(!state.is_listening(0));
            let server = rocket::tokio::spawn(state.launch(rocket_on(0)));
            let port = wait_for_port(state).await;
            assert!(state.is_listening(port));
            assert!(!state.is_listening(port.wrapping_add(1)));
            rocket::tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();

            server.abort();
            let _ = server.await;
            assert!(!state.is_listening(port));
        });
    }

    #[test]
    fn shutdown_clears_ownership_before_launch_returns() {
        let state = state();
        rocket::async_test(async {
            let shutdown_entered = Arc::new(rocket::tokio::sync::Notify::new());
            let finish_shutdown = Arc::new(rocket::tokio::sync::Notify::new());
            let (send_shutdown, receive_shutdown) = rocket::tokio::sync::oneshot::channel();
            let rocket = rocket_on(0)
                .attach(rocket::fairing::AdHoc::on_liftoff(
                    "Capture shutdown",
                    |r| Box::pin(async move { send_shutdown.send(r.shutdown()).unwrap() }),
                ))
                .attach(rocket::fairing::AdHoc::on_shutdown("Hold shutdown", {
                    let entered = shutdown_entered.clone();
                    let finish = finish_shutdown.clone();
                    move |_| {
                        Box::pin(async move {
                            entered.notify_one();
                            finish.notified().await;
                        })
                    }
                }));
            let server = rocket::tokio::spawn(state.launch(rocket));
            let port = wait_for_port(state).await;
            receive_shutdown.await.unwrap().notify();
            rocket::tokio::time::timeout(Duration::from_secs(5), shutdown_entered.notified())
                .await
                .unwrap();
            // Shutdown fairings run concurrently. Allow the ownership fairing
            // to run while the other one holds launch() open.
            for _ in 0..100 {
                if !state.is_listening(port) {
                    break;
                }
                rocket::tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!server.is_finished());
            assert!(
                !state.is_listening(port),
                "shutdown still reports ownership"
            );
            finish_shutdown.notify_one();
            rocket::tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn dropping_shutdown_record_keeps_same_port_replacement() {
        let state = state();
        let port = 5600;
        let record = Arc::new(Record {
            target: state,
            port: AtomicU16::new(port),
        });
        let guard = ClearOnDrop(record.clone());
        state.0.store(port, Ordering::SeqCst);
        record.clear();
        assert!(!state.is_listening(port));

        // A replacement launches after shutdown clears the old record.
        state.0.store(port, Ordering::SeqCst);
        drop(guard);
        assert!(state.is_listening(port));
    }

    #[test]
    fn failed_second_launch_keeps_the_running_server() {
        let state = state();
        rocket::async_test(async {
            let server = rocket::tokio::spawn(state.launch(rocket_on(0)));
            let port = wait_for_port(state).await;

            assert_bind_error(state.launch(rocket_on(port)).await);
            assert!(state.is_listening(port));

            server.abort();
            let _ = server.await;
        });
    }

    #[test]
    fn only_addresses_owning_ipv4_loopback_count() {
        for owned in ["127.0.0.1", "0.0.0.0"] {
            assert!(covers_loopback(owned.parse().unwrap()), "{owned}");
        }
        for other in ["192.168.1.2", "127.0.0.2", "::1", "::"] {
            assert!(!covers_loopback(other.parse().unwrap()), "{other}");
        }
    }
}
