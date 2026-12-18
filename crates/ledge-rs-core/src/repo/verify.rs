//! Verifying commit signatures over a history (ADR 0009).

use std::collections::HashMap;

use super::Repository;
use crate::error::Result;
use crate::id::CommitId;
use crate::model::Commit;
use crate::signing::{TrustedKeys, Verification};

/// One finding of [`Repository::verify_signatures`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureProblem {
    /// The commit.
    pub commit: CommitId,
    /// `signature-invalid` (doesn't verify with a trusted key) or
    /// `commit-unsigned` (unsigned, but descends from a signed commit).
    pub kind: &'static str,
    /// Why.
    pub detail: String,
}

/// The result of [`Repository::verify_signatures`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureReport {
    /// Commits in the history.
    pub commits: usize,
    /// Of those, signed.
    pub signed: usize,
    /// Of those, verified against a trusted key.
    pub verified: usize,
    /// Trusted keys used.
    pub trusted_keys: usize,
    /// Problems, oldest first.
    pub problems: Vec<SignatureProblem>,
}

impl SignatureReport {
    /// `true` if nothing is wrong.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.problems.is_empty()
    }
}

impl Repository {
    /// The keys this handle trusts: the configured ones plus its own
    /// signing key's public half.
    #[must_use]
    pub fn trusted_keys(&self) -> TrustedKeys {
        let opts = &self.inner.opts;
        let mut keys = opts.trusted.as_deref().cloned().unwrap_or_default();
        if let Some(k) = &opts.signer {
            keys.insert(k.public());
        }
        keys
    }

    /// Check every commit reachable from `reference` (ADR 0009):
    /// - a signed commit must verify with a trusted key (`signature-invalid`;
    ///   skipped when no key is trusted);
    /// - an unsigned commit must not descend from a signed one
    ///   (`commit-unsigned`), which needs no keys at all.
    pub async fn verify_signatures(&self, reference: &str) -> Result<SignatureReport> {
        let keys = self.trusted_keys();
        let mut commits: HashMap<CommitId, Commit> = HashMap::new();
        let mut stack = vec![self.resolve(reference).await?];
        while let Some(id) = stack.pop() {
            if commits.contains_key(&id) {
                continue;
            }
            let c = self.commit_info(id).await?;
            stack.extend(c.parents.iter().copied());
            commits.insert(id, c);
        }
        // Parents first: generation is 1 + the parents' maximum.
        let mut order: Vec<(&CommitId, &Commit)> = commits.iter().collect();
        order.sort_by_key(|(id, c)| (c.generation, **id));

        let mut report = SignatureReport {
            commits: commits.len(),
            trusted_keys: keys.keys().count(),
            ..SignatureReport::default()
        };
        // commit -> it, or an ancestor, is signed
        let mut signed_below: HashMap<CommitId, bool> = HashMap::new();
        for (id, c) in order {
            let ancestor_signed = c
                .parents
                .iter()
                .any(|p| signed_below.get(p).copied().unwrap_or(false));
            let signed = c.signature.is_some();
            if signed {
                report.signed += 1;
                if !keys.is_empty() {
                    match keys.verify(c) {
                        Verification::Valid(_) => report.verified += 1,
                        Verification::Invalid(why) => report.problems.push(SignatureProblem {
                            commit: *id,
                            kind: "signature-invalid",
                            detail: why,
                        }),
                        Verification::Unsigned => unreachable!("signed"),
                    }
                }
            } else if ancestor_signed {
                report.problems.push(SignatureProblem {
                    commit: *id,
                    kind: "commit-unsigned",
                    detail: "unsigned, but descends from a signed commit".into(),
                });
            }
            signed_below.insert(*id, signed || ancestor_signed);
        }
        Ok(report)
    }
}
