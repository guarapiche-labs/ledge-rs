# Verifying releases

Every artifact of a ledge-rs release can be traced to the commit and workflow run that built it (#65). Released versions are listed on the [releases page](https://github.com/guarapiche-labs/ledge-rs/releases).

## Container image

`ghcr.io/guarapiche-labs/ledge-rs:X.Y.Z` is multi-arch (amd64 and arm64), built by `.github/workflows/k8s.yml` from the tagged commit. Deploy it **by digest**, so the image can't change under you:

```sh
docker buildx imagetools inspect ghcr.io/guarapiche-labs/ledge-rs:0.1.0 --format '{{ .Manifest.Digest }}'
```

**GitHub attestation (SLSA build provenance).** This answers: was this image built by this repository's workflow, from which commit?

```sh
gh attestation verify oci://ghcr.io/guarapiche-labs/ledge-rs:0.1.0 --owner guarapiche-labs
```

The command checks the Sigstore-signed statement that `.github/workflows/k8s.yml` in `guarapiche-labs/ledge-rs` produced exactly this digest. Add `--format json` to see the commit and workflow run.

**BuildKit provenance and SBOM**, attached to the image itself:

```sh
# how it was built: source commit, Dockerfile, build arguments, base images (SLSA v1)
docker buildx imagetools inspect ghcr.io/guarapiche-labs/ledge-rs:0.1.0 --format '{{ json (index .Provenance "linux/amd64").SLSA }}'
# what is inside: every Rust crate and system package (SPDX), per platform
docker buildx imagetools inspect ghcr.io/guarapiche-labs/ledge-rs:0.1.0 --format '{{ json (index .SBOM "linux/amd64").SPDX }}'
```

Feed the SBOM to your scanner (for example `grype sbom:…` or `trivy sbom …`).

## Helm chart

`oci://ghcr.io/guarapiche-labs/charts/ledge`, version = release version, pushed by the same workflow run as the image. `helm pull --version X.Y.Z` and compare `appVersion` with the image tag you deploy. `values.schema.json` inside the chart rejects misspelled or invalid values at install time.

## Python wheels (PyPI)

`ledge-rs` is uploaded by `.github/workflows/release.yml` through PyPI **trusted publishing**. PyPI shows the publishing workflow on each file's page, and stores a signed attestation (PEP 740) per file:

Download the files with `pip download ledge-rs==0.1.0 --no-deps`, then check them with the [`pypi-attestations`](https://pypi.org/project/pypi-attestations/) tool against the repository `https://github.com/guarapiche-labs/ledge-rs`.

## Rust crates (crates.io)

The crates are published by `.github/workflows/release.yml` through crates.io trusted publishing; each version page names the workflow that published it. Cargo checks every download against the checksum in the crates.io index, and `Cargo.lock` pins those checksums for your build.

## The data itself

Artifacts are one half; the history in your bucket is the other. With commit signing on (ADR 0009), `ledge verify <ref>` (or `GET /api/v1/repos/{repo}/refs/{ref}/verify`) checks every commit's Ed25519 signature against keys kept outside storage, and `ledge fsck` re-hashes trees and data. See [deploying.md](deploying.md#signed-commits).
