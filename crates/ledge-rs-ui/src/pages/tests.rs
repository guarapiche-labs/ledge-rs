use super::overview::{Relation, relations};
#[cfg(feature = "sql")]
use super::studio::{discover_tables, run_sql};
use super::versions::{LastChange, dir_last_changes, file_versions};
use super::*;

#[test]
fn helpers() {
    assert_eq!(enc("a b/c&d"), "a%20b/c%26d");
    assert!(glob("main", "main"));
    assert!(glob("release-*", "release-1"));
    assert!(!glob("release-?", "release-10"));
    assert_eq!(size(2048), "2.0 KiB");
}

/// #146: `/raw` used to buffer the whole object in memory (`Repo::get`),
/// so downloading a multi-GB file could OOM the server. The body must be
/// a stream (no exact size known up front) with the right length header.
#[tokio::test]
async fn raw_download_streams_instead_of_buffering() {
    use axum::body::HttpBody as _;
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    use tower::ServiceExt as _;

    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let catalog = Catalog::new(store, "repos");
    let repo = catalog.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    let big = Bytes::from(vec![7u8; 9 << 20]); // above the 8 MiB single-PUT limit
    repo.put("main", "big.bin", big.clone()).await.unwrap();

    let app = crate::router(Arc::new(catalog), "/ui");
    let resp = app
        .oneshot(
            axum::http::Request::get("/r/lake/raw?ref=main&path=big.bin")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()[header::CONTENT_LENGTH],
        big.len().to_string().as_str()
    );
    assert_eq!(resp.body().size_hint().exact(), None, "body was buffered");
    let got = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(got, big);
}

/// #48: a branch's uncommitted changes have their own page, with diffs, and
/// a table's column changes are shown above its diff.
#[tokio::test]
async fn uncommitted_changes_and_column_changes() {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    let catalog = Catalog::new(Arc::new(InMemory::new()), "");
    let repo = catalog.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    repo.put("main", "t.csv", Bytes::from("id,name\n1,a\n"))
        .await
        .unwrap();
    repo.commit("main", "v1", std::collections::BTreeMap::new())
        .await
        .unwrap();
    repo.put("main", "t.csv", Bytes::from("id,name,city\n1,a,x\n"))
        .await
        .unwrap();
    repo.put("main", "notes.txt", Bytes::from("hello\n"))
        .await
        .unwrap();
    catalog.create("clean", "main").await.unwrap();
    let app = crate::router(Arc::new(catalog), "/ui");

    let (status, _, page) = get(&app, "/r/lake/changes?ref=main").await;
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("Uncommitted changes"));
    assert!(page.contains("t.csv") && page.contains("notes.txt"));
    assert!(page.contains("<b>2</b> files"), "{page}");
    // The column change, then the text diff (rows can't be compared).
    assert!(page.contains("class=\"cols\""), "{page}");
    assert!(page.contains("+ city"));
    assert!(page.contains("hello"));

    let (_, _, overview) = get(&app, "/r/lake").await;
    assert!(
        overview.contains("/ui/r/lake/changes?ref=main"),
        "a link from the branch list"
    );

    let (status, _, empty) = get(&app, "/r/clean/changes").await;
    assert_eq!(status, 200, "{empty}");
    assert!(empty.contains("No uncommitted changes"));
}

async fn demo() -> axum::Router {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    let catalog = Catalog::new(Arc::new(InMemory::new()), "");
    let repo = catalog.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    repo.put("main", "marts/daily/orders.csv", Bytes::from("a\n1\n"))
        .await
        .unwrap();
    repo.commit("main", "load", std::collections::BTreeMap::new())
        .await
        .unwrap();
    repo.create_branch("run-1", "main").await.unwrap();
    repo.create_tag("v1", "main").await.unwrap();
    repo.create_branch("run-2", "main").await.unwrap();
    repo.put("run-2", "marts/daily/orders.csv", Bytes::from("a\n2\n"))
        .await
        .unwrap();
    repo.commit("run-2", "run 2", std::collections::BTreeMap::new())
        .await
        .unwrap();
    crate::router(Arc::new(catalog), "/ui")
}

