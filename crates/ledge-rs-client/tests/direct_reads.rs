//! Client integration tests for direct bucket reads (design 0028, #42).
#![allow(clippy::too_many_lines)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use futures::TryStreamExt as _;
use ledge_rs_client::{Client, Credentials, DirectReadMode};
use ledge_rs_core::{ByteRange, Error, GcOptions, ObjectOptions, Repo};
use ledge_rs_server::audit::{Audit, AuditConfig};
use ledge_rs_server::direct_reads::DirectReads;
use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::limits::BodyLimits;
use ledge_rs_server::{AppState, Catalog, router_with_direct_reads};
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::signer::{Method as SignMethod, Signer, Url};
use object_store::{ObjectStore, ObjectStoreExt as _};
use serde::Deserialize;

struct Bucket404Action {
    repo: ledge_rs_client::RemoteRepository,
    branch: String,
    path: String,
    replace_with: Option<Bytes>,
}

#[derive(Clone)]
struct BucketState {
    store: Arc<dyn ObjectStore>,
    hits: Arc<AtomicUsize>,
    reject_all_403: Arc<AtomicBool>,
    reject_sig: Arc<Mutex<Option<String>>>,
    fail_statuses: Arc<Mutex<VecDeque<StatusCode>>>,
    corrupt_bytes: Arc<AtomicBool>,
    sig_counter: Arc<AtomicUsize>,
    saw_auth_header: Arc<AtomicBool>,
    on_next_404: Arc<Mutex<Option<Bucket404Action>>>,
}

#[derive(Deserialize)]
struct SigQuery {
    sig: String,
}

async fn bucket_get(
    State(st): State<BucketState>,
    AxumPath(key): AxumPath<String>,
    Query(q): Query<SigQuery>,
    headers: HeaderMap,
) -> Response {
    st.hits.fetch_add(1, Ordering::Relaxed);
    if headers.contains_key(header::AUTHORIZATION) {
        st.saw_auth_header.store(true, Ordering::Relaxed);
    }
    if st.reject_all_403.load(Ordering::Relaxed) {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if st.reject_sig.lock().unwrap().as_deref() == Some(q.sig.as_str()) {
        return (StatusCode::FORBIDDEN, "expired").into_response();
    }
    if let Some(status) = st.fail_statuses.lock().unwrap().pop_front() {
        return (status, "transient error").into_response();
    }
    let hook = st.on_next_404.lock().unwrap().take();
    if let Some(action) = hook {
        match action.replace_with {
            Some(bytes) => {
                action
                    .repo
                    .put(
                        &action.branch,
                        &action.path,
                        bytes,
                        &ObjectOptions::default(),
                    )
                    .await
                    .unwrap();
            }
            None => {
                action
                    .repo
                    .delete(&action.branch, &action.path)
                    .await
                    .unwrap();
            }
        }
        return (StatusCode::NOT_FOUND, "missing").into_response();
    }
    let Ok(obj) = st.store.get(&Path::from(key)).await else {
        return (StatusCode::NOT_FOUND, "missing").into_response();
    };
    let mut data = obj.bytes().await.unwrap();
    if st.corrupt_bytes.load(Ordering::Relaxed) && !data.is_empty() {
        let mut v = data.to_vec();
        v[0] ^= 0xff;
        data = Bytes::from(v);
    }
    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = range.strip_prefix("bytes=")
        && let Some((a, b)) = spec.split_once('-')
    {
        let len = data.len();
        let (start, end) = match (a.is_empty(), b.is_empty()) {
            (true, false) => {
                let n: usize = b.parse().unwrap();
                if n == 0 {
                    return (
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [(header::CONTENT_RANGE, format!("bytes */{len}"))],
                    )
                        .into_response();
                }
                (len.saturating_sub(n), len)
            }
            (false, true) => (a.parse().unwrap(), len),
            (false, false) => {
                let s: usize = a.parse().unwrap();
                let e: usize = b.parse::<usize>().unwrap().saturating_add(1).min(len);
                (s, e)
            }
            _ => (0, len),
        };
        if start >= len {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            )
                .into_response();
        }
        let slice = data.slice(start..end);
        let mut resp = (StatusCode::PARTIAL_CONTENT, Body::from(slice)).into_response();
        resp.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{}/{len}", end - 1)).unwrap(),
        );
        return resp;
    }
    (StatusCode::OK, Body::from(data)).into_response()
}

