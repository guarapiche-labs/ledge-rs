# Quickstart: the demo notebook and the web UI

Try ledge on your machine in about 15 minutes (most of it is the first build). Nothing is published yet (#25), so everything is built from this repository.

You will:
1. run the **marimo demo**: three repositories (bronze/silver/gold), a branch with changes, a row-level diff, **Approve & merge**;
2. open the **web UI** on the lake the demo wrote: branches, git-style diffs, file history, SQL;
3. optionally, run the **server with sign-in and roles** (RBAC).

## 0. Prerequisites

- **Rust** (stable): <https://rustup.rs>
- **uv** (<https://docs.astral.sh/uv/>). It fetches a suitable Python if needed (the demo needs Python 3.11+; `ledgers` itself supports 3.10+)
- About 4 GB of free RAM for the first build

```sh
git clone https://github.com/guarapiche-labs/ledge-rs && cd ledge-rs
```

## 1. Build

```sh
# The CLI (`ledge`) and the server (`ledge-server`). First build: ~10 min.
cargo build --release -p ledge-rs-cli -p ledge-rs-server
export PATH="$PWD/target/release:$PATH"

# The Python package (`import ledgers`) with its `demo` extra (marimo, Polars), from the
# lockfile, into crates/ledge-rs-py/.venv. It compiles the extension (~2 min); after a
# change to the Rust code, run it again to rebuild.
uv sync --project crates/ledge-rs-py --extra demo
```

Check: `ledge --version` and `uv run --project crates/ledge-rs-py python -c "import ledgers; print(ledgers.__version__)"`.

Dependencies are declared in [`crates/ledge-rs-py/pyproject.toml`](https://github.com/guarapiche-labs/ledge-rs/blob/main/crates/ledge-rs-py/pyproject.toml): the `demo` extra for the notebook and the `dev` group (maturin, pytest), locked in `uv.lock`.

## 2. The demo notebook

```sh
uv run --project crates/ledge-rs-py marimo edit examples/python/demo.py
```

marimo opens in your browser. Run the cells top to bottom (or **Run all**). The notebook:
1. creates a **catalog** with three repositories, `bronze`, `silver` and `gold`, in `./demo-lake`;
2. loads `customers.csv` into `silver`'s `main`. `main` is **protected** (it only accepts merges), so the load goes through a branch;
3. creates the branch `enrich-customers` with two changes: a **new file** (`regions.csv`), and **rows added and deleted** in `customers.csv`;
4. shows the **review**: which files changed, and which rows were added (`+`) or removed (`−`);
5. waits for you to press **Approve & merge into main**, then shows the history (author vs committer).

Good to know:
- The lake goes to `./demo-lake`, relative to where you started marimo. Each run starts fresh; set `LEDGE_DEMO_DIR=/some/path` to put it elsewhere.
- Without a browser: `uv run --project crates/ledge-rs-py python examples/python/demo.py` runs the whole flow and approves the merge itself.

## 3. The web UI on the demo lake

```sh
ledge --repo ./demo-lake ui        # http://127.0.0.1:8080/ui  (no sign-in: local only)
```

Things to try:
- **silver → Compare**: base `main~1`, head `main`. You'll see the merged commit, the changed files, and the **row diff** of `customers.csv` (red: removed, green: added).
- **silver → Files**: click `customers.csv`. Tabular files open the **SQL** page with `SELECT * FROM customers LIMIT 20`. Edit the query and press **Run**, e.g.
  ```sql
  SELECT c.name, r.region FROM customers c JOIN regions r USING (country) ORDER BY 1
  ```
  The **Ref** field takes any branch, tag, commit id or expression such as `main~1`, so you can query an older version.
- **A file's history**: from a file's page, follow **history**. Every commit that changed the file is listed, with **Query** at that version and **Diff vs previous**. This is how you compare pipeline runs.
- **silver → Commits**: first-parent history; click a commit for its diff.
- **Uncommitted changes**: write to a branch without committing (`ledge put …`), and the Overview shows "N uncommitted" next to it. Follow it to the changes' diffs. When a table's columns changed, the diff starts with them (added, removed, retyped in Parquet).

Stop with Ctrl-C. `ledge ui` also works on a single repository, or on `s3://bucket/prefix` (with the usual `AWS_*` variables).

## 4. Optional: the server, with sign-in and roles

The same lake, served by `ledge-server` with authentication on. You sign in to the UI with an access key; a second identity only sees what it's granted.

```sh
ledge-server --storage ./demo-lake --auth on \
  --listen 127.0.0.1:8080 --metrics-listen 127.0.0.1:9090 \
  --bootstrap-admin-key-id LKQUICKSTARTADMIN001 \
  --bootstrap-admin-secret change-me-to-something-long \
  --ui-secure-cookies false          # plain HTTP on localhost only
```

- **The UI:** open <http://127.0.0.1:8080/ui> and sign in with the access key id `LKQUICKSTARTADMIN001` and the secret above. You're the bootstrap admin, so you see all three repositories.
- **A second identity with read access to `silver` only.** In another terminal:
  ```sh
  export LEDGE_SERVER=http://127.0.0.1:8080
  export LEDGE_ACCESS_KEY_ID=LKQUICKSTARTADMIN001 LEDGE_SECRET_ACCESS_KEY=change-me-to-something-long
  curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" -XPOST $LEDGE_SERVER/api/v1/principals \
    -H 'content-type: application/json' -d '{"name":"analyst"}'
  curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" -XPOST $LEDGE_SERVER/api/v1/principals/analyst/keys
  #   -> {"access_key_id":"LK…","secret":"…"}  (the secret is shown only once)
  ledge access grant reader service:analyst --scope silver
  ledge access list
  ```
  Sign out in the UI and sign in with the analyst's key: only `silver` is listed, and the others answer "not found". Roles and scopes are in [deploying.md](deploying.md#access-control-rbac).
- **Use the API:** the description is at <http://127.0.0.1:8080/api/v1/openapi.json> (no sign-in needed). Load it into any OpenAPI viewer.
- **Run the notebook against the server:** in `demo.py`, replace `ledgers.Catalog.local(lake, …)` with
  ```python
  ledgers.Catalog.connect("http://127.0.0.1:8080", access_key_id="LKQUICKSTARTADMIN001", secret="change-me-to-something-long")
  ```

`--auth none` skips sign-in entirely (everyone is an admin). Use it for local experiments only.

## 5. On Kubernetes

The Helm chart serves the same UI at `/ui`. See [deploying.md](deploying.md): install, `kubectl port-forward svc/ledge 8080:8080`, then sign in with the bootstrap admin's key. Set `LEDGE_SESSION_KEY` (the same value on every replica) so UI sessions survive restarts.

## 6. Optional: `ledge://` paths in pandas and Polars

With the `fsspec` extra, Python data tools read and write ledge paths directly: `ledge://<repo>/<ref>/<path>`.

```sh
uv sync --project crates/ledge-rs-py --extra demo --extra fsspec --group interop   # + fsspec, pandas, pyarrow
uv run --project crates/ledge-rs-py python
```
```python
import pandas as pd
opts = {"location": "./demo-lake"}          # or "http://127.0.0.1:8080" with access_key_id=…, secret=…
df = pd.read_csv("ledge://silver/main~1/customers.csv", storage_options=opts)   # any ref
```

Writes go to a branch and stay uncommitted until `fsspec.filesystem("ledge", **opts).commit("ledge://silver/<branch>", "message")`. [examples/python/fsspec_example.py](https://github.com/guarapiche-labs/ledge-rs/blob/main/examples/python/fsspec_example.py) walks through a full run branch.

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| `import ledgers` fails | Run `uv sync --project crates/ledge-rs-py --extra demo` (step 1), and use `uv run --project crates/ledge-rs-py …` |
| marimo is missing | The demo extra needs Python 3.11+: `uv sync --project crates/ledge-rs-py --extra demo --python 3.12` |
| The UI sign-in loops back to the login page | Plain HTTP on a non-localhost address: start the server with `--ui-secure-cookies false` |
| `ledge ui` shows no repositories | Point `--repo` at the directory that contains `repos/` (the demo's `./demo-lake`), or at a single repository |
| `bootstrap secret (at least 16 characters)` | Use a longer `--bootstrap-admin-secret` |
| The first build runs out of memory | `cargo build --release -j 2 …` |
