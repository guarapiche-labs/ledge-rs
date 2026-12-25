//! #372: with routing on, `ledge-server` starts on a system without CA
//! certificates. It used to panic building its forwarding client, which
//! loaded the system's roots although peers are reached over plain HTTP.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn routing_starts_without_system_ca_certificates() {
    let dir = tempfile::tempdir().unwrap();
    let no_certs = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_ledge-server"))
            .args(["--storage", dir.path().to_str().unwrap(), "--auth", "none"])
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .args(["--metrics-listen", "127.0.0.1:0", "--log-format", "text"])
            .args(["--peers", "localhost", "--pod-ip", "127.0.0.1"])
            // Where the platform verifier looks for roots: nothing there.
            .env("SSL_CERT_FILE", "/dev/null")
            .env("SSL_CERT_DIR", no_certs.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let http = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/readyz");
    let mut ready = false;
    for _ in 0..100 {
        if let Some(status) = server.0.try_wait().unwrap() {
            panic!("ledge-server exited at startup: {status}");
        }
        if http
            .get(&url)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "ledge-server never became ready");
}