#[derive(Debug)]
struct MockSigner {
    base: String,
    counter: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Signer for MockSigner {
    async fn signed_url(
        &self,
        _method: SignMethod,
        path: &Path,
        _expires_in: Duration,
    ) -> object_store::Result<Url> {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(Url::parse(&format!("{}/{}?sig=s{n}", self.base, path.as_ref())).unwrap())
    }
}

struct Env {
    server_url: String,
    server_requests: Arc<AtomicUsize>,
    bucket: BucketState,
    sign_calls: Arc<AtomicUsize>,
}

async fn count_requests(
    State(counter): State<Arc<AtomicUsize>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    counter.fetch_add(1, Ordering::Relaxed);
    next.run(req).await
}

async fn setup(direct_enabled: bool, unreachable_bucket: bool) -> Env {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let bucket = BucketState {
        store: store.clone(),
        hits: Arc::new(AtomicUsize::new(0)),
        reject_all_403: Arc::new(AtomicBool::new(false)),
        reject_sig: Arc::new(Mutex::new(None)),
        fail_statuses: Arc::new(Mutex::new(VecDeque::new())),
        corrupt_bytes: Arc::new(AtomicBool::new(false)),
        sig_counter: Arc::new(AtomicUsize::new(0)),
        saw_auth_header: Arc::new(AtomicBool::new(false)),
        on_next_404: Arc::new(Mutex::new(None)),
    };
    let bucket_base = if unreachable_bucket {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        format!("http://127.0.0.1:{port}")
    } else {
        let app = Router::new()
            .route("/{*key}", get(bucket_get))
            .with_state(bucket.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}")
    };
    let sign_calls = Arc::new(AtomicUsize::new(0));
    let direct = Arc::new(DirectReads {
        enabled: direct_enabled,
        ttl: Duration::from_mins(15),
        allow_plain: false,
        signer: Some(Arc::new(MockSigner {
            base: bucket_base,
            counter: bucket.sig_counter.clone(),
            calls: sign_calls.clone(),
        })),
        plain_base: None,
    });
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake"),
        auth: AuthMode::None,
    });
    let audit = Arc::new(Audit::from_config(AuditConfig::default()));
    let server_requests = Arc::new(AtomicUsize::new(0));
    let app = router_with_direct_reads(state, audit, BodyLimits::default(), None, direct).layer(
        axum::middleware::from_fn_with_state(server_requests.clone(), count_requests),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Env {
        server_url: format!("http://{addr}"),
        server_requests,
        bucket,
        sign_calls,
    }
}

