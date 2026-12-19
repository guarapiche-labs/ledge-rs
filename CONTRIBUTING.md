# Contributing to ledge-rs

Thanks for your interest. There are two rules that make ledge-rs what it is. Please read both before you start.

## 1. The clean-room wall

ledge-rs is written without ever looking at lakeFS source code. Read [CLEAN_ROOM.md](CLEAN_ROOM.md). Every pull request includes this attestation, which is in the pull request template:

> I have not read lakeFS source code (any version) while working on this change, and no lakeFS source was given to any AI tool used for it.

AI-assisted contributions are welcome. The same rules apply to the tools you use. If you use an agent harness without a clean-room adapter, you are responsible for keeping lakeFS source out of its context.

## 2. Developer Certificate of Origin

ledge-rs uses the [Developer Certificate of Origin 1.1](https://developercertificate.org/) instead of a CLA. You keep your copyright. By signing off, you certify that you wrote the change, or otherwise have the right to submit it, under the project's licenses.

Sign off every commit:

```sh
git commit -s -m "feat(core): add three-way merge"
# adds: Signed-off-by: Your Name <you@example.com>
```

CI rejects pull requests with commits that are not signed off (the only exception is Dependabot's dependency-update PRs, which can't sign off). `./scripts/install-hooks.sh` installs a local hook that catches this before you push.

## Licensing of contributions

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in ledge-rs, as defined in the Apache-2.0 license, is dual-licensed under MIT OR Apache-2.0, without any additional terms or conditions.

ledge-rs will never be relicensed under a source-available or non-open-source license. Because there is no CLA, a relicense would need the agreement of every contributor.

## Workflow

0. Work is tracked in [GitHub Issues](https://github.com/guarapiche-labs/ledge-rs/issues) (labels `P1`–`P3`, `size: …`, `area: …`; milestones for the roadmap). **Assign yourself to an issue before you start**, so nobody duplicates work. Unassigned issues are free to take; issues labelled `decision` need a maintainer's answer first. New ideas go in a new issue. Reference the issue in your PR (`Closes #n`).
1. For non-trivial behavior, write or update a design note in `docs/design/` first, citing public sources.
2. Run `./scripts/install-hooks.sh` once.
3. Before opening a pull request, run the checks listed in [AGENTS.md](AGENTS.md#working-agreements). CI runs the same checks.
