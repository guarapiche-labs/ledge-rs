# Web UI

- **Status:** Implemented (v0, read-only). Layout v1: accepted as proposed (2026-12-19), with the file-view query and SQL Studio change (2026-12-20); implemented (PRs 1–5)
- **Date:** 2026-12-18 (layout v1: 2026-12-19)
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
| `/r/{repo}` | branches (protected, uncommitted count, head, how each relates to the default branch, "Compare"), recent activity on the default branch, tags, settings |
| `/r/{repo}/tree?ref&path[&after]` | the directory tree on the left; one directory level at a ref on the right (pages of 200), with the commit that last changed each file |
| `/r/{repo}/blob?ref&path[&q]` | the tree, a metadata strip with **when the file was last committed**, the recent **versions**, and for a tabular file an editable query whose result is the preview (text otherwise) |
| `/r/{repo}/history?ref&path` | **versions of one file**: each commit (in the last 200) that changed it, with age, author and size, plus "Query" at that version and "Diff vs previous". This compares pipeline runs. |
| `/r/{repo}/raw?ref&path` | download (`application/octet-stream`, `attachment`, `nosniff`: never rendered inline) |
| `/r/{repo}/log?ref` | first-parent history |
| `/r/{repo}/commit/{id}` | commit details and its diff against the first parent |
| `/r/{repo}/compare?base&head[&file]` | the changed files as a tree on the left; base and head, totals and Swap on one line; the commits on head that are not on base folded into one line; a collapsible diff per file (`file` starts open) |
| `/r/{repo}/sql?ref&q` | SQL Studio: the tables at the ref with their columns on the left; a free-form query (the ref is free text: branch, tag, commit id, `main~3`), its result, and when each file it read was last committed |