#[tokio::test]
async fn direct_modes_threshold_ranges_and_caching() {
    let env = setup(true, false).await;
    let admin = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Never);
    let r = admin.create_repo("direct-reads", "main").await.unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let small = Bytes::from_static(b"small-object-bytes");
    let big = Bytes::from(vec![b'Z'; (1 << 20) + 128]);
    r.put(
        "main",
        "small.bin",
        small.clone(),
        &ObjectOptions::default(),
    )
    .await
    .unwrap();
    r.put("main", "big.bin", big.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    let c = r
        .commit("main", "seed", BTreeMap::default(), None)
        .await
        .unwrap();
    let cid = c.to_string();

    // Auto: small stays on server, big goes to bucket.
    let auto_repo = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Auto)
        .repo("direct-reads")
        .await
        .unwrap();
    assert_eq!(
        auto_repo.get(&cid, "small.bin").await.unwrap(),
        Some(small.clone())
    );
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 0);
    assert_eq!(
        auto_repo.get(&cid, "big.bin").await.unwrap(),
        Some(big.clone())
    );
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 1);
    assert_eq!(env.sign_calls.load(Ordering::Relaxed), 1);

    // Cached URL for commit id is reused without asking the server to sign again.
    let got_range = auto_repo
        .get_range(&cid, "big.bin", ByteRange::Bounded { start: 10, end: 50 })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_range, big.slice(10..50));
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 2);
    assert_eq!(env.sign_calls.load(Ordering::Relaxed), 1);

    // read_stream & read_range work directly too.
    let (_, mut stream) = auto_repo
        .read_stream(&cid, "big.bin")
        .await
        .unwrap()
        .unwrap();
    let mut collected = Vec::new();
    while let Some(chunk) = stream.try_next().await.unwrap() {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected.len(), big.len());
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 3);
    assert_eq!(env.sign_calls.load(Ordering::Relaxed), 1);

    let (_, range, mut rstream) = auto_repo
        .read_range(&cid, "big.bin", ByteRange::Suffix(16))
        .await
        .unwrap()
        .unwrap();
    let mut rbuf = Vec::new();
    while let Some(chunk) = rstream.try_next().await.unwrap() {
        rbuf.extend_from_slice(&chunk);
    }
    assert_eq!(range, (big.len() as u64 - 16)..(big.len() as u64));
    assert_eq!(rbuf, &big[big.len() - 16..]);
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 4);

    // Always sends even small objects directly to the bucket.
    let always_repo = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Always)
        .repo("direct-reads")
        .await
        .unwrap();
    assert_eq!(
        always_repo.get(&cid, "small.bin").await.unwrap(),
        Some(small)
    );
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 5);

    // Expired cached URL (`403`) refreshes once and succeeds.
    *env.bucket.reject_sig.lock().unwrap() = Some("s0".into());
    assert_eq!(auto_repo.get(&cid, "big.bin").await.unwrap(), Some(big));
    assert_eq!(env.sign_calls.load(Ordering::Relaxed), 3); // s0 (big), s1 (small), s2 (refreshed big)
}

#[tokio::test]
async fn fallback_unreachable_403_and_409() {
    // 1. Unreachable bucket: Auto falls back to server; Always errors without leaking URL.
    let env = setup(true, true).await;
    let admin = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Never);
    let r = admin.create_repo("fallback", "main").await.unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let big = Bytes::from(vec![b'Q'; (1 << 20) + 1]);
    r.put("main", "big.bin", big.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    r.commit("main", "seed", BTreeMap::default(), None)
        .await
        .unwrap();

    let auto_r = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Auto)
        .repo("fallback")
        .await
        .unwrap();
    assert_eq!(
        auto_r.get("main", "big.bin").await.unwrap(),
        Some(big.clone())
    );

    let always_r = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Always)
        .repo("fallback")
        .await
        .unwrap();
    let err = always_r
        .get("main", "big.bin")
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.contains("sig="), "{err}");

    // 2. Fresh-URL 403: Auto falls back; Always returns sanitized 403 error.
    let env403 = setup(true, false).await;
    let r = Client::new(&env403.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Never)
        .create_repo("f403", "main")
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "big.bin", big.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    r.commit("main", "seed", BTreeMap::default(), None)
        .await
        .unwrap();
    env403.bucket.reject_all_403.store(true, Ordering::Relaxed);
    let auto_r = Client::new(&env403.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Auto)
        .repo("f403")
        .await
        .unwrap();
    assert_eq!(
        auto_r.get("main", "big.bin").await.unwrap(),
        Some(big.clone())
    );
    let hits_after_fallback = env403.bucket.hits.load(Ordering::Relaxed);
    assert_eq!(hits_after_fallback, 1);
    // Subsequent Auto read during the 10-minute fallback window skips the bucket.
    assert_eq!(
        auto_r.get("main", "big.bin").await.unwrap(),
        Some(big.clone())
    );
    assert_eq!(
        env403.bucket.hits.load(Ordering::Relaxed),
        hits_after_fallback
    );

    let always_r = Client::new(&env403.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Always)
        .repo("f403")
        .await
        .unwrap();
    let err = always_r
        .get("main", "big.bin")
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.contains("sig="), "{err}");

    // 3. Server disabled (409 direct-reads-unavailable): Auto falls back; Always errors.
    let env409 = setup(false, false).await;
    let r = Client::new(&env409.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Never)
        .create_repo("f409", "main")
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "big.bin", big.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    r.commit("main", "seed", BTreeMap::default(), None)
        .await
        .unwrap();
    let auto_r = Client::new(&env409.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Auto)
        .repo("f409")
        .await
        .unwrap();
    assert_eq!(auto_r.get("main", "big.bin").await.unwrap(), Some(big));

    let always_r = Client::new(&env409.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Always)
        .repo("f409")
        .await
        .unwrap();
    assert!(matches!(
        always_r.get("main", "big.bin").await.unwrap_err(),
        Error::Remote { status: 409, kind, .. } if kind == "direct-reads-unavailable"
    ));
}

