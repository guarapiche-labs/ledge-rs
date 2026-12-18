# Web UI

- **Status:** Implemented (v0, read-only)
- **Date:** 2026-12-18
- **Crates:** `ledge-rs-ui` (new), `ledge-rs-server` (`/ui`, sessions), `ledge-rs-cli` (`ledge ui`)

## Problem

People need to see what changed before they merge: branches, history, files and, above all, **git-style diffs**. For tabular data the useful diff is per row, not per byte. They also want quick answers from the data itself (**SQL over CSV/Parquet**) at any branch, tag or commit, without setting up a query engine.

Requirements from the project owner: as much Rust as possible, and a look inspired by the rivers UI.

## Design

**Rendering.** HTML is rendered on the server with `maud` (compile-time templates; output is escaped by default). There is **no JavaScript**. Pages are plain links and `GET` forms, so every view has a shareable URL, and the UI ships inside the binaries without a Node toolchain or a WASM build. The look (palette, "plates" layering, monospace data, uppercase micro-labels) is inspired by [rivers](https://github.com/ion-elgreco/rivers) (Apache-2.0). The stylesheet is our own; no rivers code is copied.

**Crate boundary.** `ledge-rs-ui` exposes `router(source, base)` and `mount(app, base, source)`. Repositories come from a `RepoSource` trait (list + open `Arc<dyn Repo>`), implemented by `ledge_rs_core::Catalog`, by the server (over its catalog), and by the CLI for a single repository. If the host signs users in, it inserts a `Viewer` request extension, which shows up in the sidebar.

**Pages** (under `/ui`):

| Path | Shows |
| --- | --- |
| `/` | repositories, default branch, last commit |
| `/r/{repo}` | branches (protected, uncommitted count, head), tags, "Compare" per branch |
| `/r/{repo}/tree?ref&path` | one directory level at a ref; clicking a tabular file opens the SQL console with `SELECT * FROM <table> LIMIT 20` |
| `/r/{repo}/blob?ref&path` | metadata, **when the file was last committed** (and by which commit), and a preview: 20 rows for tabular files, text otherwise |
| `/r/{repo}/history?ref&path` | **versions of one file**: each commit (in the last 200) that changed it, with age, author and size, plus "Query" at that version and "Diff vs previous". This compares pipeline runs. |
| `/r/{repo}/raw?ref&path` | download (`application/octet-stream`, `attachment`, `nosniff`: never rendered inline) |
| `/r/{repo}/log?ref` | first-parent history |
| `/r/{repo}/commit/{id}` | commit details and its diff against the first parent |
| `/r/{repo}/compare?base&head` | commits on head that are not on base, changed files, and a diff per file |
| `/r/{repo}/sql?ref&q` | SQL console; the ref is free text (branch, tag, commit id, `main~3`); tables show when they were written and when they were last committed |

**Diffs.**
- File list from `Repo::diff(base, head)` (tree diff, two-dot).
- Tabular files (by extension: `.csv`, `.tsv`, `.parquet`, `.json`/`.jsonl`/`.ndjson`) get a **row diff**: rows only in base (`−`) and only in head (`+`), as *multisets*. DataFusion's `EXCEPT ALL` did not preserve duplicates in testing, so each duplicate is numbered with `row_number() OVER (PARTITION BY <all columns>)` and a set `EXCEPT` is run on the numbered rows. If the schemas differ, the diff falls back to text.
- Other text gets a unified diff (`similar`, 3 lines of context, hunk headers, line numbers).
- Binary files show the size change.
- Limits: full diffs for the first 50 files, 200 rows per side, files up to 256 MiB.

**SQL.** Apache DataFusion (Apache-2.0), behind the default cargo feature `sql`.
- Tabular files at the ref become tables named after their path (`sales/2024/q1.parquet` → `sales_2024_q1`). Only the tables a query mentions are loaded, from the ref, into memory (`MemTable`).
- **Read-only:** the statement is parsed first and must be a single `SELECT`/`WITH`/`EXPLAIN`. DataFusion's `SQLOptions` also disallow DDL, DML (including `COPY … TO`, which could write to the server's filesystem) and statements.
- **Bounded:** 512 MiB memory pool, 256 MiB of input per query, 1,000 result rows.

**"Last committed".** An entry's `mtime` is when the bytes were written, which can be before the commit. The commit that last changed a path is found by walking first-parent history and comparing the entry identity at each commit (one `stat` per commit, at most 50 for the blob and SQL pages and 200 for the history page). A per-path index would make this O(1); that is a follow-up if it shows up in latency.

**Authentication** (server).
- With `--auth none`, the UI is open and shows "anonymous".
- With auth on, `/ui/login` takes a service-principal access key or an OIDC token, verified by the same `Authenticator` as the API. On success the server sets `ledge_session`: `b64(name).admin.expiry.MAC`, where MAC is keyed BLAKE3 with a key derived from `LEDGE_SESSION_KEY` (random if unset; that is logged, because sessions then end on restart and don't span replicas).
- The cookie is `HttpOnly`, `SameSite=Strict`, `Path=/ui`, and `Secure` unless `LEDGE_UI_SECURE_COOKIES=false`. It lasts 8 hours.
- The `next` redirect only accepts paths under `/ui` (no open redirect).
- The cookie is **not** an API credential: `/api/v1` still requires `Authorization`.
- The UI only reads, so there is no CSRF surface beyond login and logout, and `SameSite=Strict` covers those.

**Authorization.** None beyond authentication, the same as the API today: any signed-in principal can read every repository. Repository-level RBAC (backlog) will apply to the UI through `RepoSource`.

**Local use.** `ledge --repo <dir|s3://…> ui [--listen 127.0.0.1:8080]` serves either one repository (if the location is one) or a catalog (`repos/<name>/`), with no authentication, on localhost.

## Alternatives considered

- **Leptos with hydration (as in rivers).** Richer interactivity, but it needs a WASM build (cargo-leptos), more CI time and a larger dependency surface. SSR without JavaScript covers browse/diff/query. Leptos can be adopted later if interactive features need it.
- **htmx / vendored JavaScript.** Not needed for v0; it would add a third-party asset to license-track.
- **DuckDB.** Excellent, but C++. DataFusion keeps the stack in Rust and is permissively licensed.
- **Polars (Rust) for SQL.** Its SQL front end is narrower than DataFusion's, and its crates churn quickly.
- **Writes from the UI (merge buttons, uploads).** Deferred until RBAC and CSRF tokens exist; the API, CLI and Python cover writes.

## Follow-ups

- Merge-base ("three-dot") compare, and pull requests with stored review state.
- Uncommitted changes view; schema diff for tables; pagination for large trees and logs.
- OIDC browser login (authorization code + PKCE) instead of pasting a token.
- Presigned reads for previews of large objects.

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| <https://github.com/ion-elgreco/rivers> (Apache-2.0; screenshots, `tokens.css` palette) | 2026-12-18 | Visual style: palette, layout, typography |
| <https://datafusion.apache.org> (crate docs) | 2026-12-18 | SQL engine API, `SQLOptions` |

Everything else (page set, diff semantics, session design) is our own.

- [x] I did not consult lakeFS source code (any version) for this design.
