# Going public: checklist

The steps that need the owner (Gian) when the repository is made public, collected in one place. Release automation (release-please, crates.io and PyPI publishing) checks `github.event.repository.private` and starts by itself. CodeQL, secret scanning, push protection and image attestations already run while private, under the organisation's Enterprise plan (GitHub Code Security and Secret Protection).

## Before flipping visibility

- [ ] Legal review of the clean-room policy (#69).
- [ ] Reserve the package names: PyPI `ledge-rs-py` (pending publisher added 2026-12-22; `ledge-rs` is refused as too similar to the existing `ledgers`); crates.io `ledge-rs-core`, `-tables`, `-client`, `-ui`, `-cli`, `-server` (#25).
- [x] Code-of-conduct contact: @gfvioli on GitHub (CODE_OF_CONDUCT.md; Gian, 2026-12-22).
- [ ] Read through README.md, docs/quickstart.md and the per-package READMEs as a newcomer would.

## Right after (Settings → Code security)

- [ ] **Private vulnerability reporting:** on (SECURITY.md links to it, and CLEAN_ROOM.md sends clean-room breach reports there; it only applies to public repositories).
- [x] **Secret scanning** and **push protection:** already on (Secret Protection licence).
- [x] **Dependabot security updates:** already on (version updates are configured in `.github/dependabot.yml`).
- [x] **Code scanning:** `.github/workflows/codeql.yml` runs while private (Code Security licence). Review open alerts under *Security → Code scanning* before going public.
- [ ] Branch protection on `main` still requires the CI checks, signed commits and a review.
- [ ] **Docs site (#71, #229):** Pages already runs privately (*Settings → Pages*: source *GitHub Actions*, visibility *Private*, set while private). Release tags deploy too, so *Settings → Environments → github-pages → Deployment branches and tags* must allow the tag pattern `v*` as well as `main`. When the repository turns public, Pages becomes public: check that <https://guarapiche-labs.github.io/ledge-rs/> redirects to `latest/` and that the version selector lists the versions.

## First release (v0.1.0)

Follow [releasing.md](releasing.md): set up crates.io and PyPI trusted publishing and the `pypi` environment, optionally run the release dry run, then merge the release PR that release-please opens. Before merging, check that its `chore: refresh Cargo.lock for the release` commit (if there is one) shows as **Verified**: it is made through `createCommitOnBranch` (#213), and `main` requires signed commits. CI doesn't start by itself on a PR opened with `GITHUB_TOKEN`; push an empty change or re-run it to get checks. Afterwards, check one artifact of each kind with [verifying-releases.md](verifying-releases.md), and remove `"release-as": "0.1.0"` from `release-please-config.json`.

## Announce

- [ ] Artifact Hub: add the chart repository (`oci://ghcr.io/guarapiche-labs/charts/ledge`).
- [ ] Share with the first reviewers (Ion, Mack).
