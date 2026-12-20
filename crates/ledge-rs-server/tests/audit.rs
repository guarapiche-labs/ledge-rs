//! The audit log through the API (design 0012, #31): ref events carry the
//! request id and principal of the request that moved the ref; every
//! request (reads included) and failed authentication is logged; admin
//! changes get their own event; probes are not logged.
#![allow(clippy::too_many_lines)] // one story on purpose

use std::io::Write;
use std::sync::{Arc, Mutex};

use ledge_rs_server::audit::LogSink;
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::{AppState, Catalog, router};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buf {
    /// The audit events written so far, parsed.
    fn events(&self) -> Vec<Value> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        text.lines()
            .filter(|l| l.contains("ledge::audit"))
            .map(|l| serde_json::from_str(&l[l.find('{').unwrap()..]).unwrap())
            .collect()
    }
}

#[tokio::test]
async fn api_requests_and_ref_moves_are_audited() {
    let buf = Buf::default();
    let w = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || w.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber); // this thread: current-thread runtime

    let store = Arc::new(object_store::memory::InMemory::new());
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake").with_observer(Arc::new(LogSink), 100),
        auth: AuthMode::None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let http = reqwest::Client::new();
    let post = |path: &str, body: Value| {
        http.post(format!("{base}/api/v1{path}"))
            .header("x-request-id", format!("rid{path}"))
            .json(&body)
            .send()
    };

    post("/repos", json!({"name": "lake"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    http.put(format!("{base}/api/v1/repos/lake/settings"))
        .json(&json!({"protected_branches": []}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    post("/repos/lake/branches", json!({"name": "run"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    http.put(format!(
        "{base}/api/v1/repos/lake/branches/run/objects/out/a.csv"
    ))
    .body("a\n")
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    post("/repos/lake/branches/run/commits", json!({"message": "m"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let got = http
        .get(format!(
            "{base}/api/v1/repos/lake/refs/run/objects/out/a.csv"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(got.text().await.unwrap(), "a\n");
    http.get(format!("{base}/healthz")).send().await.unwrap();

    let events = buf.events();
    for e in &events {
        assert_eq!(e["v"], 1);
        assert!(e["time"].as_i64().unwrap() > 0);
    }
    let of = |kind: &str| {
        events
            .iter()
            .filter(|e| e["kind"] == kind)
            .collect::<Vec<_>>()
    };

    // the commit's ref event names the request that made it, and its paths
    let refs = of("ref");
    let commit = refs
        .iter()
        .find(|e| e["op"] == "commit")
        .expect("commit event");
    assert_eq!(commit["ref"], "branch:run");
    assert_eq!(commit["repo"], "lake");
    assert_eq!(commit["committer"], "anonymous");
    assert_eq!(commit["paths"], json!(["out/a.csv"]));
    assert_eq!(
        commit["context"]["request_id"],
        "rid/repos/lake/branches/run/commits"
    );
    assert_eq!(commit["context"]["principal_kind"], "anonymous");
    assert!(commit["before"].is_string() && commit["after"].is_string());
    assert!(
        refs.iter()
            .any(|e| e["op"] == "create" && e["ref"] == "branch:run")
    );

    // every request, reads included, with route template and principal; no probes
    let requests = of("request");
    let read = requests
        .iter()
        .find(|e| e["method"] == "GET")
        .expect("reads are audited");
    assert_eq!(
        read["route"],
        "/api/v1/repos/{repo}/refs/{reference}/objects/{*path}"
    );
    assert_eq!(
        read["path"],
        "/api/v1/repos/lake/refs/run/objects/out/a.csv"
    );
    assert_eq!(read["repo"], "lake");
    assert_eq!(read["status"], 200);
    assert_eq!(read["principal"]["name"], "anonymous");
    assert!(requests.iter().all(|e| e["path"] != "/healthz"));
    assert_eq!(requests.len(), 6);

    // admin changes
    let admin: Vec<_> = of("admin")
        .iter()
        .map(|e| e["action"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(admin, ["repo.create", "settings.update"]);
}
