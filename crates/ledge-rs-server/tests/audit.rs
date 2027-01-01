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

    // delete the branch, then purge it (design 0024)
    let api = format!("{base}/api/v1/repos/lake");
    let ok = |r: reqwest::Response| r.error_for_status().unwrap();
    ok(http
        .delete(format!("{api}/branches/run"))
        .send()
        .await
        .unwrap());
    let deleted: Value = ok(http
        .get(format!("{api}/deleted-branches"))
        .send()
        .await
        .unwrap())
    .json()
    .await
    .unwrap();
    let id = deleted[0]["id"].as_str().unwrap();
    ok(http
        .delete(format!("{api}/deleted-branches/{id}"))
        .header("x-request-id", "rid-purge")
        .send()
        .await
        .unwrap());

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

    let purge = refs
        .iter()
        .find(|e| e["op"] == "purge")
        .expect("purge event");
    assert_eq!(purge["ref"], "branch:run");
    assert_eq!(purge["before"], commit["after"]);
    assert_eq!(purge["context"]["request_id"], "rid-purge");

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
    assert_eq!(requests.len(), 9);

    // admin changes
    let admin: Vec<_> = of("admin")
        .iter()
        .map(|e| e["action"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(admin, ["repo.create", "settings.update"]);
    assert_eq!(of("admin")[0]["subject"], "lake");
    assert_eq!(of("admin")[0]["details"]["default_branch"], "main");
    assert_eq!(of("admin")[1]["details"]["protected_branches"], json!([]));
}

#[tokio::test]
async fn storage_sink_api_query_admin_details_ui_principal_and_trusted_proxies() {
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::time::Duration;

    use base64::Engine;
    use ledge_rs_core::{AuditKey, Store, verify_audit_log};
    use ledge_rs_server::audit::{Audit, AuditConfig, StorageConfig};
    use ledge_rs_server::identity::Authenticator;
    use ledge_rs_server::principals::PrincipalStore;
    use ledge_rs_server::{router_with_audit, ui};

    let raw: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let root = Store::new(raw.clone(), "lake");
    let secret = "0123456789abcdef0123456789abcdef";
    let key = AuditKey::new(secret, None).unwrap();

    let principals = PrincipalStore::new(raw.clone(), "lake");
    principals
        .bootstrap_admin("admin", "LKAUDITADMIN00000001", "audit-admin-secret")
        .await
        .unwrap();
    let auth = AuthMode::Enforced(Arc::new(Authenticator::new(
        principals,
        None,
        HashSet::new(),
    )));

    let audit = Audit::start(AuditConfig {
        log: false,
        reads: true,
        trusted_proxies: vec!["127.0.0.0/8".parse().unwrap()],
        storage: Some(StorageConfig {
            store: root.clone(),
            key: key.clone(),
            flush_interval: Duration::from_secs(60),
            sync: true,
            replica: Some("pod-test".into()),
        }),
    })
    .await;

    let state = Arc::new(AppState {
        catalog: Catalog::new(raw, "lake").with_observer(audit.clone(), 100),
        auth,
    });
    let app = ui::mount_with_audit(
        router_with_audit(state.clone(), audit.clone()),
        state,
        ui::UiConfig::new(Some("ui-session-secret-for-audit-test"), false),
        audit.clone(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("LKAUDITADMIN00000001:audit-admin-secret")
    );
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Admin operations: principal + key + role binding + repo create.
    http.post(format!("{base}/api/v1/principals"))
        .header("authorization", &basic)
        .header("x-forwarded-for", "9.9.9.9, 198.51.100.77, 127.0.0.2")
        .json(&json!({"name": "etl", "admin": false}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let created_key: Value = http
        .post(format!("{base}/api/v1/principals/etl/keys"))
        .header("authorization", &basic)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let key_secret = created_key["secret"].as_str().unwrap().to_owned();

    http.post(format!("{base}/api/v1/access"))
        .header("authorization", &basic)
        .json(&json!({"subject": {"kind": "service", "name": "etl"}, "role": "writer", "scope": "sales"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    http.post(format!("{base}/api/v1/repos"))
        .header("authorization", &basic)
        .json(&json!({"name": "sales"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // 2. Web UI sign-in + authenticated UI read: principal must be recorded!
    let login = http
        .post(format!("{base}/ui/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("access_key_id=LKAUDITADMIN00000001&secret=audit-admin-secret&next=%2Fui")
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), reqwest::StatusCode::SEE_OTHER);
    let set_cookie = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let ui_home = http
        .get(format!("{base}/ui"))
        .header("cookie", &set_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(ui_home.status(), reqwest::StatusCode::OK);

    // 3. Verify MAC-chained batches + streams.json directly in storage.
    let verify = verify_audit_log(&root, &key).await.unwrap();
    assert!(verify.is_clean(), "{:?}", verify.problems);
    assert_eq!(verify.streams, 1);
    assert!(verify.batches >= 6);

    // 4. Query `GET /api/v1/audit` and check filtering, XFF, UI principal, and secret redaction.
    let page: Value = http
        .get(format!("{base}/api/v1/audit?since=24h"))
        .header("authorization", &basic)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["storage_enabled"], true);
    let dump = page.to_string();
    assert!(
        !dump.contains(&key_secret) && !dump.contains("audit-admin-secret"),
        "secrets must never appear in audit events"
    );

    let events = page["events"].as_array().unwrap();
    let xff_req = events
        .iter()
        .find(|e| e["kind"] == "request" && e["path"] == "/api/v1/principals")
        .expect("principals request audited");
    assert_eq!(xff_req["client"], "198.51.100.77");

    let ui_req = events
        .iter()
        .find(|e| e["kind"] == "request" && e["path"] == "/ui")
        .expect("UI read audited");
    assert_eq!(ui_req["principal"]["name"], "admin");

    let admins: Value = http
        .get(format!("{base}/api/v1/audit?kind=admin"))
        .header("authorization", &basic)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let admin_events = admins["events"].as_array().unwrap();
    let grant = admin_events
        .iter()
        .find(|e| e["action"] == "binding.grant")
        .expect("binding.grant audited");
    assert_eq!(grant["subject"], "service:etl");
    assert_eq!(grant["details"]["role"], "writer");
    assert_eq!(grant["details"]["scope"], "sales");

    let key_create = admin_events
        .iter()
        .find(|e| e["action"] == "key.create")
        .expect("key.create audited");
    assert_eq!(key_create["subject"], "etl");
    assert_eq!(
        key_create["details"]["access_key_id"],
        created_key["access_key_id"]
    );

    audit.shutdown().await;
}