async fn get(app: &axum::Router, uri: &str) -> (u16, String, String) {
    use tower::ServiceExt as _;
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::get(uri)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .map_or_else(String::new, |v| v.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        location,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

/// Layout v1 (#97): one app bar with repository and ref switchers, tabs
/// (with SQL Studio), path crumbs, and the ref carried by the tabs.
#[tokio::test]
async fn frame_has_switchers_tabs_and_path() {
    let app = demo().await;
    let (status, _, html) = get(&app, "/r/lake/blob?ref=run-1&path=marts/daily/orders.csv").await;
    assert_eq!(status, 200);
    assert!(html.contains("class=\"appbar\""));
    assert!(!html.contains("sidebar"));
    for tab in ["Overview", "Files", "Commits", "Compare", "SQL Studio"] {
        assert!(html.contains(&format!(">{tab}</a>")), "{tab}");
    }
    // the ref switcher lists branches and tags, and reloads this file at each
    assert!(html.contains("/ui/r/lake/blob?path=marts/daily/orders.csv&amp;ref=main"));
    assert!(html.contains("/ui/r/lake/blob?path=marts/daily/orders.csv&amp;ref=v1"));
    // tabs keep the ref; path crumbs link each directory
    assert!(html.contains("/ui/r/lake/log?ref=run-1"));
    assert!(html.contains("/ui/r/lake/tree?ref=run-1&amp;path=marts/daily/"));
    // reading pages are capped, data pages are wide
    assert!(html.contains("class=\"page wide\""));
    let (_, _, html) = get(&app, "/r/lake/log?ref=main").await;
    assert!(html.contains("class=\"page read\""));
}

/// #97 PR 2: the Files page is a split view (tree + directory), and each
/// file shows the commit that last changed it.
#[tokio::test]
async fn files_page_has_tree_and_last_commits() {
    let app = demo().await;
    let (status, _, html) = get(&app, "/r/lake/tree?ref=run-1&path=marts/daily/").await;
    assert_eq!(status, 200);
    // the tree is open down to the directory, which is highlighted
    assert!(html.contains("<nav class=\"tree\""));
    assert!(html.contains("<details open>"));
    assert!(html.contains("class=\"item d1 on\""));
    // a tabular file opens the file view (no longer the SQL console)
    assert!(html.contains("/ui/r/lake/blob?ref=run-1&amp;path=marts/daily/orders.csv"));
    assert!(!html.contains("/sql?ref=run-1&amp;q="));
    // the commit that last changed it
    assert!(html.contains("load</span>"), "{html}");
}

/// #97 PR 2: a tabular file opens as an editable query whose result is
/// the preview; the query is kept across versions, refs and history.
#[cfg(feature = "sql")]
#[tokio::test]
async fn file_view_is_a_query_kept_across_versions() {
    let app = demo().await;
    let (status, _, html) = get(&app, "/r/lake/blob?ref=main&path=marts/daily/orders.csv").await;
    assert_eq!(status, 200);
    assert!(html.contains("SELECT * FROM marts_daily_orders LIMIT 20</textarea>"));
    assert!(
        html.contains("a <span class=\"ty\">i64</span>"),
        "typed header"
    );
    assert!(
        html.contains("<td class=\"num\">1</td>"),
        "the row, right-aligned"
    );
    // a custom query reruns on the page
    let q = enc("SELECT a * 10 AS ten FROM marts_daily_orders");
    let (_, _, html) = get(
        &app,
        &format!("/r/lake/blob?ref=main&path=marts/daily/orders.csv&q={q}"),
    )
    .await;
    assert!(html.contains("<td class=\"num\">10</td>"), "{html}");
    // ... and is kept by the ref switcher, the versions and history
    assert!(html.contains(&format!(
        "/blob?path=marts/daily/orders.csv&amp;q={q}&amp;ref=v1"
    )));
    assert!(html.contains(&format!(
        "path=marts/daily/orders.csv&amp;q={q}\" title=\"This version\""
    )));
    assert!(html.contains(&format!(
        "/history?ref=main&amp;path=marts/daily/orders.csv&amp;q={q}"
    )));
    // other tables at the ref work too, and errors show on the page
    let q = enc("SELECT count(*) AS n FROM nope");
    let (status, _, html) = get(
        &app,
        &format!("/r/lake/blob?ref=main&path=marts/daily/orders.csv&q={q}"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(html.contains("class=\"notice error\""), "{html}");
    // a missing table is the query's own mistake, labelled as such (#194)
    assert!(html.contains("<b>Invalid query</b>"), "{html}");
}

/// #97 PR 4: SQL Studio is a split view. Every table at the ref is
/// listed with its columns; the tables the query reads start open.
#[cfg(feature = "sql")]
#[tokio::test]
async fn sql_studio_lists_tables_with_columns() {
    let app = demo().await;
    let q = enc("SELECT count(*) AS n FROM marts_daily_orders");
    let (status, _, html) = get(&app, &format!("/r/lake/sql?ref=main&q={q}")).await;
    assert_eq!(status, 200);
    assert!(html.contains("<nav class=\"tree catalog\""));
    assert!(
        html.contains("<details open><summary class=\"item\" title=\"marts/daily/orders.csv\">"),
        "{html}"
    );
    assert!(html.contains("<span class=\"col\">a <span class=\"ty\">i64</span></span>"));
    assert!(html.contains("<td class=\"num\">1</td>"), "the count");
    // the ref is part of the query form; the file read is listed with its last commit
    assert!(html.contains("name=\"ref\" list=\"refs\" value=\"main\""));
    assert!(html.contains("Files in this query"));
    // a blank query starts on the first table
    let (_, _, html) = get(&app, "/r/lake/sql?ref=main").await;
    assert!(html.contains("SELECT * FROM marts_daily_orders LIMIT 20</textarea>"));
}

/// #97 PR 3: Compare is a split view: the changed files as a tree, and
/// one collapsible diff per file; commits fold into one line.
#[tokio::test]
async fn compare_is_a_split_view_with_collapsible_diffs() {
    let app = demo().await;
    let (status, _, html) = get(&app, "/r/lake/compare?base=v1&head=main").await;
    assert_eq!(status, 200);
    assert!(html.contains("No changes."));
    // run-1 changes the table; the diff is open, the commit folds
    let (status, _, html) = get(&app, "/r/lake/compare?base=main&head=run-2").await;
    assert_eq!(status, 200);
    assert!(html.contains("<nav class=\"tree changes\""), "{html}");
    assert!(html.contains("href=\"#marts/daily/orders.csv\""));
    assert!(html.contains("<span class=\"chip plain letter changed\">M</span>"));
    assert!(html.contains("<details class=\"file\" id=\"marts/daily/orders.csv\" open>"));
    assert!(html.contains("rows (multiset)"));
    assert!(html.contains("<details class=\"panel commits\">"));
    assert!(html.contains("/compare?base=run-2&amp;head=main"), "swap");
}

/// #47: Compare shows what the head changed since the merge base. What only
/// the base changed since then isn't shown as undone, unless asked for.
#[tokio::test]
async fn compare_is_three_dot_unless_asked() {
    use ledge_rs_core::{Catalog, MergeOptions};
    let catalog = Catalog::new(Arc::new(object_store::memory::InMemory::new()), "");
    let r = catalog.create("lake", "main").await.unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    let write = |branch: &'static str, path: &'static str| {
        let r = r.clone();
        async move {
            r.put(branch, path, Bytes::from(path)).await.unwrap();
            r.commit(
                branch,
                &format!("add {path}"),
                std::collections::BTreeMap::new(),
            )
            .await
            .unwrap();
        }
    };
    write("main", "base.txt").await;
    let left = r.resolve("main").await.unwrap().to_string();
    r.create_branch("feature", "main").await.unwrap();
    write("feature", "mine.txt").await;
    write("main", "theirs.txt").await;
    write("main", "theirs2.txt").await;
    let app = crate::router(Arc::new(catalog), "/ui");

    let url = "/r/lake/compare?base=main&head=feature";
    let (_, _, html) = get(&app, url).await;
    assert!(
        html.contains("id=\"mine.txt\"") && !html.contains("theirs"),
        "{html}"
    );
    assert!(html.contains("<b>1</b> commit ahead, 2 behind"), "{html}");
    assert!(
        html.contains(&format!("/commit/{left}\"")),
        "the merge base"
    );
    assert!(html.contains("head=feature&amp;mode=two-dot"), "the toggle");

    let (_, _, html) = get(&app, &format!("{url}&mode=two-dot")).await;
    assert!(html.contains("id=\"mine.txt\"") && html.contains("id=\"theirs.txt\""));
    assert!(
        html.contains("name=\"mode\" value=\"two-dot\""),
        "kept by the form"
    );
    assert!(
        html.contains("base=feature&amp;head=main&amp;mode=two-dot"),
        "and by Swap"
    );

    // main merged back into the branch: still only the branch's own work.
    r.merge("main", "feature", &MergeOptions::default())
        .await
        .unwrap();
    let (_, _, html) = get(&app, url).await;
    assert!(
        html.contains("id=\"mine.txt\"") && !html.contains("theirs"),
        "{html}"
    );
    assert!(html.contains("<b>2</b> commits ahead, 0 behind"), "{html}");
    assert!(html.contains("add mine.txt") && !html.contains("add base.txt"));

    // Nothing new on the head.
    let (_, _, html) = get(&app, "/r/lake/compare?base=feature&head=main").await;
    assert!(html.contains("No changes.") && html.contains("<b>0</b> commits ahead"));
}

/// Lines from a small alphabet in random order: Myers' worst case, where
/// an unbounded line diff takes seconds (#282).
fn churn(lines: usize, seed: u64) -> String {
    let mut x = seed;
    (0..lines).fold(String::new(), |mut s, _| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let _ = writeln!(s, "{}", x % 4);
        s
    })
}

/// A CSV of about `bytes` bytes.
fn big_csv(bytes: usize, offset: usize) -> Bytes {
    let mut s = String::from("n\n");
    let mut i = offset;
    while s.len() < bytes {
        let _ = writeln!(s, "{i:09}");
        i += 1;
    }
    Bytes::from(s)
}

/// #282: diffs and queries in the UI are bounded. A rewritten text file
/// is diffed once, within a deadline, and only part of it is rendered;
/// tables over the UI's 32 MiB limit are neither diffed nor queried;
/// a large text file previews its start without being read in full.
#[tokio::test]
async fn diffs_and_queries_are_bounded() {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    let catalog = Catalog::new(Arc::new(InMemory::new()), "");
    let repo = catalog.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    let meta = std::collections::BTreeMap::new;
    repo.put("main", "log.txt", Bytes::from(churn(200_000, 1)))
        .await
        .unwrap();
    repo.put("main", "big/a.csv", big_csv(17 << 20, 0))
        .await
        .unwrap();
    repo.commit("main", "v1", meta()).await.unwrap();
    repo.create_branch("dev", "main").await.unwrap();
    repo.put("dev", "log.txt", Bytes::from(churn(200_000, 2)))
        .await
        .unwrap();
    repo.put("dev", "big/a.csv", big_csv(17 << 20, 7))
        .await
        .unwrap();
    repo.put("dev", "big/b.csv", big_csv(17 << 20, 0))
        .await
        .unwrap();
    let mut text = churn(1_500_000, 3);
    text.insert_str(0, "first line\n");
    repo.put("dev", "notes.txt", Bytes::from(text))
        .await
        .unwrap();
    repo.commit("dev", "v2", meta()).await.unwrap();
    let app = crate::router(Arc::new(catalog), "/ui");

    let started = std::time::Instant::now();
    let (status, _, html) = get(&app, "/r/lake/compare?base=main&head=dev").await;
    assert_eq!(status, 200);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    // the text diff is cut short, and the page stays small
    assert!(html.contains("Diff truncated"), "truncation note");
    assert!(html.len() < 2 << 20, "{} bytes of HTML", html.len());
    // a.csv: 34 MiB together, over the UI's limit, so not diffed
    assert!(html.contains("too large to diff in the UI"), "table limit");
    assert!(html.contains("ledge diff --rows"));
    // b.csv alone (17 MiB, added) is diffed as rows
    assert!(html.contains("rows (multiset)"));

    // a query over both tables (34 MiB) is refused, naming the limit
    let q = enc("SELECT count(*) FROM big_a JOIN big_b ON big_a.n = big_b.n");
    let (status, _, html) = get(&app, &format!("/r/lake/sql?ref=dev&q={q}")).await;
    assert_eq!(status, 200);
    if cfg!(feature = "sql") {
        assert!(html.contains("32.0 MiB"), "the limit in the error");
    }

    // a 3 MiB text file previews its first lines
    let (status, _, html) = get(&app, "/r/lake/blob?ref=dev&path=notes.txt").await;
    assert_eq!(status, 200);
    assert!(html.contains("first line"), "preview");
    assert!(html.contains("Showing the first"), "preview note");
}

/// #97 PR 5: the Overview shows how each branch relates to the default
/// branch: up to date, merged, or ahead/behind as git counts them (design 0022).
#[tokio::test]
async fn overview_shows_ahead_behind_and_merged() {
    use ledge_rs_core::{Catalog, MergeOptions};
    use object_store::memory::InMemory;
    let catalog = Catalog::new(Arc::new(InMemory::new()), "");
    let repo = catalog.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    let meta = std::collections::BTreeMap::new;
    repo.put("main", "a.txt", Bytes::from("1")).await.unwrap();
    repo.commit("main", "load", meta()).await.unwrap();
    repo.create_branch("stale", "main").await.unwrap();
    repo.create_branch("feature", "main").await.unwrap();
    repo.put("feature", "f.txt", Bytes::from("f"))
        .await
        .unwrap();
    repo.commit("feature", "feature work", meta())
        .await
        .unwrap();
    repo.create_branch("run", "main").await.unwrap();
    repo.put("run", "r.txt", Bytes::from("r")).await.unwrap();
    repo.commit("run", "run", meta()).await.unwrap();
    repo.merge("run", "main", &MergeOptions::default())
        .await
        .unwrap();
    repo.create_branch("fresh", "main").await.unwrap();

    let heads: Vec<(String, CommitId)> = {
        let mut out = Vec::new();
        for b in ["stale", "feature", "run", "fresh"] {
            out.push((b.to_owned(), repo.resolve(b).await.unwrap()));
        }
        out
    };
    let heads: Vec<(&str, CommitId)> = heads.iter().map(|(b, id)| (b.as_str(), *id)).collect();
    let rel = relations(&repo, "main", &heads).await.unwrap();
    let merged = |behind| Relation::Merged {
        behind,
        capped: false,
    };
    // main has run's commit and the merge commit on top of `stale`
    assert_eq!(rel["stale"], merged(2));
    assert_eq!(
        rel["feature"],
        Relation::Counts {
            ahead: 1,
            behind: 2,
            capped: false
        }
    );
    assert_eq!(rel["run"], merged(1));
    assert_eq!(rel["fresh"], Relation::Same);

    let app = crate::router(Arc::new(catalog), "/ui");
    let (status, _, html) = get(&app, "/r/lake").await;
    assert_eq!(status, 200);
    assert!(html.contains("title=\"1 ahead, 2 behind\""), "{html}");
    assert!(html.contains(">merged</span>"));
    assert!(html.contains("up to date"));
    assert!(html.contains("Recent activity on main"));

    // Merging main into the branch: no longer behind, and only the branch's
    // own commits count (its work and the merge), not main's.
    repo.merge("main", "feature", &MergeOptions::default())
        .await
        .unwrap();
    let (_, _, html) = get(&app, "/r/lake").await;
    assert!(html.contains("title=\"2 ahead, 0 behind\""), "{html}");
}

/// The versions walk: uncommitted changes, edits and the first commit.
#[tokio::test]
async fn versions_and_directory_last_changes() {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    let catalog = Catalog::new(Arc::new(InMemory::new()), "");
    let repo = catalog.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    let commit = |m: &'static str| {
        let repo = repo.clone();
        async move {
            repo.commit("main", m, std::collections::BTreeMap::new())
                .await
                .unwrap()
        }
    };
    repo.put("main", "d/a.txt", Bytes::from("1")).await.unwrap();
    repo.put("main", "d/b.txt", Bytes::from("1")).await.unwrap();
    let first = commit("first").await;
    repo.put("main", "d/a.txt", Bytes::from("2")).await.unwrap();
    let second = commit("second").await;
    repo.put("main", "other.txt", Bytes::from("x"))
        .await
        .unwrap();
    commit("unrelated").await;
    repo.put("main", "d/b.txt", Bytes::from("staged"))
        .await
        .unwrap();

    let v = file_versions(&repo, "main", "d/a.txt", 50).await.unwrap();
    assert!(!v.uncommitted && v.complete);
    let ids: Vec<CommitId> = v.changes.iter().map(|(id, ..)| *id).collect();
    assert_eq!(ids, [second, first]);
    let v = file_versions(&repo, "main", "d/b.txt", 50).await.unwrap();
    assert!(v.uncommitted);
    assert!(matches!(v.last(), LastChange::Uncommitted));

    let files = repo.list_dir("main", "d/", None, 10).await.unwrap().entries;
    let last = dir_last_changes(&repo, "main", "d/", &files).await.unwrap();
    assert!(matches!(&last["d/a.txt"], LastChange::Commit(id, _) if *id == second));
    assert!(matches!(&last["d/b.txt"], LastChange::Uncommitted));
    // at the commit before the staged change, b.txt dates from the first commit
    let head = repo.resolve("main").await.unwrap().to_string();
    let files = repo.list_dir(&head, "d/", None, 10).await.unwrap().entries;
    let last = dir_last_changes(&repo, &head, "d/", &files).await.unwrap();
    assert!(matches!(&last["d/b.txt"], LastChange::Commit(id, _) if *id == first));
}

/// The brand (#71): the app bar and the tab show the isotype, served as
/// a file; it is the same as the docs site's.
#[tokio::test]
async fn brand_logo_and_favicon() {
    use tower::ServiceExt as _;
    let app = demo().await;
    let (_, _, html) = get(&app, "/r/lake").await;
    assert!(
        html.contains(r#"<img src="/ui/isotype.svg" alt="""#),
        "{html}"
    );
    assert!(html.contains(r#"<link rel="icon" type="image/svg+xml" href="/ui/isotype.svg">"#));
    for (route, file) in [("/isotype.svg", "docs/assets/brand/isotype.svg")] {
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get(route)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/svg+xml");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        // In the repository (not in a packaged crate, which has no docs/),
        // the copies match the docs site's brand assets.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        if root.join("docs/assets/brand").is_dir() {
            let want = std::fs::read(root.join(file)).unwrap();
            assert_eq!(
                body.as_ref(),
                want.as_slice(),
                "{route} differs from {file}"
            );
        }
    }
}

#[tokio::test]
async fn goto_finds_files_dirs_refs_and_commits() {
    let app = demo().await;
    let go = |q: &str| format!("/r/lake/goto?ref=main&q={}", enc(q));
    let (s, l, _) = get(&app, &go("marts/daily/orders.csv")).await;
    assert_eq!(
        (s, l.as_str()),
        (303, "/ui/r/lake/blob?ref=main&path=marts/daily/orders.csv")
    );
    let (_, l, _) = get(&app, &go("marts")).await;
    assert_eq!(l, "/ui/r/lake/tree?ref=main&path=marts/");
    let (_, l, _) = get(&app, &go("run")).await;
    assert_eq!(l, "/ui/r/lake/tree?ref=run-1&path=");
    let (_, l, _) = get(&app, &go("v1")).await;
    assert_eq!(l, "/ui/r/lake/tree?ref=v1&path=");
    let (_, l, _) = get(&app, &go("main~1")).await;
    assert_eq!(l, "/ui/r/lake/log?ref=main~1");
    let (s, _, _) = get(&app, &go("nothing-like-this")).await;
    assert_eq!(s, 404);
    // the ref switcher's free-text form
    let (_, l, _) = get(&app, "/r/lake/goto?ref=v1&to=/log").await;
    assert_eq!(l, "/ui/r/lake/log?ref=v1");
    let (_, l, _) = get(&app, "/r/lake/goto?ref=v1&to=//evil.example").await;
    assert_eq!(l, "/ui/r/lake/tree?ref=v1");
    let (s, _, _) = get(&app, "/r/lake/goto?ref=nope&to=/log").await;
    assert_eq!(s, 404);
}

/// AR-14 (#97): the Files page lists one directory level (`list_dir`).
/// It used to call the recursive `Repo::list`, which reads every leaf
/// of the tree under the prefix: at the root, the whole lake.
#[tokio::test]
async fn files_page_reads_one_directory_level_not_the_whole_lake() {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;

    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let writer = Catalog::new(store.clone(), "");
    let repo = writer.create("lake", "main").await.unwrap();
    repo.set_protected_branches(vec![]).await.unwrap();
    for i in 0..10_000 {
        repo.put(
            "main",
            &format!("big/part-{i:05}.csv"),
            Bytes::from("a\n1\n"),
        )
        .await
        .unwrap();
    }
    repo.put("main", "readme.txt", Bytes::from("hi"))
        .await
        .unwrap();
    repo.commit("main", "load", std::collections::BTreeMap::new())
        .await
        .unwrap();

    // A second catalog over the same bucket: its node cache is cold.
    let reader = Catalog::new(store, "");
    let handle = reader.get("lake").await.unwrap();
    let app = crate::router(Arc::new(reader), "/ui");
    let before = handle.store().stats();
    let (status, _, html) = get(&app, "/r/lake/tree?ref=main&path=").await;
    let read = handle.store().stats() - before;
    assert_eq!(status, 200);
    assert!(html.contains("big/") && html.contains("readme.txt"));
    assert!(
        !html.contains("part-00001.csv"),
        "listed below the directory"
    );
    // The whole tree is about 1.3 MB of leaves; one level is a few of them.
    assert!(
        read.bytes_read < 250_000,
        "the Files page read {} bytes in {} requests",
        read.bytes_read,
        read.gets
    );
}

#[cfg(feature = "sql")]
#[tokio::test]
async fn sql_loads_only_ast_referenced_tables_and_handles_collisions() {
    use ledge_rs_core::{RepoOptions, Repository, TreeConfig};
    use object_store::memory::InMemory;
    use std::collections::BTreeMap;

    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let repo: Arc<Repository> = Arc::new(
        Repository::create(
            store,
            "",
            "main",
            TreeConfig::default(),
            RepoOptions::default(),
        )
        .await
        .unwrap(),
    );
    repo.set_protected_branches(vec![]).await.unwrap();

    // Populate trap tables whose names appear inside SQL syntax (`t`, `select`, `orders`)
    // plus two colliding paths (`a/b_c.csv` and `a_b/c.csv` -> `a_b_c`).
    for (path, body) in [
        ("t.csv", "v\n999\n"),
        ("select.csv", "v\n888\n"),
        ("orders.csv", "v\n777\n"),
        ("orders_2025.csv", "v\n42\n"),
        ("a/b_c.csv", "src\nslash\n"),
        ("a_b/c.csv", "src\nunderscore\n"),
    ] {
        repo.put("main", path, Bytes::from(body)).await.unwrap();
    }
    let head = repo
        .commit("main", "seed", BTreeMap::new())
        .await
        .unwrap()
        .to_string();

    let (tables, truncated) = discover_tables(repo.as_ref(), &head, 100, 100)
        .await
        .unwrap();
    assert!(!truncated);
    assert_eq!(tables.len(), 6);

    let r: Arc<dyn Repo> = repo.clone();

    // 1. Only `orders_2025.csv` is fetched (1 data GET = 5 bytes), never `t.csv`, `select.csv`, or `orders.csv`.
    let before = repo.store().stats();
    let (res, loaded) = run_sql(
        r.clone(),
        &head,
        &tables,
        false,
        "SELECT v FROM orders_2025 LIMIT 20",
    )
    .await;
    let after = repo.store().stats();
    assert_eq!(res.unwrap().unwrap().rows, [[Some("42".into())]]);
    assert_eq!(loaded, vec!["orders_2025.csv"]);
    assert_eq!(
        (after - before).bytes_read,
        "v\n42\n".len() as u64,
        "unexpected extra file bytes read"
    );

    // 2. CTE alias `t` does NOT trigger loading `t.csv`.
    let before = repo.store().stats();
    let (res, loaded) = run_sql(
        r.clone(),
        "main",
        &tables,
        false,
        "WITH t AS (SELECT 7 AS x) SELECT x FROM t",
    )
    .await;
    assert_eq!(res.unwrap().unwrap().rows, [[Some("7".into())]]);
    assert_eq!(loaded, Vec::<String>::new());
    assert_eq!((repo.store().stats() - before).bytes_read, 0);

    // 3. Unquoted collided name `a_b_c` errors explicitly; quoted exact path succeeds.
    let (err_res, _) = run_sql(r.clone(), "main", &tables, false, "SELECT src FROM a_b_c").await;
    let err = err_res.unwrap().unwrap_err();
    assert!(matches!(err, crate::sql::SqlError::Input(_)), "{err:?}");
    let msg = err.message();
    assert!(
        msg.contains("ambiguous table name 'a_b_c'")
            && msg.contains("'a/b_c.csv'")
            && msg.contains("'a_b/c.csv'"),
        "{msg}"
    );

    let (ok_res, loaded) = run_sql(
        r.clone(),
        "main",
        &tables,
        false,
        r#"SELECT src FROM "a_b/c.csv""#,
    )
    .await;
    assert_eq!(ok_res.unwrap().unwrap().rows, [[Some("underscore".into())]]);
    assert_eq!(loaded, vec!["a_b/c.csv"]);

    // 4. Bounded catalog scan truncates cleanly, and unindexed files remain queryable via quoted path.
    let (small_catalog, trunc) = discover_tables(repo.as_ref(), "main", 2, 10).await.unwrap();
    assert!(trunc);
    assert_eq!(small_catalog.len(), 2);
    let (ok_unindexed, loaded) = run_sql(
        r,
        "main",
        &small_catalog,
        true,
        r#"SELECT v FROM "orders_2025.csv""#,
    )
    .await;
    assert_eq!(ok_unindexed.unwrap().unwrap().rows, [[Some("42".into())]]);
    assert_eq!(loaded, vec!["orders_2025.csv"]);
}

/// Build an uncompressed multi-row-group Parquet file (`groups` × `rows_per_group` rows)
/// with monotonically increasing `id` and wide pseudo-random `payload` so row-group
/// pruning and ranged reads show up clearly in storage byte counters.
#[cfg(feature = "sql")]
fn multi_row_group_parquet(groups: usize, rows_per_group: usize, payload_len: usize) -> Bytes {
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::parquet::arrow::ArrowWriter;
    use datafusion::parquet::basic::Compression;
    use datafusion::parquet::file::properties::WriterProperties;

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let props = WriterProperties::builder()
        .set_compression(Compression::UNCOMPRESSED)
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, Arc::clone(&schema), Some(props)).unwrap();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for g in 0..groups {
        let mut ids = Vec::with_capacity(rows_per_group);
        let mut payloads = Vec::with_capacity(rows_per_group);
        for r in 0..rows_per_group {
            let id = i64::try_from(g * rows_per_group + r).unwrap();
            ids.push(id);
            let mut s = String::with_capacity(payload_len);
            for _ in 0..payload_len {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                s.push((b'a' + (seed % 26) as u8) as char);
            }
            payloads.push(s);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(payloads)),
            ],
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    Bytes::from(buf)
}

/// #51: UI SQL registers Parquet files over `RefStore` so previews and
/// selective queries use ranged reads instead of loading whole files.
#[cfg(feature = "sql")]
#[tokio::test]
async fn parquet_queries_use_ranged_reads_not_whole_file_loads() {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    use std::collections::BTreeMap;

    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let catalog = Arc::new(Catalog::new(store, ""));
    let repo = Arc::new(catalog.create("lake", "main").await.unwrap());
    repo.set_protected_branches(vec![]).await.unwrap();

    // 12 row groups × 200 rows × 512-byte payload ≈ 1.3 MiB Parquet file.
    let big_pq = multi_row_group_parquet(12, 200, 512);
    let big_size = big_pq.len() as u64;
    assert!(
        big_size > 1_000_000,
        "expected >1 MiB fixture, got {big_size}"
    );

    repo.put("main", "events/big.parquet", big_pq)
        .await
        .unwrap();
    let head = repo
        .commit("main", "seed parquet", BTreeMap::new())
        .await
        .unwrap()
        .to_string();
    let (tables, _) = discover_tables(repo.as_ref(), "main", 100, 100)
        .await
        .unwrap();

    // 1. `LIMIT 20` preview reads only the footer and first row group, far less than the whole file.
    let before = repo.store().stats();
    let (res, loaded) = run_sql(
        Arc::clone(&repo) as Arc<dyn Repo>,
        &head,
        &tables,
        false,
        "SELECT id, payload FROM events_big LIMIT 20",
    )
    .await;
    let delta = repo.store().stats() - before;
    let table = res.unwrap().unwrap();
    assert_eq!(table.rows.len(), 20);
    assert_eq!(table.rows[0][0].as_deref(), Some("0"));
    assert_eq!(table.rows[19][0].as_deref(), Some("19"));
    assert_eq!(loaded, vec!["events/big.parquet"]);
    assert!(
        delta.bytes_read < big_size / 3,
        "LIMIT 20 read {} bytes of a {big_size}-byte Parquet file",
        delta.bytes_read
    );

    // 2. Predicate pushdown + column projection reads only the matching row group's `id` column.
    let before = repo.store().stats();
    let (res, _) = run_sql(
        Arc::clone(&repo) as Arc<dyn Repo>,
        &head,
        &tables,
        false,
        "SELECT id FROM events_big WHERE id = 2250",
    )
    .await;
    let delta = repo.store().stats() - before;
    assert_eq!(res.unwrap().unwrap().rows, [[Some("2250".into())]]);
    assert!(
        delta.bytes_read < big_size / 4,
        "pruned projection read {} bytes of a {big_size}-byte Parquet file",
        delta.bytes_read
    );

    // 3. File-view HTTP handler (`/blob`) previews the Parquet file via ranged reads.
    let app = crate::router(Arc::clone(&catalog) as Arc<dyn crate::RepoSource>, "/ui");
    let before = repo.store().stats();
    let (status, _, html) = get(&app, "/r/lake/blob?ref=main&path=events/big.parquet").await;
    let delta = repo.store().stats() - before;
    assert_eq!(status, 200);
    assert!(html.contains("SELECT * FROM events_big LIMIT 20</textarea>"));
    assert!(html.contains("<td class=\"num\">19</td>"), "{html}");
    assert!(
        delta.bytes_read < big_size / 3,
        "/blob read {} bytes of a {big_size}-byte Parquet file",
        delta.bytes_read
    );
}

/// #51: `.pq` and special URL paths, CSV+Parquet joins, uncommitted staged
/// Parquet files (new and modified), and corrupt/empty Parquet error classification.
#[cfg(feature = "sql")]
#[tokio::test]
async fn parquet_special_paths_joins_staged_and_errors() {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    use std::collections::BTreeMap;

    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let catalog = Arc::new(Catalog::new(store, ""));
    let repo = Arc::new(catalog.create("lake", "main").await.unwrap());
    repo.set_protected_branches(vec![]).await.unwrap();

    let pq_path = "sales/my report #1 (100%).pq";
    for (path, body) in [
        (pq_path, multi_row_group_parquet(1, 3, 16)),
        ("lookup.csv", Bytes::from("id,label\n0,zero\n2,two\n")),
        ("bad.parquet", Bytes::from_static(b"not parquet")),
        ("empty.parquet", Bytes::new()),
    ] {
        repo.put("main", path, body).await.unwrap();
    }
    let head = repo
        .commit("main", "seed", BTreeMap::new())
        .await
        .unwrap()
        .to_string();

    let draft = multi_row_group_parquet(1, 2, 16);
    repo.put("main", "staged/draft.parquet", draft)
        .await
        .unwrap();
    let (tables, _) = discover_tables(repo.as_ref(), "main", 100, 100)
        .await
        .unwrap();
    let r: Arc<dyn Repo> = repo.clone();

    // `.pq` extension + special URL characters via quoted exact path, and CSV+Parquet join.
    let join_q = format!(
        r#"SELECT p.id, l.label FROM "{pq_path}" p JOIN lookup l ON p.id = l.id ORDER BY p.id"#
    );
    let (res, loaded) = run_sql(r.clone(), "main", &tables, false, &join_q).await;
    assert_eq!(
        res.unwrap().unwrap().rows,
        [
            [Some("0".into()), Some("zero".into())],
            [Some("2".into()), Some("two".into())],
        ]
    );
    assert_eq!(loaded, vec![pq_path, "lookup.csv"]);

    // Newly staged uncommitted Parquet file on a branch is queryable.
    let (res, loaded) = run_sql(
        r.clone(),
        "main",
        &tables,
        false,
        "SELECT count(*) AS n FROM staged_draft",
    )
    .await;
    assert_eq!(res.unwrap().unwrap().rows, [[Some("2".into())]]);
    assert_eq!(loaded, vec!["staged/draft.parquet"]);

    // Modified staged Parquet file is seen on `"main"` while `&head` stays pinned to 3 rows.
    repo.put("main", pq_path, multi_row_group_parquet(1, 5, 16))
        .await
        .unwrap();
    let (updated, _) = discover_tables(repo.as_ref(), "main", 100, 100)
        .await
        .unwrap();
    let count_q = format!(r#"SELECT count(*) AS n FROM "{pq_path}""#);
    let (res_staged, _) = run_sql(r.clone(), "main", &updated, false, &count_q).await;
    assert_eq!(res_staged.unwrap().unwrap().rows, [[Some("5".into())]]);
    let (res_pinned, _) = run_sql(r.clone(), &head, &tables, false, &count_q).await;
    assert_eq!(res_pinned.unwrap().unwrap().rows, [[Some("3".into())]]);

    // Corrupt and 0-byte Parquet files classify as `SqlError::Read`.
    for q in ["SELECT * FROM bad", "SELECT * FROM empty"] {
        let err = run_sql(r.clone(), "main", &tables, false, q)
            .await
            .0
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, crate::sql::SqlError::Read(_)), "{q}: {err:?}");
    }
}

/// Regression test for #51 review: keys with literal `.`, `..`, or empty (`//`)
/// segments must never be normalized by `ListingTableUrl::parse` (which turns
/// `x/../y.parquet` into `y.parquet` and would return the wrong file's rows).
#[cfg(feature = "sql")]
#[tokio::test]
async fn parquet_dot_and_empty_segment_keys_read_exact_object() {
    use datafusion::arrow::array::{Int64Array, RecordBatch};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::parquet::arrow::ArrowWriter;
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;

    fn single_row_parquet(val: i64) -> Bytes {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![val]))])
                .unwrap();
        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        Bytes::from(buf)
    }

    assert!(crate::sql::can_stream_parquet("dir/y.parquet"));
    assert!(crate::sql::can_stream_parquet("dir/file 100%#?.pq"));
    assert!(!crate::sql::can_stream_parquet("x/../y.parquet"));
    assert!(!crate::sql::can_stream_parquet("./y.parquet"));
    assert!(!crate::sql::can_stream_parquet("a//b.parquet"));

    let catalog = Catalog::new(Arc::new(InMemory::new()), "");
    let repo = Arc::new(catalog.create("lake", "main").await.unwrap());
    repo.set_protected_branches(vec![]).await.unwrap();

    let cases = [
        ("x/../y.parquet", 111i64),
        ("y.parquet", 222),
        ("./y.parquet", 333),
        ("a//b.parquet", 444),
    ];
    for (path, val) in cases {
        repo.put("main", path, single_row_parquet(val))
            .await
            .unwrap();
    }
    repo.commit("main", "seed", std::collections::BTreeMap::new())
        .await
        .unwrap();

    let (tables, _) = discover_tables(repo.as_ref(), "main", 100, 100)
        .await
        .unwrap();
    let r: Arc<dyn Repo> = repo;

    for (path, expected) in cases {
        let q = format!(r#"SELECT id FROM "{path}""#);
        let (res, loaded) = run_sql(r.clone(), "main", &tables, false, &q).await;
        assert_eq!(
            res.unwrap().unwrap().rows,
            [[Some(expected.to_string())]],
            "wrong rows for {path}"
        );
        assert_eq!(loaded, vec![path]);
    }
}