#[tokio::test]
async fn streaming_blake3_detects_corrupt_bucket_payload() {
    let env = setup(true, false).await;
    let r = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Auto)
        .create_repo("corrupt", "main")
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let big = Bytes::from(vec![b'A'; (1 << 20) + 64]);
    r.put("main", "big.bin", big, &ObjectOptions::default())
        .await
        .unwrap();
    let cid = r
        .commit("main", "seed", BTreeMap::default(), None)
        .await
        .unwrap()
        .to_string();

    env.bucket.corrupt_bytes.store(true, Ordering::Relaxed);
    assert!(matches!(
        r.get(&cid, "big.bin").await.unwrap_err(),
        Error::Corrupt { .. }
    ));
    let (_, mut stream) = r.read_stream(&cid, "big.bin").await.unwrap().unwrap();
    let mut saw_corrupt = false;
    while let Some(res) = stream.try_next().await.transpose() {
        if let Err(e) = res {
            saw_corrupt = matches!(e, Error::Corrupt { .. });
            break;
        }
    }
    assert!(saw_corrupt, "expected Error::Corrupt at EOF of read_stream");
}

#[tokio::test]
async fn bucket_404_distinguishes_collected_commit_from_branch_changes() {
    let env = setup(true, false).await;
    let r = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Always)
        .create_repo("gc404", "main")
        .await
        .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.create_branch("tmp", "main").await.unwrap();
    r.put(
        "tmp",
        "gone.bin",
        Bytes::from_static(b"bye"),
        &ObjectOptions::default(),
    )
    .await
    .unwrap();
    let gone = r
        .commit("tmp", "gone", BTreeMap::default(), None)
        .await
        .unwrap();
    let gone_str = gone.to_string();

    // Warm the URL cache before GC deletes the data.
    assert_eq!(
        r.get(&gone_str, "gone.bin").await.unwrap(),
        Some(Bytes::from_static(b"bye"))
    );
    r.delete_branch("tmp").await.unwrap();
    r.gc(GcOptions {
        grace: Duration::ZERO,
        dry_run: false,
    })
    .await
    .unwrap();
    assert!(matches!(
        r.get(&gone_str, "gone.bin").await.unwrap_err(),
        Error::CommitCollected(id) if id == gone
    ));

    // Mutable branch: real bucket 404 after `locations` resolves `v1`:
    // (a) path deleted meanwhile -> Ok(None).
    r.create_branch("mutb", "main").await.unwrap();
    let v1 = Bytes::from_static(b"version-one");
    let v2 = Bytes::from_static(b"version-two-updated");
    r.put("mutb", "f.bin", v1.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    assert_eq!(r.get("mutb", "f.bin").await.unwrap(), Some(v1.clone()));
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    *env.bucket.on_next_404.lock().unwrap() = Some(Bucket404Action {
        repo: r.clone(),
        branch: "mutb".into(),
        path: "f.bin".into(),
        replace_with: None,
    });
    assert_eq!(r.get("mutb", "f.bin").await.unwrap(), None);
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), hits_before + 1);

    // (b) path overwritten meanwhile -> retries with new URL and returns v2.
    r.put("mutb", "f.bin", v1.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    *env.bucket.on_next_404.lock().unwrap() = Some(Bucket404Action {
        repo: r.clone(),
        branch: "mutb".into(),
        path: "f.bin".into(),
        replace_with: Some(v2.clone()),
    });
    assert_eq!(r.get("mutb", "f.bin").await.unwrap(), Some(v2.clone()));
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), hits_before + 2);

    // (c) read_stream & read_range never mix stale entry metadata with newer bytes.
    r.put("mutb", "f.bin", v1.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    *env.bucket.on_next_404.lock().unwrap() = Some(Bucket404Action {
        repo: r.clone(),
        branch: "mutb".into(),
        path: "f.bin".into(),
        replace_with: Some(v2.clone()),
    });
    let (entry, mut stream) = r.read_stream("mutb", "f.bin").await.unwrap().unwrap();
    let mut streamed = Vec::new();
    while let Some(chunk) = stream.try_next().await.unwrap() {
        streamed.extend_from_slice(&chunk);
    }
    assert_eq!(entry.checksum, blake3::hash(&streamed).to_hex().as_str());
    assert_eq!(Bytes::from(streamed), v2);

    let short = Bytes::from_static(b"hi");
    r.put("mutb", "f.bin", v2.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    *env.bucket.on_next_404.lock().unwrap() = Some(Bucket404Action {
        repo: r.clone(),
        branch: "mutb".into(),
        path: "f.bin".into(),
        replace_with: Some(short.clone()),
    });
    let (entry, range, mut rstream) = r
        .read_range("mutb", "f.bin", ByteRange::Bounded { start: 0, end: 2 })
        .await
        .unwrap()
        .unwrap();
    let mut rbuf = Vec::new();
    while let Some(chunk) = rstream.try_next().await.unwrap() {
        rbuf.extend_from_slice(&chunk);
    }
    assert_eq!(entry.size, short.len() as u64);
    assert_eq!(range, 0..2);
    assert_eq!(Bytes::from(rbuf), short);

    // (d) Bucket GET never sends the client's Authorization header.
    let bearer_repo = Client::new(&env.server_url, Credentials::Bearer("SECRET_BEARER".into()))
        .unwrap()
        .with_direct_reads(DirectReadMode::Always)
        .repo("gc404")
        .await
        .unwrap();
    env.bucket.saw_auth_header.store(false, Ordering::Relaxed);
    assert_eq!(bearer_repo.get("mutb", "f.bin").await.unwrap(), Some(short));
    assert!(
        !env.bucket.saw_auth_header.load(Ordering::Relaxed),
        "Authorization header must never be forwarded to bucket URLs"
    );
}

#[tokio::test]
async fn small_reads_cost_one_request_in_auto() {
    let env = setup(true, false).await;
    let admin = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Never);
    let r = admin.create_repo("small-reqs", "main").await.unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let small = Bytes::from_static(b"hello-small-world");
    let big = Bytes::from(vec![b'M'; (1 << 20) + 64]);
    r.put(
        "main",
        "small.bin",
        small.clone(),
        &ObjectOptions::default(),
    )
    .await
    .unwrap();
    r.put("main", "big.bin", big.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    let cid = r
        .commit("main", "seed", BTreeMap::default(), None)
        .await
        .unwrap()
        .to_string();

    let auto_r = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Auto)
        .repo("small-reqs")
        .await
        .unwrap();

    macro_rules! assert_one_server_req {
        ($label:expr, $expr:expr, $expected:expr) => {{
            let before = env.server_requests.load(Ordering::Relaxed);
            assert_eq!($expr.await.unwrap(), Some($expected), $label);
            let after = env.server_requests.load(Ordering::Relaxed);
            assert_eq!(after - before, 1, "{} should cost 1 server request", $label);
            assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 0, $label);
            assert_eq!(env.sign_calls.load(Ordering::Relaxed), 0, $label);
        }};
    }

    assert_one_server_req!("get commit", auto_r.get(&cid, "small.bin"), small.clone());
    assert_one_server_req!("get branch", auto_r.get("main", "small.bin"), small.clone());
    assert_one_server_req!(
        "get_range bounded",
        auto_r.get_range(&cid, "small.bin", ByteRange::Bounded { start: 0, end: 5 }),
        small.slice(0..5)
    );
    assert_one_server_req!(
        "get_range from",
        auto_r.get_range("main", "small.bin", ByteRange::From(0)),
        small.clone()
    );
    assert_one_server_req!(
        "get_range suffix",
        auto_r.get_range(&cid, "small.bin", ByteRange::Suffix(5)),
        small.slice(small.len() - 5..)
    );

    // Large range on a big object switches to direct on a cold cache.
    let got = auto_r
        .get_range(&cid, "big.bin", ByteRange::From(0))
        .await
        .unwrap();
    assert_eq!(got, Some(big));
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed), 1);
    assert_eq!(env.sign_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn bucket_503_retries_then_falls_back_in_auto() {
    let env = setup(true, false).await;
    let admin = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Never);
    let r = admin.create_repo("retry-503", "main").await.unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let big = Bytes::from(vec![b'R'; (1 << 20) + 32]);
    r.put("main", "big.bin", big.clone(), &ObjectOptions::default())
        .await
        .unwrap();
    let cid = r
        .commit("main", "seed", BTreeMap::default(), None)
        .await
        .unwrap()
        .to_string();

    // Transient 503 twice then 200: both Auto and Always recover directly from the bucket.
    let auto_r = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Auto)
        .repo("retry-503")
        .await
        .unwrap();
    env.bucket.fail_statuses.lock().unwrap().extend([
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
    ]);
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    assert_eq!(
        auto_r.get(&cid, "big.bin").await.unwrap(),
        Some(big.clone())
    );
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed) - hits_before, 3);

    let always_r = Client::new(&env.server_url, Credentials::None)
        .unwrap()
        .with_direct_reads(DirectReadMode::Always)
        .repo("retry-503")
        .await
        .unwrap();
    env.bucket.fail_statuses.lock().unwrap().extend([
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
    ]);
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    assert_eq!(
        always_r.get(&cid, "big.bin").await.unwrap(),
        Some(big.clone())
    );
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed) - hits_before, 3);

    // Sustained 503: Auto retries 3 times then falls back to the server without
    // locking out direct reads for 10 minutes.
    env.bucket.fail_statuses.lock().unwrap().extend([
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
    ]);
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    assert_eq!(
        auto_r.get(&cid, "big.bin").await.unwrap(),
        Some(big.clone())
    );
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed) - hits_before, 3);

    // Subsequent read hits the bucket again once it recovers.
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    assert_eq!(
        auto_r.get(&cid, "big.bin").await.unwrap(),
        Some(big.clone())
    );
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed) - hits_before, 1);

    // Sustained 500: Auto retries 3 times then falls back to the server.
    env.bucket.fail_statuses.lock().unwrap().extend([
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::INTERNAL_SERVER_ERROR,
    ]);
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    assert_eq!(auto_r.get(&cid, "big.bin").await.unwrap(), Some(big));
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed) - hits_before, 3);

    // Sustained 503 in Always: retries 3 times and returns sanitized error.
    env.bucket.fail_statuses.lock().unwrap().extend([
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
    ]);
    let hits_before = env.bucket.hits.load(Ordering::Relaxed);
    let err = always_r.get(&cid, "big.bin").await.unwrap_err();
    assert_eq!(env.bucket.hits.load(Ordering::Relaxed) - hits_before, 3);
    assert!(matches!(err, Error::Remote { status: 503, .. }), "{err}");
    assert!(!err.to_string().contains("sig="), "{err}");
}
