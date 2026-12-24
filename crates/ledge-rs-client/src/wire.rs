//! The JSON the server sends, read into core types.

use std::collections::BTreeMap;

use ledge_rs_core::{
    Change, Commit, CommitId, Entry, Error, FsckProblem, FsckReport, GcReport, ProblemKind, Result,
    SignatureProblem, SignatureReport,
};
use serde_json::Value;

pub(crate) fn parse<T: serde::de::DeserializeOwned>(v: Value, what: &str) -> Result<T> {
    serde_json::from_value(v).map_err(|e| Error::Remote {
        status: 200,
        kind: "decode".into(),
        detail: format!("{what}: {e}"),
    })
}

/// The `count` of a copy, move or recursive delete.
pub(crate) fn count(v: &Value) -> Result<usize> {
    let n = v["count"].as_u64().ok_or_else(|| Error::Remote {
        status: 200,
        kind: "decode".into(),
        detail: "missing field count".into(),
    })?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

pub(crate) fn str_field(v: &Value, k: &str) -> Result<String> {
    v[k].as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Remote {
            status: 200,
            kind: "decode".into(),
            detail: format!("missing field {k}"),
        })
}

pub(crate) const fn default_commit_format() -> u32 {
    1
}

#[derive(serde::Deserialize)]
pub(crate) struct WireCommit {
    id: CommitId,
    #[serde(default = "default_commit_format")]
    format: u32,
    parents: Vec<CommitId>,
    tree: ledge_rs_core::TreeId,
    generation: u64,
    message: String,
    committer: String,
    #[serde(default)]
    author: Option<String>,
    time_ms: i64,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    #[serde(default)]
    signature: Option<ledge_rs_core::CommitSignature>,
}

pub(crate) fn commit_from(v: &Value) -> Result<(CommitId, Commit)> {
    let w: WireCommit = parse(v.clone(), "commit")?;
    let author = w.author.filter(|a| a != &w.committer);
    Ok((
        w.id,
        Commit {
            format: w.format,
            parents: w.parents,
            tree: w.tree,
            generation: w.generation,
            message: w.message,
            committer: w.committer,
            author,
            time_ms: w.time_ms,
            metadata: w.metadata,
            signature: w.signature,
        },
    ))
}

#[derive(serde::Deserialize)]
pub(crate) struct WireChange {
    path: String,
    #[serde(default)]
    left: Option<Entry>,
    #[serde(default)]
    right: Option<Entry>,
}

pub(crate) fn change_from(v: &Value) -> Result<Change> {
    let w: WireChange = parse(v.clone(), "change")?;
    Ok(Change {
        path: w.path,
        left: w.left,
        right: w.right,
    })
}

/// An `fsck` response.
pub(crate) fn fsck_report(v: &Value) -> Result<FsckReport> {
    let n = |k: &str| usize::try_from(v[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
    let problems = v["problems"]
        .as_array()
        .map_or_else(Vec::new, Clone::clone)
        .iter()
        .map(|p| {
            let kind = str_field(p, "kind")?;
            Ok(FsckProblem {
                kind: ProblemKind::parse(&kind).ok_or_else(|| Error::Remote {
                    status: 200,
                    kind: "decode".into(),
                    detail: format!("unknown problem kind {kind}"),
                })?,
                key: str_field(p, "key")?,
                detail: str_field(p, "detail")?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(FsckReport {
        refs: n("refs"),
        commits: n("commits"),
        nodes: n("nodes"),
        staged_records: n("staged_records"),
        data_objects: n("data_objects"),
        data_verified: n("data_verified"),
        problems,
        rescanned: v["rescanned"].as_bool().unwrap_or(false),
    })
}

/// A `verify` response.
pub(crate) fn signature_report(v: &Value) -> Result<SignatureReport> {
    let n = |k: &str| usize::try_from(v[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
    let problems = v["problems"]
        .as_array()
        .map_or_else(Vec::new, Clone::clone)
        .iter()
        .map(|p| {
            let kind = match str_field(p, "kind")?.as_str() {
                "signature-invalid" => "signature-invalid",
                "commit-unsigned" => "commit-unsigned",
                other => {
                    return Err(Error::Remote {
                        status: 200,
                        kind: "decode".into(),
                        detail: format!("unknown signature problem {other}"),
                    });
                }
            };
            Ok(SignatureProblem {
                commit: str_field(p, "commit")?.parse()?,
                kind,
                detail: str_field(p, "detail")?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(SignatureReport {
        commits: n("commits"),
        signed: n("signed"),
        verified: n("verified"),
        trusted_keys: n("trusted_keys"),
        problems,
    })
}

/// A `gc` response.
pub(crate) fn gc_report(v: &Value) -> GcReport {
    let n = |k: &str| usize::try_from(v[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
    GcReport {
        roots: n("roots"),
        commits: n("commits"),
        leaves_scanned: n("leaves_scanned"),
        live_data: n("live_data"),
        data_deleted: n("data_deleted"),
        data_bytes_deleted: v["data_bytes_deleted"].as_u64().unwrap_or(0),
        data_kept_young: n("data_kept_young"),
        tokens_deleted: n("tokens_deleted"),
        records_deleted: n("records_deleted"),
        rescans: n("rescans"),
        commits_retired: n("commits_retired"),
        dry_run: v["dry_run"].as_bool().unwrap_or(true),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn commit_from_requires_typed_fields_and_normalizes_same_author() {
        let id = "11".repeat(32);
        let tree = "22".repeat(32);
        let ok = json!({
            "id": id,
            "parents": [],
            "tree": tree,
            "generation": 3,
            "message": "m",
            "committer": "ci",
            "author": "ci",
            "time_ms": 123,
            "metadata": {},
            "signature": null,
        });
        let (_, c) = commit_from(&ok).unwrap();
        assert_eq!(c.format, 1);
        assert_eq!(c.generation, 3);
        assert_eq!(c.time_ms, 123);
        assert_eq!(c.author, None);

        let mut missing_gen = ok.clone();
        missing_gen.as_object_mut().unwrap().remove("generation");
        assert!(commit_from(&missing_gen).is_err());

        let mut missing_time = ok;
        missing_time.as_object_mut().unwrap().remove("time_ms");
        assert!(commit_from(&missing_time).is_err());
    }
}
