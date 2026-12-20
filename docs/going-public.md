# Going public: checklist

The steps that need the owner (Gian) when the repository is made public, collected in one place. Automation that depends on visibility (release-please, publishing, CodeQL, attestations) checks `github.event.repository.private` and starts by itself.

## Before flipping visibility

- [ ] Legal review of the clean-room policy (#69).
- [ ] Reserve the package names: PyPI `ledge-rs`; crates.io `ledge-rs-core`, `-tables`, `-client`, `-ui`, `-cli`, `-server` (#25).
- [ ] Code-of-conduct contact: @gfvioli on GitHub, or a project email (CODE_OF_CONDUCT.md).
- [ ] Read through README.md, docs/quickstart.md and the per-package READMEs as a newcomer would.

## Right after (Settings → Code security)

- [ ] **Private vulnerability reporting:** on (SECURITY.md links to it).
- [ ] **Secret scanning** and **push protection:** on.
- [ ] **Dependabot alerts:** on (version updates are already configured in `.github/dependabot.yml`).
- [ ] **Code scanning:** `.github/workflows/codeql.yml` starts running; check the first results under *Security → Code scanning*.
- [ ] Branch protection on `main` still requires the CI checks, signed commits and a review.

## First release (v0.1.0)

Follow [releasing.md](releasing.md): set up crates.io and PyPI trusted publishing and the `pypi` environment, optionally run the release dry run, then merge the release PR that release-please opens. Afterwards, check one artifact of each kind with [verifying-releases.md](verifying-releases.md), and remove `"release-as": "0.1.0"` from `release-please-config.json`.

## Announce

- [ ] Artifact Hub: add the chart repository (`oci://ghcr.io/guarapiche-labs/charts/ledge`).
- [ ] Share with the first reviewers (Ion, Mack).