/// #287: the repository list is paged by name, so a page costs a bounded
/// number of storage requests however many repositories there are.
#[tokio::test]
async fn the_repository_list_is_paged() {
    use ledge_rs_core::Catalog;
    use object_store::memory::InMemory;
    let catalog = Catalog::new(Arc::new(InMemory::new()), "");
    let n = super::home::REPO_PAGE + 7;
    for i in 0..n {
        catalog
            .create(&format!("repo-{i:03}"), "main")
            .await
            .unwrap();
    }
    let app = crate::router(Arc::new(catalog), "/ui");
    let rows = |body: &str| body.matches("<a href=\"/ui/r/repo-").count();

    let (status, _, first) = get(&app, "/").await;
    assert_eq!(status, 200);
    assert_eq!(rows(&first), super::home::REPO_PAGE);
    assert!(
        first.contains(&format!("<b>{n}</b> repositories")),
        "{first}"
    );
    assert!(first.contains("repo-000") && !first.contains("repo-050"));
    let last = format!("repo-{:03}", super::home::REPO_PAGE - 1);
    assert!(
        first.contains(&format!("/ui/?after={last}")),
        "next-page link"
    );

    let (_, _, second) = get(&app, &format!("/?after={last}")).await;
    assert_eq!(rows(&second), 7);
    assert!(second.contains("repo-050") && !second.contains("repo-049\""));
    assert!(
        !second.contains("?after="),
        "the last page has no next link"
    );
    assert!(second.contains("First page"));

    let (status, _, past) = get(&app, "/?after=zzz").await;
    assert_eq!((status, rows(&past)), (200, 0));
    assert!(past.contains("Back to the start"));
}
