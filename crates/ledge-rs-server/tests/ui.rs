//! The web UI: pages render, sessions gate access when authentication is on.

use std::collections::HashSet;
use std::sync::Arc;

use ledge_rs_core::{ObjectOptions, Repo};
use ledge_rs_server::identity::{AuthMode, Authenticator};
use ledge_rs_server::principals::PrincipalStore;
use ledge_rs_server::{AppState, Catalog, router, ui};
use object_store::ObjectStore;
use reqwest::{Client, StatusCode, redirect};

const ID: &str = "LKUITESTADMIN0000001";
const SECRET: &str = "ui-test-secret-0123456789";

async fn start(auth_on: bool) -> (String, Arc<AppState>) {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let auth = if auth_on {
        let principals = PrincipalStore::new(store.clone(), "lake");
        principals
            .bootstrap_admin("admin", ID, SECRET)
            .await
            .unwrap();
        AuthMode::Enforced(Arc::new(Authenticator::new(
            principals,
            None,
            HashSet::new(),
        )))
    } else {
        AuthMode::None
    };
    let state = Arc::new(AppState {
        catalog: Catalog::new(store, "lake"),
        auth,
    });
    let r = state.catalog.create("silver", "main").await.unwrap();
    r.create_branch("dev", "main").await.unwrap();
    Repo::put(
        &r,
        "dev",
        "people.csv",
        bytes::Bytes::from_static(b"id,name\n1,Ada\n2,Grace\n"),
        &ObjectOptions::default(),
    )
    .await
    .unwrap();
    Repo::commit(
        &r,
        "dev",
        "add people",
        std::collections::BTreeMap::default(),
        None,
    )
    .await
    .unwrap();
    let app = ui::mount(
        router(state.clone()),
        state.clone(),
        ui::UiConfig::new(Some("test-key"), false),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), state)
}

fn http() -> Client {
    Client::builder()
        .redirect(redirect::Policy::none())
        .build()
        .unwrap()
}

