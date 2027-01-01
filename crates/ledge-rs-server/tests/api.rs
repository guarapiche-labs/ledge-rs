//! The HTTP API end to end: a real server on a random port, an in-memory store.

use std::sync::Arc;

use ledge_rs_server::identity::AuthMode;
use ledge_rs_server::{AppState, Catalog, router};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

struct Server {
    base: String,
    http: Client,
}

impl Server {
    async fn start() -> Self {
        let store = Arc::new(object_store::memory::InMemory::new());
        let state = Arc::new(AppState {
            catalog: Catalog::new(store, "lake"),
            auth: AuthMode::None,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        Self {
            base: format!("http://{addr}"),
            http: Client::new(),
        }
    }
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
    async fn json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = self.http.request(method, self.url(path));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.json(reqwest::Method::GET, path, None).await
    }
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.json(reqwest::Method::POST, path, Some(body)).await
    }
    async fn put_bytes(&self, path: &str, bytes: Vec<u8>) -> StatusCode {
        self.http
            .put(self.url(path))
            .header("content-type", "text/csv")
            .header("x-ledge-meta-rows", "2")
            .body(bytes)
            .send()
            .await
            .unwrap()
            .status()
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one end-to-end story
async fn run_branch_workflow_over_http() {
    let s = Server::start().await;
    assert_eq!(s.get("/healthz").await.0, StatusCode::OK);
    assert_eq!(s.get("/readyz").await.0, StatusCode::OK);
    assert_eq!(s.get("/api/v1/whoami").await.1["name"], "anonymous");

    let (st, repo) = s.post("/api/v1/repos", json!({"name": "sales"})).await;
    assert_eq!(st, StatusCode::CREATED, "{repo}");
    assert_eq!(repo["protected_branches"], json!(["main"]));
    assert_eq!(
        s.post("/api/v1/repos", json!({"name": "sales"})).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        s.post("/api/v1/repos", json!({"name": "Bad_Name"})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(s.get("/api/v1/repos").await.1, json!(["sales"]));

    // main is protected
    assert_eq!(
        s.put_bytes(
            "/api/v1/repos/sales/branches/main/objects/x.csv",
            b"a".to_vec()
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // a run writes to its own branch
    assert_eq!(
        s.post("/api/v1/repos/sales/branches", json!({"name": "run-1"}))
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        s.put_bytes(
            "/api/v1/repos/sales/branches/run-1/objects/out/2026/a.csv",
            b"x,y\n1,2\n".to_vec()
        )
        .await,
        StatusCode::CREATED
    );
    let (_, status) = s.get("/api/v1/repos/sales/branches/run-1/status").await;
    assert_eq!(status[0]["path"], "out/2026/a.csv");
    assert_eq!(status[0]["change"], "added");
    let (st, c) = s
        .post(
            "/api/v1/repos/sales/branches/run-1/commits",
            json!({"message": "run 1", "author": "alice@example.com", "metadata": {"run": "1"}}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{c}");
    assert_eq!(
        (c["committer"].as_str(), c["author"].as_str()),
        (Some("anonymous"), Some("alice@example.com"))
    );

    // compare and merge
    let (_, diff) = s.get("/api/v1/repos/sales/compare/main...run-1").await;
    assert_eq!(diff.as_array().unwrap().len(), 1);
    let (_, page) = s
        .get("/api/v1/repos/sales/compare/main...run-1?limit=5")
        .await;
    assert_eq!((&page["changes"], &page["next"]), (&diff, &Value::Null));
    let (st, m) = s
        .post(
            "/api/v1/repos/sales/branches/main/merge",
            json!({"source": "run-1"}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{m}");
    assert_eq!(m["parents"].as_array().unwrap().len(), 2);

    // read back: bytes, headers, stat, tree, log, rev-parse with ref expressions
    let resp = s
        .http
        .get(s.url("/api/v1/repos/sales/refs/main/objects/out/2026/a.csv"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.headers()["content-type"], "text/csv");
    assert_eq!(resp.headers()["x-ledge-meta-rows"], "2");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"x,y\n1,2\n");
    let head = s
        .http
        .head(s.url("/api/v1/repos/sales/refs/main/objects/out/2026/a.csv"))
        .send()
        .await
        .unwrap();
    assert_eq!(head.headers()["content-length"], "8");
    assert_eq!(
        s.get("/api/v1/repos/sales/refs/main/stat/out/2026/a.csv")
            .await
            .1["entry"]["size"],
        8
    );
    assert_eq!(
        s.get("/api/v1/repos/sales/refs/main/tree?prefix=out/")
            .await
            .1["entries"][0]["path"],
        "out/2026/a.csv"
    );
    let (_, log) = s.get("/api/v1/repos/sales/refs/main/log?limit=1").await;
    assert_eq!(log["commits"][0]["id"], m["id"]);
    let (_, log2) = s
        .get(&format!(
            "/api/v1/repos/sales/refs/main/log?limit=1&after={}",
            log["next"].as_str().unwrap()
        ))
        .await;
    assert_eq!(log2["commits"][0]["message"], "Repository created");
    assert_eq!(log2["next"], Value::Null);
    // path filter: only the commits that changed the path, same cursor
    let (_, h) = s
        .get("/api/v1/repos/sales/refs/main/log?path=out/2026/a.csv&limit=1")
        .await;
    assert_eq!(h["commits"].as_array().unwrap().len(), 1);
    assert_eq!(h["commits"][0]["id"], m["id"], "the merge brought it in");
    let (_, h2) = s
        .get(&format!(
            "/api/v1/repos/sales/refs/main/log?path=out/2026/a.csv&limit=1&after={}",
            h["next"].as_str().unwrap()
        ))
        .await;
    assert_eq!(h2["commits"], json!([]), "created before the file existed");
    assert_eq!(h2["next"], Value::Null);
    let (_, none) = s.get("/api/v1/repos/sales/refs/main/log?path=nope").await;
    assert_eq!(none["commits"], json!([]));
    let (st, _) = s.get("/api/v1/repos/sales/refs/main/log?path=%2Fabs").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "invalid path");
    let (_, rp) = s.get("/api/v1/repos/sales/refs/main%5E2").await;
    assert_eq!(rp["commit"], c["id"], "main^2 is the run commit");
    let (_, shown) = s
        .get(&format!(
            "/api/v1/repos/sales/commits/{}",
            &c["id"].as_str().unwrap()[..10]
        ))
        .await;
    assert_eq!(shown["metadata"]["run"], "1");

    // tags, branch deletion, protected deletion
    assert_eq!(
        s.post(
            "/api/v1/repos/sales/tags",
            json!({"name": "v1", "ref": "main"})
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(s.get("/api/v1/repos/sales/tags").await.1[0]["name"], "v1");
    assert_eq!(
        s.json(
            reqwest::Method::DELETE,
            "/api/v1/repos/sales/branches/run-1",
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        s.json(
            reqwest::Method::DELETE,
            "/api/v1/repos/sales/branches/main",
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

/// Comparing by pages (design 0023): each page names the commits, so the
/// next one can ask for the same comparison after the branch moved.
#[tokio::test]
async fn compare_is_paginated() {
    let s = Server::start().await;
    s.post("/api/v1/repos", json!({"name": "repo"})).await;
    s.post("/api/v1/repos/repo/branches", json!({"name": "dev"}))
        .await;
    let commit = async |files: std::ops::Range<usize>| {
        for i in files {
            let path = format!("/api/v1/repos/repo/branches/dev/objects/f{i}");
            s.put_bytes(&path, b"x".to_vec()).await;
        }
        s.post(
            "/api/v1/repos/repo/branches/dev/commits",
            json!({"message": "m"}),
        )
        .await
    };
    commit(0..5).await;
    let compare = "/api/v1/repos/repo/compare";
    let paths = |v: &Value| -> Vec<String> {
        let changes = v["changes"].as_array().unwrap();
        changes
            .iter()
            .map(|c| c["path"].as_str().unwrap().to_owned())
            .collect()
    };

    let (_, one) = s.get(&format!("{compare}/main...dev?limit=3")).await;
    assert_eq!(paths(&one), ["f0", "f1", "f2"]);
    commit(5..9).await; // `dev` moves between the pages
    let (base, head) = (one["base"].as_str().unwrap(), one["head"].as_str().unwrap());
    let next = one["next"].as_str().unwrap();
    let (_, two) = s
        .get(&format!("{compare}/{base}...{head}?limit=3&after={next}"))
        .await;
    assert_eq!(
        (paths(&two), &two["next"]),
        (vec!["f3".into(), "f4".into()], &Value::Null)
    );
    // `after` alone pages too, and a limit of 0 is 1.
    let (_, rest) = s.get(&format!("{compare}/main...dev?after=f6")).await;
    assert_eq!(paths(&rest), ["f7", "f8"]);
    let (_, least) = s.get(&format!("{compare}/main...dev?limit=0")).await;
    assert_eq!(paths(&least), ["f0"]);

    // Everything at once still works for now, and says that it won't stay.
    let get = |q: &str| {
        s.http
            .get(s.url(&format!("{compare}/main...dev{q}")))
            .send()
    };
    let all = get("").await.unwrap();
    assert_eq!(all.headers()["deprecation"], "@1798243200");
    assert_eq!(all.json::<Vec<Value>>().await.unwrap().len(), 9);
    assert!(
        !get("?limit=9")
            .await
            .unwrap()
            .headers()
            .contains_key("deprecation")
    );
}

#[tokio::test]
async fn errors_are_problem_json() {
    let s = Server::start().await;
    s.post("/api/v1/repos", json!({"name": "repo"})).await;
    s.json(
        reqwest::Method::PUT,
        "/api/v1/repos/repo/settings",
        Some(json!({"protected_branches": []})),
    )
    .await;
    for b in ["a", "b"] {
        s.post("/api/v1/repos/repo/branches", json!({"name": b}))
            .await;
    }
    s.put_bytes("/api/v1/repos/repo/branches/a/objects/f", b"a".to_vec())
        .await;
    s.post(
        "/api/v1/repos/repo/branches/a/commits",
        json!({"message": "a"}),
    )
    .await;
    s.put_bytes("/api/v1/repos/repo/branches/b/objects/f", b"b".to_vec())
        .await;
    s.post(
        "/api/v1/repos/repo/branches/b/commits",
        json!({"message": "b"}),
    )
    .await;
    s.post(
        "/api/v1/repos/repo/branches/main/merge",
        json!({"source": "a"}),
    )
    .await;

    let resp = s
        .http
        .post(s.url("/api/v1/repos/repo/branches/main/merge"))
        .json(&json!({"source": "b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(resp.headers()["content-type"], "application/problem+json");
    let p: Value = resp.json().await.unwrap();
    assert_eq!(
        (p["title"].as_str(), p["paths"].clone()),
        (Some("merge-conflict"), json!(["f"]))
    );

    assert_eq!(s.get("/api/v1/repos/nope").await.1["title"], "not-found");
    assert_eq!(s.get("/api/v1/nothing-here").await.0, StatusCode::NOT_FOUND);
    let (st, p) = s
        .post(
            "/api/v1/repos/repo/branches/main/commits",
            json!({"message": "m", "bogus": 1}),
        )
        .await;
    assert!(st.is_client_error(), "unknown fields rejected: {p}");
    s.put_bytes(
        "/api/v1/repos/repo/branches/main/objects/dirty",
        b"d".to_vec(),
    )
    .await;
    assert_eq!(
        s.post(
            "/api/v1/repos/repo/branches/main/merge",
            json!({"source": "b"})
        )
        .await
        .1["title"],
        "dirty-branch"
    );
}

#[tokio::test]
async fn large_objects_stream_both_ways() {
    let s = Server::start().await;
    s.post("/api/v1/repos", json!({"name": "big"})).await;
    s.post("/api/v1/repos/big/branches", json!({"name": "run"}))
        .await;
    let data: Vec<u8> = (0..(24usize << 20))
        .map(|i| u8::try_from(i % 249).unwrap())
        .collect();
    assert_eq!(
        s.put_bytes(
            "/api/v1/repos/big/branches/run/objects/blob.bin",
            data.clone()
        )
        .await,
        StatusCode::CREATED
    );
    let back = s
        .http
        .get(s.url("/api/v1/repos/big/refs/run/objects/blob.bin"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(back.as_ref() == data.as_slice(), "24 MiB round trip");
}

#[tokio::test]
async fn batch_commit_via_uploads() {
    let s = Server::start().await;
    s.post("/api/v1/repos", json!({"name": "batch"})).await;
    s.post("/api/v1/repos/batch/branches", json!({"name": "run"}))
        .await;
    let mut changes = serde_json::Map::new();
    for i in 0..3 {
        let resp = s
            .http
            .post(s.url("/api/v1/repos/batch/uploads"))
            .body(format!("part {i}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let v: Value = resp.json().await.unwrap();
        changes.insert(format!("out/part-{i}"), v["entry"].clone());
    }
    let (st, c) = s
        .post(
            "/api/v1/repos/batch/branches/run/commits",
            json!({"message": "batch", "changes": changes}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{c}");
    assert_eq!(
        s.get("/api/v1/repos/batch/refs/run/tree").await.1["entries"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    // an entry pointing at metadata is refused
    let mut evil = changes["out/part-0"].clone();
    evil["address"] = json!("_ledge/repo.json");
    let (st, _) = s
        .post(
            "/api/v1/repos/batch/branches/run/commits",
            json!({"message": "x", "changes": {"p": evil}}),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
}

/// Design 0017: `expected_head` over HTTP, the `head-moved` problem, and the
/// compatibility window for requests without it.
#[tokio::test]
async fn expected_head_over_http() {
    let s = Server::start().await;
    s.post("/api/v1/repos", json!({"name": "ehead"})).await;
    s.post("/api/v1/repos/ehead/branches", json!({"name": "run"}))
        .await;
    let upload = |body: &'static str| {
        let s = &s;
        async move {
            let resp = s
                .http
                .post(s.url("/api/v1/repos/ehead/uploads"))
                .body(body)
                .send()
                .await
                .unwrap();
            resp.json::<Value>().await.unwrap()["entry"].clone()
        }
    };
    let commits = "/api/v1/repos/ehead/branches/run/commits";
    let (st, c1) = s
        .post(
            commits,
            json!({"message": "1", "changes": {"a": upload("1").await}, "expected_head": "any"}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{c1}");
    let base = c1["id"].as_str().unwrap().to_owned();
    let (st, c2) = s
        .post(
            commits,
            json!({"message": "2", "changes": {"a": upload("2").await}, "expected_head": base}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{c2}");
    let head = c2["id"].as_str().unwrap().to_owned();

    // A second writer from `base` of the same path: 409 head-moved.
    let late = json!({"message": "3", "changes": {"a": upload("3").await, "b": upload("3").await}, "expected_head": base});
    let (st, p) = s.post(commits, late.clone()).await;
    assert_eq!(st, StatusCode::CONFLICT, "{p}");
    assert_eq!(p["title"], "head-moved");
    assert_eq!(
        (&p["expected"], &p["head"], &p["paths"]),
        (&json!(base), &json!(head), &json!(["a"]))
    );
    assert_eq!(
        p["detail"],
        format!("branch run moved from {base} to {head}; changed: a")
    );
    let mut exact = late.clone();
    exact["changes"] = json!({"b": upload("3").await});
    exact["check"] = json!("exact");
    let (st, p) = s.post(commits, exact).await;
    assert_eq!((st, &p["paths"]), (StatusCode::CONFLICT, &json!([])));

    // Refused combinations: 422, naming the field.
    for bad in [
        json!({"message": "x", "changes": {}, "expected_head": "run"}),
        json!({"message": "x", "changes": {}, "expected_head": "any", "check": "paths"}),
        json!({"message": "x", "changes": {}, "expected_head": head, "check": "nope"}),
        json!({"message": "x", "changes": {}, "check": "exact"}),
        json!({"message": "x", "expected_head": head}),
    ] {
        let (st, p) = s.post(commits, bad.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {p}");
        assert!(
            p["detail"].as_str().unwrap().contains("expected_head")
                || p["detail"].as_str().unwrap().contains("check"),
            "{p}"
        );
    }

    // Until 0.3.0, no expected_head means "any", with a Deprecation header.
    let resp = s
        .http
        .post(s.url(commits))
        .json(&json!({"message": "old client", "changes": {"a": upload("4").await}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(resp.headers()["deprecation"], "@1798070400");
    let resp = s
        .http
        .post(s.url(commits))
        .json(&json!({"message": "new client", "changes": {"a": upload("5").await}, "expected_head": "any"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert!(resp.headers().get("deprecation").is_none());
}

#[tokio::test]
async fn deleting_a_repository() {
    let s = Server::start().await;
    s.post("/api/v1/repos", json!({"name": "temp"})).await;
    assert_eq!(
        s.json(reqwest::Method::DELETE, "/api/v1/repos/temp", None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(s.get("/api/v1/repos/temp").await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.get("/api/v1/repos").await.1, json!([]));
    assert_eq!(
        s.post("/api/v1/repos", json!({"name": "temp"})).await.0,
        StatusCode::CREATED
    );
}

/// Byte ranges on objects (#118): RFC 9110 single ranges, 206/416, If-Range.
#[tokio::test]
async fn ranged_object_reads() {
    let s = Server::start().await;
    s.post("/api/v1/repos", json!({"name": "ranges"})).await;
    s.post("/api/v1/repos/ranges/branches", json!({"name": "dev"}))
        .await;
    let data: Vec<u8> = (0..100u8).collect();
    assert_eq!(
        s.put_bytes(
            "/api/v1/repos/ranges/branches/dev/objects/a.bin",
            data.clone()
        )
        .await,
        StatusCode::CREATED
    );
    let url = s.url("/api/v1/repos/ranges/refs/dev/objects/a.bin");
    let get = |range: &'static str| {
        let req = s.http.get(&url).header("range", range);
        async move { req.send().await.unwrap() }
    };
    for (range, want, content_range) in [
        ("bytes=10-19", 10..20, "bytes 10-19/100"),
        ("bytes=90-", 90..100, "bytes 90-99/100"),
        ("bytes=-5", 95..100, "bytes 95-99/100"),
        ("bytes=98-500", 98..100, "bytes 98-99/100"),
    ] {
        let resp = get(range).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT, "{range}");
        assert_eq!(resp.headers()["content-range"], content_range, "{range}");
        assert_eq!(
            resp.headers()["content-length"],
            (want.end - want.start).to_string()
        );
        assert_eq!(resp.bytes().await.unwrap().as_ref(), &data[want], "{range}");
    }
    // several ranges, other units or malformed: the whole object
    for range in ["bytes=0-1,5-6", "items=0-1", "bytes=x-y", "bytes=9-3"] {
        let resp = get(range).await;
        assert_eq!(resp.status(), StatusCode::OK, "{range}");
        assert_eq!(resp.headers()["accept-ranges"], "bytes");
        assert_eq!(resp.bytes().await.unwrap().len(), 100, "{range}");
    }
    // past the end
    for range in ["bytes=100-", "bytes=200-300", "bytes=-0"] {
        let resp = get(range).await;
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
        assert_eq!(resp.headers()["content-range"], "bytes */100");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["title"], "range-not-satisfiable");
    }
    // If-Range: the range only while the ETag still matches
    let etag = get("bytes=0-0").await.headers()["etag"]
        .to_str()
        .unwrap()
        .to_owned();
    let with_if_range = |tag: String| {
        let req = s
            .http
            .get(&url)
            .header("range", "bytes=0-0")
            .header("if-range", tag);
        async move { req.send().await.unwrap().status() }
    };
    assert_eq!(with_if_range(etag).await, StatusCode::PARTIAL_CONTENT);
    assert_eq!(with_if_range("\"stale\"".into()).await, StatusCode::OK);
    // HEAD advertises ranges; a missing object is still a 404
    let head = s.http.head(&url).send().await.unwrap();
    assert_eq!(head.headers()["accept-ranges"], "bytes");
    let missing = s
        .http
        .get(s.url("/api/v1/repos/ranges/refs/dev/objects/nope"))
        .header("range", "bytes=0-1")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}
