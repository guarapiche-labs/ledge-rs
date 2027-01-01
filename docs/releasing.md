# Releasing

Releases are cut by [release-please](https://github.com/googleapis/release-please) (#21). Nothing is versioned or published while the repository is private (#25): every publishing step checks that the repository is public.

## How a release happens

1. **Release PR.** On every push to `main`, `.github/workflows/release-please.yml` keeps one PR open. That PR bumps the version (the workspace `Cargo.toml` and its internal dependencies, `Cargo.lock`, and the chart's `version` and `appVersion`) and writes `CHANGELOG.md` from the Conventional Commit subjects since the last release. Review it like any other PR. On this PR only, `release.yml` packages and verifies every crate and builds every wheel and the sdist, without publishing. Its last job, **Release builds**, must pass before you merge.
2. **Tag.** Merging that PR makes release-please tag `vX.Y.Z` and create the GitHub release.
3. **Dispatch.** A tag made with `GITHUB_TOKEN` starts no workflows by itself, so release-please then dispatches `release.yml`, `k8s.yml` and `docs.yml` on the new tag (#303). This is what failed for v0.1.0: its tag published nothing until it was re-created by hand.
4. **Artifacts.** The runs on the tag publish:
   - `.github/workflows/release.yml`, which builds everything first and publishes only if all of it succeeded, crates.io before PyPI:
     - **crates.io:** `ledge-rs-core`, `-tables`, `-client`, `-ui`, `-cli` and `-server`, packaged, verified and published in dependency order (`cargo publish --workspace`). Only crates whose version isn't on crates.io yet are published (`tools/release/crates_to_publish.py`, #297), so the job can be re-run after a partial or manual publish;
     - **PyPI:** `ledge-rs-py` as abi3 wheels for Linux x86_64 and aarch64 (manylinux 2.28), macOS arm64 and x86_64, and Windows x64, plus the sdist;
   - `.github/workflows/k8s.yml`: the multi-arch image `ghcr.io/guarapiche-labs/ledge-rs:X.Y.Z` (with SBOM and provenance), the chart `oci://ghcr.io/guarapiche-labs/charts/ledge`, and Artifact Hub's repository metadata ([`deploy/helm/artifacthub-repo.yml`](https://github.com/guarapiche-labs/ledge-rs/blob/main/deploy/helm/artifacthub-repo.yml), the verified-publisher ID) under the chart's tag `artifacthub.io`.

Both registries use **trusted publishing**: GitHub's OIDC token, with no API token stored in the repository. The one exception is the very first crates.io publish (below).

The first release was **v0.1.0** (2026-12-23), pinned with `"release-as": "0.1.0"` in `release-please-config.json` until it was out. Since then, versions follow the commits: `feat` bumps the patch, and a breaking change bumps the minor version while below 1.0.

## Dry run

*Actions → release → Run workflow* **on a branch** (`main`) packages and verifies every crate and builds every wheel and the sdist, and publishes nothing. **On a `v*` tag it publishes**, exactly like the tag's own release: choose the branch, not a tag, for a dry run. PyPI still waits for approval of the `pypi` environment either way. It costs CI minutes (about 5 runners, roughly 15–25 minutes each), so run it on purpose, after changes to the packaging. The release PR runs the same thing by itself (0.1.4 was tagged without it, and then failed).

## Image retention (GHCR)

Every push to `main` publishes a multi-arch image, and GHCR lists each part as its own package version: the index (`sha-<commit>`), its per-platform images and attestation manifests (untagged), and the provenance attestation (`sha256-<digest>`) with its bundle. **Never delete untagged versions in bulk**: the images of every tagged index are untagged, and deleting them breaks the tag ("manifest unknown").

`.github/workflows/ghcr-retention.yml` runs [`tools/release/ghcr_retention.py`](https://github.com/guarapiche-labs/ledge-rs/blob/main/tools/release/ghcr_retention.py) (#295):
- **Kept:** every release tag (`X.Y.Z`, `latest`), `main`, and the newest 20 `sha-*` builds, each with every manifest its index lists and its attestation, read from the registry.
- **Deleted:** older `sha-*` builds with their parts, and orphans. If any kept manifest can't be read, nothing is deleted.
- **When:** every Monday it only lists what it would delete, in the run's summary. Deleting is a manual run (*Actions → GHCR retention → Run workflow*, tick `delete`), after reading a dry run.
- **Setup, once:** deleting needs the repository to have the **Admin** role in the package's *Package settings → Manage Actions access*. Listing needs only read.

The first dry run (2026-12-24, locally with the App token) would have kept 140 versions (`0.1.0`, `0.1.1`, `latest`, `main` and 20 `sha-*` builds) and deleted 191. After the first deletion, check that `main`, the release tags and the newest `sha-*` still pull anonymously. The chart repository (`charts/ledge`) gets the same treatment if it accumulates.

## One-time setup (maintainer, before v0.1.0)

These need the owner's accounts and can't be done by automation:

1. **Reserve the names** (#25). crates.io: `ledge-rs-core`, `ledge-rs-tables`, `ledge-rs-client`, `ledge-rs-ui`, `ledge-rs-cli`, `ledge-rs-server`. PyPI: `ledge-rs-py`. (PyPI refuses `ledge-rs`: its typosquatting check treats it as the same name as the existing project `ledgers`. PyPI claims a name only on the first upload, so the pending publisher below doesn't reserve it.)
2. **crates.io trusted publishing.** It can only be configured for a crate that exists, so v0.1.0 is published by hand: see [First publish to crates.io](#first-publish-to-cratesio).
3. **PyPI trusted publishing.** Add a *pending publisher* for project `ledge-rs-py` with owner `guarapiche-labs`, repository `ledge-rs`, workflow `release.yml` and environment `pypi`. In GitHub, create the environment `pypi` (*Settings → Environments*), optionally with required reviewers.
4. **Let Actions open the release PR.** *Settings → Actions → General → Workflow permissions →* tick **Allow GitHub Actions to create and approve pull requests**. If it's greyed out, enable it first at the organisation level (*Organisation settings → Actions → General*). Without it, release-please creates its branch but fails with "GitHub Actions is not permitted to create or approve pull requests" (#257). An approval from Actions doesn't count for `main`: the ruleset requires a code owner's review, which is Gian's.
5. **Release PRs and CI.** PRs opened with the default `GITHUB_TOKEN` don't trigger other workflows, so CI doesn't run on the release PR by itself, and neither does the `Cargo.lock` refresh commit. `main`'s ruleset requires the CI and CodeQL checks, and should require **Release builds** too, so the release PR can't merge until they've run. Either close and reopen it to run CI (do it after the `Cargo.lock` commit has landed), or give release-please a GitHub App token (`token:` input) so that its PRs trigger CI.

## First publish to crates.io

Decided by Gian on 2026-12-23 (#297): v0.1.0 goes to crates.io by hand, once, from the release tag. Every later release uses trusted publishing only, and no API token is kept.

1. **Merge the release PR.** release-please tags `v0.1.0` and the tag runs `release.yml`. Its `crates.io` job **fails on purpose** at "Crates still to publish": no crate exists yet, so trusted publishing can't be configured. PyPI waits for that job (step 6), and the image and chart are published meanwhile.
2. **Create a short-lived token** on crates.io (*Account Settings → API Tokens*): scope `publish-new` (plus `publish-update`), an expiry of one day, and the crate pattern `ledge-rs-*`.
3. **Publish from the tag**, on a clean checkout:
   ```sh
   git fetch --tags && git checkout v0.1.0
   cargo login            # paste the token
   cargo publish --workspace --exclude ledge-rs-py --locked
   cargo logout
   ```
   Cargo publishes the six crates in dependency order and waits for each to appear in the index. If it stops halfway, run the same command again with `--exclude` for each crate already published.
4. **Add the trusted publisher to each crate** (`ledge-rs-core`, `-tables`, `-client`, `-ui`, `-cli`, `-server`): *crate → Settings → Trusted Publishing →* repository owner `guarapiche-labs`, repository `ledge-rs`, workflow `release.yml`, no environment.
5. **Revoke the token** on crates.io.
6. **Re-run the failed `crates.io` job** (*Actions → the tag's release run → Re-run failed jobs*). It finds every crate already published and finishes without publishing anything. From then on, the job publishes each release through trusted publishing.