#[tokio::test]
async fn pages_render_without_auth() {
    let (base, _) = start(false).await;
    let c = http();
    for (path, needle) in [
        ("/ui", "silver"),
        ("/ui/r/silver", "dev"),
        ("/ui/r/silver/tree?ref=dev", "people.csv"),
        ("/ui/r/silver/blob?ref=dev&path=people.csv", "Grace"),
        ("/ui/r/silver/log?ref=dev", "add people"),
        ("/ui/r/silver/history?ref=dev&path=people.csv", "add people"),
        ("/ui/r/silver/blob?ref=dev&path=people.csv", "committed"),
        // a tabular file opens the file view, whose preview is a query
        (
            "/ui/r/silver/tree?ref=dev",
            "/blob?ref=dev&amp;path=people.csv",
        ),
        ("/ui/r/silver/blob?ref=dev&path=people.csv", "LIMIT 20"),
        ("/ui/r/silver/compare?base=main&head=dev", "Grace"),
        (
            "/ui/r/silver/sql?ref=dev&q=SELECT%20name%20FROM%20people%20WHERE%20id%3D2",
            "Grace",
        ),
    ] {
        let res = c.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let body = res.text().await.unwrap();
        assert!(body.contains(needle), "{path} lacks {needle}");
    }
    let res = c.get(format!("{base}/ui/r/nope")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    // Downloads are never rendered inline.
    let res = c
        .get(format!("{base}/ui/r/silver/raw?ref=dev&path=people.csv"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()["content-type"], "application/octet-stream");
    // The API is unaffected.
    let res = c.get(format!("{base}/api/v1/repos")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn sessions_gate_the_ui_when_auth_is_on() {
    let (base, _) = start(true).await;
    let c = http();

    let res = c.get(format!("{base}/ui/r/silver")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()["location"], "/ui/login?next=/ui/r/silver");
    let res = c.get(format!("{base}/ui/login")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = c.get(format!("{base}/ui/style.css")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = c
        .get(format!("{base}/ui/isotype.svg"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = c
        .post(format!("{base}/ui/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("access_key_id={ID}&secret=wrong&next=%2Fui"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let res = c
        .post(format!("{base}/ui/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "access_key_id={ID}&secret={SECRET}&next=https%3A%2F%2Fevil.example%2F"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()["location"], "/ui", "open redirect");
    let cookie = res.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    let session = cookie.split(';').next().unwrap().to_owned();

    let res = c
        .get(format!("{base}/ui/r/silver"))
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.text().await.unwrap().contains("Signed in as"));

    // A tampered session is rejected.
    let forged = session.replacen(
        "ledge_session=",
        "ledge_session=YWxpY2U.1.99999999999999.",
        1,
    );
    let res = c
        .get(format!("{base}/ui/r/silver"))
        .header("cookie", forged)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);

    // The session cookie is not an API credential.
    let res = c
        .get(format!("{base}/api/v1/repos"))
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

async fn sign_in(c: &Client, base: &str, id: &str, secret: &str) -> String {
    let res = c
        .post(format!("{base}/ui/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("access_key_id={id}&secret={secret}&next=%2Fui"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let cookie = res.headers()["set-cookie"].to_str().unwrap();
    cookie.split(';').next().unwrap().to_owned()
}

#[tokio::test]
async fn ui_shows_only_readable_repositories() {
    use ledge_rs_server::access::{Role, Subject, SubjectKind};
    let (base, state) = start(true).await;
    let AuthMode::Enforced(auth) = &state.auth else {
        unreachable!()
    };
    auth.principals.create("viewer", false).await.unwrap();
    let key = auth.principals.create_key("viewer").await.unwrap();
    let c = http();
    let session = sign_in(&c, &base, &key.access_key_id, &key.secret).await;
    let get = |path: &'static str| {
        let c = c.clone();
        let base = base.clone();
        let session = session.clone();
        async move {
            let res = c
                .get(format!("{base}{path}"))
                .header("cookie", session)
                .send()
                .await
                .unwrap();
            (res.status(), res.text().await.unwrap())
        }
    };

    // no role: the repository is invisible
    let (st, home) = get("/ui").await;
    assert_eq!(st, StatusCode::OK);
    assert!(!home.contains("/ui/r/silver"), "listed without a role");
    assert_eq!(get("/ui/r/silver").await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get("/ui/r/silver/raw?ref=dev&path=people.csv").await.0,
        StatusCode::NOT_FOUND
    );

    // reader: visible (the session picks up new bindings without signing in again)
    auth.access
        .grant(
            Subject {
                kind: SubjectKind::Service,
                name: "viewer".into(),
            },
            Role::Reader,
            "silver",
            "test",
        )
        .await
        .unwrap();
    assert!(get("/ui").await.1.contains("/ui/r/silver"));
    assert_eq!(
        get("/ui/r/silver/compare?base=main&head=dev").await.0,
        StatusCode::OK
    );

    // a deleted principal's session stops working at once
    auth.principals.delete("viewer").await.unwrap();
    assert_eq!(get("/ui/r/silver").await.0, StatusCode::SEE_OTHER);
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn ui_warns_on_expiring_key_and_ends_session_on_revoke_or_expiry() {
    let (base, state) = start(true).await;
    let AuthMode::Enforced(auth) = &state.auth else {
        unreachable!()
    };
    auth.principals.create("person", true).await.unwrap();
    let permanent = auth.principals.create_key("person").await.unwrap();
    let far = auth
        .principals
        .create_key_expiring("person", Some(unix_ms() + 30 * 86_400_000))
        .await
        .unwrap();
    let soon = auth
        .principals
        .create_key_expiring("person", Some(unix_ms() + 5 * 86_400_000))
        .await
        .unwrap();
    let c = http();

    // Non-expiring key: no warning banner.
    let perm_sess = sign_in(&c, &base, &permanent.access_key_id, &permanent.secret).await;
    let body = c
        .get(format!("{base}/ui/r/silver"))
        .header("cookie", &perm_sess)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!body.contains("notice warn"), "unexpected warning: {body}");

    // Key expiring in 30 days (> 14d): no warning banner.
    let far_sess = sign_in(&c, &base, &far.access_key_id, &far.secret).await;
    let body = c
        .get(format!("{base}/ui/r/silver"))
        .header("cookie", &far_sess)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!body.contains("notice warn"), "unexpected warning: {body}");

    // Key expiring in 5 days (<= 14d): warning banner naming the key ID.
    let soon_sess = sign_in(&c, &base, &soon.access_key_id, &soon.secret).await;
    let body = c
        .get(format!("{base}/ui/r/silver"))
        .header("cookie", &soon_sess)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("notice warn"), "missing warning: {body}");
    assert!(body.contains(&soon.access_key_id), "missing key id: {body}");

    // Revoking the key ends the UI session immediately (other keys keep working).
    auth.principals
        .delete_key("person", &soon.access_key_id)
        .await
        .unwrap();
    assert_eq!(
        c.get(format!("{base}/ui/r/silver"))
            .header("cookie", &soon_sess)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        c.get(format!("{base}/ui/r/silver"))
            .header("cookie", &perm_sess)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Expiring key ends the UI session immediately after expiry.
    let short_exp = unix_ms() + 1_500;
    let short = auth
        .principals
        .create_key_expiring("person", Some(short_exp))
        .await
        .unwrap();
    let short_sess = sign_in(&c, &base, &short.access_key_id, &short.secret).await;
    assert_eq!(
        c.get(format!("{base}/ui/r/silver"))
            .header("cookie", &short_sess)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let remaining = (short_exp - unix_ms() + 50).max(0);
    tokio::time::sleep(std::time::Duration::from_millis(
        u64::try_from(remaining).unwrap_or(0),
    ))
    .await;
    assert_eq!(
        c.get(format!("{base}/ui/r/silver"))
            .header("cookie", &short_sess)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
}

/// #190: an object store whose data-object reads fail (like an S3 `503
/// SlowDown`) once `fail` is set. Metadata reads keep working, so pages load
/// up to the point where they read file contents.
#[derive(Debug)]
struct FlakyData {
    inner: Arc<dyn ObjectStore>,
    fail: std::sync::atomic::AtomicBool,
}

impl std::fmt::Display for FlakyData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FlakyData({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for FlakyData {
    async fn put_opts(
        &self,
        location: &object_store::path::Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }
    async fn put_multipart_opts(
        &self,
        location: &object_store::path::Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &object_store::path::Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst)
            && location.as_ref().contains("/data/")
        {
            return Err(object_store::Error::Generic {
                store: "flaky",
                source: "503 SlowDown".into(),
            });
        }
        self.inner.get_opts(location, options).await
    }
    fn delete_stream(
        &self,
        locations: futures::stream::BoxStream<
            'static,
            object_store::Result<object_store::path::Path>,
        >,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>> {
        self.inner.delete_stream(locations)
    }
    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// #190: a storage error while reading file contents must fail the page (502),
/// never render as a diff of an empty file ("every line deleted") with 200.
#[tokio::test]
async fn storage_errors_in_diffs_fail_the_page() {
    let flaky = Arc::new(FlakyData {
        inner: Arc::new(object_store::memory::InMemory::new()),
        fail: std::sync::atomic::AtomicBool::new(false),
    });
    let state = Arc::new(AppState {
        catalog: Catalog::new(flaky.clone(), "lake"),
        auth: AuthMode::None,
    });
    let r = state.catalog.create("silver", "main").await.unwrap();
    r.create_branch("dev", "main").await.unwrap();
    let mut commit = String::new();
    for csv in [&b"id,name\n1,Ada\n"[..], b"id,name\n1,Ada\n2,Grace\n"] {
        Repo::put(
            &r,
            "dev",
            "people.csv",
            bytes::Bytes::copy_from_slice(csv),
            &ObjectOptions::default(),
        )
        .await
        .unwrap();
        commit = Repo::commit(
            &r,
            "dev",
            "edit",
            std::collections::BTreeMap::default(),
            None,
        )
        .await
        .unwrap()
        .to_string();
    }
    let app = ui::mount(
        router(state.clone()),
        state,
        ui::UiConfig::new(Some("test-key"), false),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (base, c) = (format!("http://{addr}"), http());
    let pages = [
        format!("/ui/r/silver/commit/{commit}"),
        "/ui/r/silver/compare?base=main&head=dev".to_owned(),
    ];

    for page in &pages {
        let res = c.get(format!("{base}{page}")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{page}");
        assert!(res.text().await.unwrap().contains("Grace"), "{page}");
    }
    flaky.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    for page in &pages {
        let res = c.get(format!("{base}{page}")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY, "{page}");
        let body = res.text().await.unwrap();
        assert!(body.contains("503 SlowDown"), "{page}: {body}");
    }
}
