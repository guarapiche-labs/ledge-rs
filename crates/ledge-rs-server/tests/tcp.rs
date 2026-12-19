//! The `ledge-server` binary answers small requests on kept-alive
//! connections without the ~40 ms Nagle / delayed-ACK stall (`TCP_NODELAY`).
//! Before the fix, every 4 KiB read from a local-disk store took 42 ms.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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
async fn small_responses_on_kept_alive_connections_are_not_delayed() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let _server = Server(
        Command::new(env!("CARGO_BIN_EXE_ledge-server"))
            .args(["--storage", dir.path().to_str().unwrap(), "--auth", "none"])
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .args(["--metrics-listen", "127.0.0.1:0", "--log-format", "text"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    for _ in 0..100 {
        if http.get(format!("{base}/readyz")).send().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ok = |r: reqwest::Response| {
        assert!(r.status().is_success(), "{}", r.status());
    };
    ok(http
        .post(format!("{base}/api/v1/repos"))
        .json(&serde_json::json!({"name": "tcp"}))
        .send()
        .await
        .unwrap());
    ok(http
        .post(format!("{base}/api/v1/repos/tcp/branches"))
        .json(&serde_json::json!({"name": "dev"}))
        .send()
        .await
        .unwrap());
    ok(http
        .put(format!(
            "{base}/api/v1/repos/tcp/branches/dev/objects/a.bin"
        ))
        .body(vec![7u8; 4096])
        .send()
        .await
        .unwrap());
    // the same pooled connection, request after request
    let url = format!("{base}/api/v1/repos/tcp/refs/dev/objects/a.bin");
    let mut times = Vec::new();
    for _ in 0..21 {
        let t = Instant::now();
        let r = http.get(&url).send().await.unwrap();
        assert_eq!(r.bytes().await.unwrap().len(), 4096);
        times.push(t.elapsed());
    }
    times.sort();
    let median = times[times.len() / 2];
    assert!(
        median < Duration::from_millis(20),
        "median {median:?} per 4 KiB read: Nagle stall? {times:?}"
    );
}