**Diffs.**
- File list from `Repo::diff(base, head)` (tree diff, two-dot).
- Tabular files (by extension: `.csv`, `.tsv`, `.parquet`, `.json`/`.jsonl`/`.ndjson`) get a **row diff**: rows only in base (`−`) and only in head (`+`), as *multisets*, computed by `ledge-rs-tables` on Arrow's row format ([design 0009](0009-row-diffs.md); it was a numbered-duplicates `EXCEPT` in DataFusion until #101). If the columns differ, the diff falls back to text.
- Other text gets a unified diff (`similar`, 3 lines of context, hunk headers, line numbers).
- Binary files show the size change.
- Limits (#282; the 32 MiB limit decided by Gian, 2026-12-23). A page of diffs costs a few seconds of CPU and a few MB of HTML at most, whatever the files:
  - full diffs for the first 50 files, 200 rows per side;
  - a table is diffed only if its two versions are at most **32 MiB** together (the UI is for quick checks, and Parquet decodes to several times its size); larger tables point to `ledge diff --rows` and Python's `diff_rows`, which keep a 256 MiB limit on the caller's own machine;
  - text up to 2 MiB per side. Larger files are summarised from their sizes and never read;
  - each text diff is computed once, and approximates after 2 s; a page stops diffing after 10 s;
  - at most 2,000 lines per text diff and 10,000 per page are rendered, then a note says the diff was truncated;
  - diffs run on blocking threads, as many at once as the process has CPUs (at least 2), so they never hold up other requests.
- The file view previews the first 64 KiB of a file that isn't a table.

**SQL.** Apache DataFusion (Apache-2.0), behind the default cargo feature `sql`.
- Tabular files at the ref become tables named after their path (`sales/2024/q1.parquet` → `sales_2024_q1`). Only the tables a query mentions are registered: CSV, TSV and JSON-lines files are loaded into memory (`MemTable`), while Parquet files are registered as `ListingTable`s over `RefStore` (#55, #51) so DataFusion fetches only the footer and needed row groups / column chunks via ranged reads (pinned to the resolved commit for committed files, and live-following for uncommitted files on a branch).
- **Read-only:** the statement is parsed first and must be a single `SELECT`/`WITH`/`EXPLAIN`. DataFusion's `SQLOptions` also disallow DDL, DML (including `COPY … TO`, which could write to the server's filesystem) and statements.
- **Bounded:** 512 MiB memory pool, 32 MiB of total bytes read per query across in-memory tables and ranged Parquet reads (#282, #51), 1,000 result rows, and at most half as many queries at once as the process has CPUs (at least 1).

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

## Layout v1 (#97)

Status: **accepted as proposed** by Gian on 2026-12-19 (#121), as mocked and with no changes. It is implemented in the PRs listed at the end of this section. Smaller improvements come later, as separate issues. The mockups are static HTML in [`mockups/ui-layout/`](mockups/ui-layout/) (open `overview.html`, `files.html`, `file.html`, `compare.html` or `sql.html` in a browser), with screenshots at 1440×900 next to the current UI on the same data (the demo lake plus five pipeline runs).

### What's wrong with v0 (from the screenshots)

| | Now | Effect |
| --- | --- | --- |
| **Frame** | A 232 px sidebar holds five links. The ref picker is different on every page (a dropdown on Files, free text on SQL, two dropdowns on Compare). | The sidebar costs width and gives no context. Switching tabs loses the ref. |
| **Width** | Every table is 100% wide and its columns spread evenly. | A 3-column SQL result spans 1,130 px with gaps of 300 px. Meanwhile commit messages and "20s ago" wrap onto two lines (branches page). |
| **Hierarchy** | Every page is a stack of identical panels with the same uppercase caption. | On Compare, the commit table comes first and the diffs start below the fold. Diff file headers look like table headers. |
| **Files** | One directory level per page, a "Details" button per file, no tree, no path navigation. | Deep lakes take many clicks; there's no sense of place. |
| **Density** | Rows are about 40 px, with generous panel padding. | The branches page shows 7 rows on a laptop. |
| **Small screens** | The sidebar is fixed. | Below about 1,000 px the content gets squeezed. |

Current: [branches](mockups/ui-layout/img/current-repo.png) · [files](mockups/ui-layout/img/current-files.png) · [compare](mockups/ui-layout/img/current-compare.png) · [SQL](mockups/ui-layout/img/current-sql.png)

### The proposal

1. **One header instead of the sidebar.** A 48 px app bar holds the brand, a **repository switcher**, a **ref switcher** (branch, tag, commit or any expression such as `main~3`), a "go to file, branch or commit" box, and who you are. Below it, repository **tabs**: Overview · Files · Commits · Compare · SQL · Settings (admins). The ref chosen in the header is carried in every tab's URL (`?ref=`), so there is one picker, not one per page. Without JavaScript, the switchers are `<details>` menus of links, plus a small `GET` form for free-text refs.
2. **Two page widths.** Reading pages (Overview, Commits, Settings) are capped at 1,240 px and centred. Data pages (Files, file view, Compare, SQL) are wider, capped at 1,600 px, and also centred. The tabs line up with the page's column; only the app bar spans the window. *(Changed 2026-12-20 at Gian's request: data pages first used the full width.)*
3. **Tables size their columns to the content.** Fixed-size cells (ids, sizes, times, chips, buttons) are `nowrap` and take only what they need. One or two flexible columns (path, message) take the rest and truncate with an ellipsis, with the full text on hover. Data tables (previews, results, row diffs) are as wide as their columns, with numbers right-aligned and the column type in the header (`orders i64`).
4. **Split views on data pages.** A sticky 280 px navigation column next to the content:
   - **Files:** a directory tree (`<details>`, no JavaScript);
   - **Compare:** the changed files as a tree, with `+`/`−` per file and per directory;
   - **SQL:** the tables at the ref, with their columns.

   Below 1,100 px, the column moves above the content.
5. **The main thing first.** Each page head is one line: the title or the **path, with every segment a link**, then the metadata, then actions on the right.
   - **Compare** shows diffs first; the commits fold into a one-line strip. File headers are sticky and collapsible (`<details>`). Table diffs start open, and small text diffs start collapsed when there are many files.
   - **The file view** shows a metadata strip (size, format, rows × columns, last commit, checksum), a preview with row numbers and types, and a **Versions** column (the file's history, #102).
6. **Denser.** Rows are 30 px (26 px in data tables), the base font is 13.5 px, and data is in 12.5 px monospace. The branches page fits about 20 rows on a laptop.
7. **Unchanged:** the palette and typography (rivers-inspired), no JavaScript (links and `GET` forms), and every existing URL (new query parameters only).

Proposed: [overview](mockups/ui-layout/img/proposed-overview.png) · [files](mockups/ui-layout/img/proposed-files.png) · [file](mockups/ui-layout/img/proposed-file.png) · [compare](mockups/ui-layout/img/proposed-compare.png) · [compare at 1,024 px](mockups/ui-layout/img/proposed-compare-laptop.png) · [SQL](mockups/ui-layout/img/proposed-sql.png)

![Proposed compare page](mockups/ui-layout/img/proposed-compare.png)

### New data some pages need

- **Ahead/behind the default branch** per branch (Overview): a merge base plus two first-parent counts per branch. Cheap for tens of branches; capped otherwise.
- **Last commit per entry** in directory listings (Files): one path-history lookup per entry (#102). It is bounded by the page size, and a per-path index (#49) would make it O(1).
- **Go-to box:** prefix matching over branch names, tags, commit ids and paths at the current ref, as a `GET` form that lands on the best match.

### Decisions

Accepted as mocked, so the questions asked with the proposal are settled as follows:
1. **Header:** a top bar with repository tabs replaces the left sidebar.
2. **Landing page of a repository:** the branches overview.
3. **Diff expansion:** table diffs and the file the user selected start open. Small text diffs start collapsed when a compare has more than a screenful of diffs. File headers are sticky.
4. **Go-to box:** part of the layout, in the header.
5. **Anything else:** smaller improvements are left for later, as separate issues.

### Change after acceptance: the query lives in the file view, and SQL becomes SQL Studio (2026-12-20)

Gian decided this on 2026-12-20 (session 5). It replaces the mock's "Query" button and "open in SQL →" link on the file view.

- **File view of a tabular file** (`/blob?ref&path[&q]`): the metadata strip, then an **editable query box prefilled** with `SELECT * FROM <table> LIMIT 20`, then its result. That result *is* the preview: there is no separate preview table and no "edit in SQL" step. Submitting the form reruns the query on the same page. `q` is in the URL, so a query on a file can be shared.
  - `<table>` is the file's table name, or its quoted exact path when two files map to the same name (as on the SQL page, #147). The query may reference other tables at the same ref too; it uses the same read-only, bounded engine.
  - The **Versions** column, the ref switcher and the History links **keep `q`**, so the same query reruns on another version of the file. That is a cheap way to compare pipeline runs.
  - **Clicking a tabular file in the tree opens the file view**, no longer the SQL console.
  - Non-tabular files, and builds without the `sql` feature, keep the static preview (text, or the first rows read by `ledge-rs-tables`).
- **The SQL tab is renamed SQL Studio.** It is a free-form playground over the whole repository at the chosen ref: the table list (with columns) on the left is preloaded with every tabular file at the ref, and the user can write any read-only query across them (joins, CTEs, `EXPLAIN`). It opens with a starter query on the first table. Its limits are those in **SQL** above (and the bounded table scan from #147).

### Implementation plan

Five PRs, each usable on its own:
1. the frame (app bar, tabs including **SQL Studio**, ref switcher, widths, density) across every page. **Done:**
   - the repository switcher is a menu with the current repository and "All repositories" (listing every repository on each page view would cost one storage request per repository);
   - the ref switcher lists up to 30 branches and 30 tags, and reloads the current page at the ref picked, or at any expression typed in its field;
   - the go-to box (`/r/{repo}/goto?ref&q`) lands on an exact branch or tag, then a file, a directory, a branch or tag by prefix, and finally a commit id or ref expression;
   - tables size their columns to their content, with one flexible column that truncates;
   - everything below the app bar is centred (reading pages 1,240 px, data pages 1,600 px), and the tabs align with the page;
   - screenshots: [overview](mockups/ui-layout/img/v1-pr1-overview.png) · [file](mockups/ui-layout/img/v1-pr1-file.png) · [600 px](mockups/ui-layout/img/v1-pr1-narrow.png);
2. the files tree and the file view **with the inline query** (this carries the shared query box and result components). **Done:**
   - Files and the file view are split views. The tree is `<details>` menus opened down to the current directory, one `list_dir` page (200 entries) per open level, so a page never reads the whole lake (AR-14). Other directories are links.
   - The Files table shows one directory level (`list_dir`, pages of 200 with "Next page"), each file with the commit that last changed it. That costs one `list_dir` per commit (at most 50), not one history walk per file, and only when the directory fits on one page.
   - The file view: path, History and Download on one line; a strip with size, format, last commit, checksum and write time; the query box and its result (row numbers, column types, numbers right-aligned); and a Versions column (the commits among the last 50 that changed the file, each linked to the file at that commit **with the same query**).
   - In the file view, the file's own table name always means this file. No catalog scan is needed unless the query names other tables; then the bounded scan of the SQL page is used, and another file with the same name must be quoted. This replaces "quoted exact path on a collision" for the default query.
   - The ref switcher, the Versions links and History keep `q`. History's "Query" buttons became "View" (the file view at that version).
   - Pages that already list branches and tags pass them to the frame (`Page::with_refs`) instead of listing them twice (AR-14).
   - screenshots: [files](mockups/ui-layout/img/v1-pr2-files.png) · [file](mockups/ui-layout/img/v1-pr2-file.png) · [900 px](mockups/ui-layout/img/v1-pr2-narrow.png);
3. Compare as a split view. **Done:**
   - One line: the base and head pickers, the number of commits and files, the total `+`/`−` rows or lines, and Swap. The commits fold into one line (`<details>`) that shows the first three.
   - Left: the changed files grouped by directory, with `A`/`M`/`D` and `+`/`−` per file and per directory (the first 1,000 files), each linked to its diff.
   - Right: one `<details>` per diff with a sticky header (kind, path, "rows (multiset)" for tables, `+`/`−`, View). Table diffs always start open; with more than six diffs on the page, text diffs start collapsed, except the file named by `file` (History's "Diff vs previous" sets it). Numbers are right-aligned in row diffs.
   - A commit's page uses the same view for its diff.
   - screenshot: [compare](mockups/ui-layout/img/v1-pr3-compare.png);
4. SQL Studio as a split view (table list with columns), reusing PR 2's components. **Done:**
   - The left column lists every table found by the bounded scan (#147), each a `<details>` with its size, its columns and types, the file it reads, and a starter query. The tables the current query reads start open. Names shared by two paths are listed by their quoted path.
   - Columns come from a few bytes of each file, not the whole file: the first 64 KiB of a CSV, TSV or JSON-lines file (its complete lines; types inferred from them), or a Parquet file's footer (one ranged read of 64 KiB, a second one for footers up to 4 MiB). This is done for the first 100 tables, eight at a time. A file whose columns can't be read says so; the query reports real errors.
   - The query box (shared with the file view) carries the ref as a free-text field and grows with the query; below the result, the files the query read show when they were last committed.
   - screenshot: [SQL Studio](mockups/ui-layout/img/v1-pr4-sql.png);
5. the overview with ahead/behind. **Done:**
   - Branches come default first, then by most recent change, each with its head, last commit, and how it relates to the default branch: *up to date*, *merged* (its head is in the default branch's history through a merge), or `n ↑ m ↓`, counted on first-parent chains from where the branch meets the default branch's chain. The default branch's history is searched to 200 first-parent commits (800 through merges), and counts are computed for the 50 most recently changed branches.
   - A side column: recent activity on the default branch, tags, and the repository's default branch and protected patterns.
   - screenshot: [overview](mockups/ui-layout/img/v1-pr5-overview.png).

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
