# Going public: checklist

The steps that need the owner (Gian) when the repository is made public, collected in one place. Release automation (release-please, crates.io and PyPI publishing) checks `github.event.repository.private` and starts by itself. CodeQL, secret scanning, push protection and image attestations already run while private, under the organisation's Enterprise plan (GitHub Code Security and Secret Protection).

## Before flipping visibility

- [x] **Legal review of the clean-room policy (#69).** A first review was received on 2026-12-22, and Gian considers the review done. Its engineering findings were implemented: no lakeFS releases at all, a wider and fail-closed wall, a verdict log and the wall lock (#231–#236, #244, #245). Its other recommendations were decided on #69.
- [x] **Package names (#25): both registries are ready.** On both, a name is claimed by the first upload; neither can reserve one. Claiming happens at v0.1.0 (see "First release").
  - [x] **PyPI: `ledge-rs-py`.** PyPI refuses `ledge-rs` as too similar to the existing `ledgers` (#248, ADR 0003). The pending trusted publisher (`guarapiche-labs/ledge-rs`, `release.yml`, environment `pypi`) and the GitHub environment `pypi` (tag rule `v*`, Gian as required reviewer) are set up. The first upload at v0.1.0 creates the project.
  - [x] **crates.io: `ledge-rs-core`, `-tables`, `-client`, `-ui`, `-cli`, `-server`.** The account email is verified (Gian, 2026-12-22), and all six names were free on 2026-12-22. The first publish at v0.1.0 claims them, with a short-lived token followed by trusted publishing ([releasing.md](releasing.md), one-time setup). Placeholder crates were rejected: crates.io's policy forbids name squatting, and #25 publishes nothing while private.
- [x] Code-of-conduct contact: @gfvioli on GitHub (CODE_OF_CONDUCT.md; Gian, 2026-12-22).
- [x] **Newcomer read-through** of README.md, docs/index.md, docs/quickstart.md, CONTRIBUTING.md and the package READMEs (2026-12-22). The README's CLI and server commands were run as written against the CLI and server binaries. Fixes are in the read-through PR; follow-ups are #249 (`ledge … | head` panics) and #250 (`--repo` help).
- [x] **Code scanning:** the one alert was dismissed as a false positive (Gian, 2026-12-22): *Cleartext logging of sensitive information* at `crates/ledge-rs-cli/src/main.rs:1230` flagged `trusted_keys`, a count of trusted **public** keys (a `usize`), not key material. No open alerts remain.
- [x] **Session logs.** Sessions 2–8 stay published: checked on 2026-12-22, they contain no secrets, personal data or clean-room incidents. From session 9 on, logs are kept privately and `docs/sessions/` is gitignored, because only the maintainer's own sessions were ever logged ([docs/sessions/README.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/sessions/README.md)). The issue and pull request history becomes public as it is.

## Right after

- [x] **The repository is public** (Gian, 2026-12-22).
- [x] **Private vulnerability reporting:** on (Gian, 2026-12-22; checked through the API). SECURITY.md links to it, and CLEAN_ROOM.md sends clean-room breach reports there. It's under *Settings →* sidebar section *Security and quality* *→ Advanced Security*. The row only appears on public repositories, and the feature is free there.
- [x] **Secret scanning** and **push protection:** already on (Secret Protection licence).
- [x] **Dependabot security updates:** already on (version updates are configured in `.github/dependabot.yml`).
- [x] **Code scanning:** `.github/workflows/codeql.yml` ran while private under the Code Security licence. Open alerts were reviewed before going public (above). Code scanning, secret scanning and push protection are free on public repositories, so check under *Organisation settings → Billing* whether the paid licences are still needed for other private repositories.
- [x] **Protection of `main`** comes from a repository ruleset; there is no classic branch protection. Checked on 2026-12-22:
  - [x] **Signed commits:** `required_signatures`.
  - [x] **A review:** the pull-request rule asks for 0 approvals, but code-owner review is on, and `.github/CODEOWNERS` assigns everything to @gfvioli. So every PR needs Gian's approval. Last-push approval and conversation resolution are on too.
  - [x] **CI checks:** the ruleset requires `Clean-room, DCO, licenses` and `Rust, object stores, Python` (workflow CI), and `CodeQL (rust)`, `CodeQL (python)` and `CodeQL (actions)` (Gian, 2026-12-22). They all run on every PR. `Build the docs site` and the Kubernetes jobs are deliberately not required: their workflows only run when certain paths change, so PRs that don't touch those paths could never merge. A new required check must likewise run on every PR.
- [x] **Docs site (#71, #229): live, privately.** Pages runs from *GitHub Actions* with private visibility, and every push to `main` deploys `dev/`; the last deploys succeeded on 2026-12-22. <https://guarapiche-labs.github.io/ledge-rs/> currently redirects to the private Pages domain, which asks for a GitHub sign-in. The `github-pages` environment allows `main` (branch) and `v*` (tag), so release tags deploy too.
- [x] **The docs site is public:** <https://guarapiche-labs.github.io/ledge-rs/> loads without a sign-in (checked 2026-12-22).
- [ ] **After v0.1.0:** check that the site's root redirects to `latest/` and that the version selector lists the versions.
- [ ] **GHCR packages are public too.** A package's visibility is separate from the repository's, so going public doesn't change it. Otherwise `docker pull` and the Helm chart's default image fail with "denied".
  - [x] **The image `ghcr.io/guarapiche-labs/ledge-rs`:** public (Gian, 2026-12-22). An anonymous pull of `:main` was checked to work on the same day. `k8s.yml` pushed it on every push to `main` until v0.1.0; since then it publishes `:main` nightly, and each release tag (#114).
  - [ ] **The chart `charts/ledge`:** set it public under *Organisation → Packages → `charts/ledge` → Package settings → Change visibility* after the first release tag pushes it. Check signed out with `helm show chart oci://ghcr.io/guarapiche-labs/charts/ledge`.
- [ ] **Expect a release PR.** `release-please` starts once the repository is public and opens the v0.1.0 release PR. Nothing is published until it's merged and the `v*` tag runs `release.yml`. Merge it only after the pre-release audit (#200).

## First release (v0.1.0)

Follow [releasing.md](releasing.md). This release is also what claims the package names: `ledge-rs-py` on PyPI, and the six `ledge-rs-*` crates on crates.io. PyPI's trusted publishing and the `pypi` environment are already set up. The crates have to exist before crates.io's trusted publishing can be configured, so the first crates.io publish uses a short-lived token. Before tagging, decide whether `release.yml`'s crates.io step or a manual publish goes first. Then optionally run the release dry run, then merge the release PR that release-please opens. Before merging, check that its `chore: refresh Cargo.lock and the OpenAPI version for the release` commit (if there is one) shows as **Verified**: it is made through `createCommitOnBranch` (#213), and `main` requires signed commits. CI doesn't start by itself on a PR opened with `GITHUB_TOKEN`; push an empty change or re-run it to get checks. Afterwards, check one artifact of each kind with [verifying-releases.md](verifying-releases.md), and remove `"release-as": "0.1.0"` from `release-please-config.json`.

## Announce

- [x] **Artifact Hub:** the chart repository `oci://ghcr.io/guarapiche-labs/charts/ledge` is registered (Gian, 2026-12-22; repository ID `0b42b3e7-9d28-457d-8e5f-f304c8521dd9`). Every release tag pushes the verified-publisher metadata ([`deploy/helm/artifacthub-repo.yml`](https://github.com/guarapiche-labs/ledge-rs/blob/main/deploy/helm/artifacthub-repo.yml), #255).
- [ ] **After v0.1.0:** the chart and the *Verified publisher* badge appear on Artifact Hub after its next processing run, once the chart package is public.
- [ ] Share with the first reviewers (Ion, Mack).
