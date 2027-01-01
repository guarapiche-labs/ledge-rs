//! Server tests for direct reads (`POST /api/v1/repos/{repo}/refs/{ref}/locations`,
//! design 0028, #42).
#![allow(clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ledge_rs_core::{AuditFilter, AuditKey, Commit, CommitId, Store, TreeConfig};
use ledge_rs_server::audit::{Audit, AuditConfig, LogSink, StorageConfig};
use ledge_rs_server::direct_reads::DirectReads;
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::limits::BodyLimits;
use ledge_rs_server::{AppState, Catalog, router_with_direct_reads};
use metrics_exporter_prometheus::PrometheusBuilder;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::signer::{Method as SignMethod, Signer, Url};
use object_store::{ObjectStore, ObjectStoreExt};
use serde_json::{Value, json};

#[derive(Debug)]
struct MockSigner {
    base: String,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Signer for MockSigner {
    async fn signed_url(
        &self,
        method: SignMethod,
        path: &Path,
        expires_in: Duration,
    ) -> object_store::Result<Url> {
        assert_eq!(method, SignMethod::GET);
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(Url::parse(&format!(
            "{}/{}?X-Amz-Signature=SECRET_SIG_TOKEN&ttl={}",
            self.base,
            path.as_ref(),
            expires_in.as_secs()
        ))
        .unwrap())
    }
}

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
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

async fn start(
    store: Arc<dyn ObjectStore>,
    direct: DirectReads,
    max_paths: usize,
) -> (String, reqwest::Client, Arc<Audit>) {
    let state = Arc::new(AppState {
        catalog: Catalog::new(store.clone(), "lake").with_observer(Arc::new(LogSink), max_paths),
        auth: AuthMode::None,
    });
    let audit = Arc::new(Audit::from_config(AuditConfig {
        storage: Some(StorageConfig {
            store: Store::new(store, "lake"),
            key: AuditKey::new("direct-reads-test-key-at-least-32-chars", None).unwrap(),
            flush_interval: Duration::from_millis(50),
            sync: true,
            replica: Some("test-r1".into()),
        }),
        ..AuditConfig::default()
    }));
    let app = router_with_direct_reads(
        state,
        audit.clone(),
        BodyLimits::default(),
        None,
        Arc::new(direct),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, reqwest::Client::new(), audit)
}

#[tokio::test]
async fn locations_presigned_no_store_audit_and_no_url_leak() {
    let buf = Buf::default();
    let w = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || w.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let direct = DirectReads {
        enabled: true,
        ttl: Duration::from_mins(15),
        allow_plain: false,
        signer: Some(Arc::new(MockSigner {
            base: "https://bucket.example".into(),
            calls: calls.clone(),
        })),
        plain_base: Some("s3://my-bucket".into()),
    };
    let (base, http, audit) = start(store, direct, 2).await;

    http.post(format!("{base}/api/v1/repos"))
        .json(&json!({"name": "lake"}))
        .send()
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
    for p in ["a.parquet", "b.parquet", "c.parquet"] {
        http.put(format!(
            "{base}/api/v1/repos/lake/branches/main/objects/{p}"
        ))
        .body("data")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    }
    let commit: Value = http
        .post(format!("{base}/api/v1/repos/lake/branches/main/commits"))
        .json(&json!({"message": "seed"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    // Staged uncommitted file should also be included on branch ref.
    http.put(format!(
        "{base}/api/v1/repos/lake/branches/main/objects/staged.parquet"
    ))
    .body("staged")
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();

    let resp = http
        .post(format!("{base}/api/v1/repos/lake/refs/main/locations"))
        .json(&json!({"paths": ["a.parquet", "missing.parquet", "b.parquet", "c.parquet", "staged.parquet"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["commit"], commit["id"]);
    assert!(body["expires_at"].as_i64().is_some());
    assert_eq!(body["missing"], json!(["missing.parquet"]));
    let files = body["files"].as_array().unwrap();
    assert_eq!(files.len(), 4);
    assert_eq!(files[0]["path"], "a.parquet");
    assert_eq!(files[3]["path"], "staged.parquet");
    assert!(
        files[0]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://bucket.example/lake/repos/lake/data/")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 4);

    // No signed URL or signature in server logs or persisted audit events.
    let logs = buf.text();
    assert!(!logs.contains("SECRET_SIG_TOKEN"), "{logs}");
    assert!(!logs.contains("X-Amz-Signature"), "{logs}");
    assert!(!logs.contains("https://bucket.example"), "{logs}");

    // Verify audit request event contains ref, commit, files, and truncated paths.
    let (_, events) = audit
        .query(&AuditFilter {
            kind: Some("request".into()),
            ..AuditFilter::default()
        })
        .await
        .unwrap();
    let events_json = serde_json::to_string(&events).unwrap();
    assert!(!events_json.contains("SECRET_SIG_TOKEN"), "{events_json}");
    assert!(!events_json.contains("X-Amz-Signature"), "{events_json}");
    assert!(
        !events_json.contains("https://bucket.example"),
        "{events_json}"
    );
    let loc_event = events
        .iter()
        .find(|e| e["route"] == "/api/v1/repos/{repo}/refs/{reference}/locations")
        .unwrap_or_else(|| panic!("audit event for locations; events:\n{events_json}"));
    assert_eq!(loc_event["ref"], "main");
    assert_eq!(loc_event["commit"], commit["id"]);
    assert_eq!(loc_event["files"], 4);
    assert_eq!(loc_event["paths"], json!(["a.parquet", "b.parquet"]));
    assert_eq!(loc_event["plain"], false);

    // Verify unavailable metric increments with the expected reason label.
    metrics::with_local_recorder(&recorder, || {
        let disabled = DirectReads {
            enabled: false,
            ..DirectReads::default()
        };
        assert!(disabled.check_mode(false).is_err());
        assert!(disabled.check_mode(true).is_err());
    });
    let rendered = handle.render();
    assert!(
        rendered.contains("ledge_direct_reads_unavailable_total{reason=\"disabled\"} 1"),
        "{rendered}"
    );
    assert!(
        rendered.contains("ledge_direct_reads_unavailable_total{reason=\"plain-disabled\"} 1"),
        "{rendered}"
    );
}

#[tokio::test]
async fn locations_plain_opt_in_disabled_unsupported_and_bounds() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (base_off, http, _) = start(
        store.clone(),
        DirectReads {
            enabled: false,
            ttl: Duration::from_mins(15),
            allow_plain: false,
            signer: Some(Arc::new(MockSigner {
                base: "https://bucket.example".into(),
                calls: calls.clone(),
            })),
            plain_base: Some("s3://my-bucket".into()),
        },
        100,
    )
    .await;
    http.post(format!("{base_off}/api/v1/repos"))
        .json(&json!({"name": "lake"}))
        .send()
        .await
        .unwrap();
    // 0 paths -> 422
    let r = http
        .post(format!("{base_off}/api/v1/repos/lake/refs/main/locations"))
        .json(&json!({"paths": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);
    // 1001 paths -> 422
    let many: Vec<String> = (0..1001).map(|i| format!("f{i}")).collect();
    let r = http
        .post(format!("{base_off}/api/v1/repos/lake/refs/main/locations"))
        .json(&json!({"paths": many}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);
    // disabled -> 409 direct-reads-unavailable
    let r = http
        .post(format!("{base_off}/api/v1/repos/lake/refs/main/locations"))
        .json(&json!({"paths": ["a"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    let p: Value = r.json().await.unwrap();
    assert_eq!(p["title"], "direct-reads-unavailable");

    // plain refused when allow_plain is false
    let (base_plain, _, _) = start(
        store.clone(),
        DirectReads {
            enabled: true,
            ttl: Duration::from_mins(15),
            allow_plain: true,
            signer: Some(Arc::new(MockSigner {
                base: "https://bucket.example".into(),
                calls: calls.clone(),
            })),
            plain_base: Some("s3://my-bucket".into()),
        },
        100,
    )
    .await;
    let r = http
        .post(format!("{base_off}/api/v1/repos/lake/refs/main/locations"))
        .json(&json!({"paths": ["a"], "plain": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);

    http.put(format!("{base_plain}/api/v1/repos/lake/settings"))
        .json(&json!({"protected_branches": []}))
        .send()
        .await
        .unwrap();
    http.put(format!(
        "{base_plain}/api/v1/repos/lake/branches/main/objects/f.bin"
    ))
    .body("hello")
    .send()
    .await
    .unwrap();
    http.post(format!(
        "{base_plain}/api/v1/repos/lake/branches/main/commits"
    ))
    .json(&json!({"message": "seed"}))
    .send()
    .await
    .unwrap();

    // plain: true succeeds with expires_at: null and s3:// URI
    let r: Value = http
        .post(format!(
            "{base_plain}/api/v1/repos/lake/refs/main/locations"
        ))
        .json(&json!({"paths": ["f.bin"], "plain": true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r["expires_at"].is_null());
    assert!(
        r["files"][0]["url"]
            .as_str()
            .unwrap()
            .starts_with("s3://my-bucket/lake/repos/lake/data/")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    // plain: false still returns presigned URL
    let r: Value = http
        .post(format!(
            "{base_plain}/api/v1/repos/lake/refs/main/locations"
        ))
        .json(&json!({"paths": ["f.bin"], "plain": false}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r["expires_at"].is_i64());
    assert!(
        r["files"][0]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://bucket.example/")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // unsupported store (no signer) -> 409 direct-reads-unavailable
    let (base_nosig, _, _) = start(store, DirectReads::default(), 100).await;
    let r = http
        .post(format!(
            "{base_nosig}/api/v1/repos/lake/refs/main/locations"
        ))
        .json(&json!({"paths": ["f.bin"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
}

#[tokio::test]
async fn locations_rejects_crafted_entry_address() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let repo = ledge_rs_core::Repository::create(
        store.clone(),
        "lake/repos/craft",
        "main",
        TreeConfig::default(),
        ledge_rs_core::RepoOptions::default(),
    )
    .await
    .unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    repo.put("main", "ok.txt", "ok".into()).await.unwrap();
    let cid: CommitId = repo
        .commit("main", "ok", BTreeMap::default())
        .await
        .unwrap();
    let _c: Commit = repo.commit_info(cid).await.unwrap();
    // Write a crafted staged record pointing outside `data/` directly to storage.
    let state = repo.branch_state("main").await.unwrap();
    let key = format!(
        "lake/repos/craft/_ledge/staging/{}/{}",
        state.staging,
        &blake3::hash(b"evil.txt").to_hex()[..40]
    );
    let evil = json!({
        "path": "evil.txt",
        "entry": {
            "address": "_ledge/refs/branches/main",
            "size": 10,
            "checksum": "00".repeat(32),
            "mtime_ms": 0
        }
    });
    store
        .put(&Path::from(key), serde_json::to_vec(&evil).unwrap().into())
        .await
        .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let (base, http, _) = start(
        store,
        DirectReads {
            enabled: true,
            ttl: Duration::from_mins(15),
            allow_plain: false,
            signer: Some(Arc::new(MockSigner {
                base: "https://bucket.example".into(),
                calls: calls.clone(),
            })),
            plain_base: None,
        },
        100,
    )
    .await;
    let r = http
        .post(format!("{base}/api/v1/repos/craft/refs/main/locations"))
        .json(&json!({"paths": ["evil.txt"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}
