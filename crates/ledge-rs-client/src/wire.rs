//! The JSON the server sends, read into core types.

use std::collections::BTreeMap;

use ledge_rs_core::{
    AheadBehind, Change, Commit, CommitId, Entry, Error, FsckProblem, FsckReport, GcReport,
    ProblemKind, Result, SignatureProblem, SignatureReport,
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

fn usize_field(v: &Value, k: &str) -> Result<usize> {
    v[k].as_u64()
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .ok_or_else(|| Error::Remote {
            status: 200,
            kind: "decode".into(),
            detail: format!("missing field {k}"),
        })
}

/// The answer of `compare/{spec}/counts`.
pub(crate) fn ahead_behind_from(v: &Value) -> Result<AheadBehind> {
    Ok(AheadBehind {
        ahead: usize_field(v, "ahead")?,
        behind: usize_field(v, "behind")?,
        capped: v["capped"].as_bool().ok_or_else(|| Error::Remote {
            status: 200,
            kind: "decode".into(),
            detail: "missing field capped".into(),
        })?,
        merge_base: match &v["merge_base"] {
            Value::Null => None,
            id => Some(parse(id.clone(), "merge_base")?),
        },
    })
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

    fn decode_detail(e: Error) -> String {
        match e {
            Error::Remote {
                status: 200,
                kind,
                detail,
            } if kind == "decode" => detail,
            other => panic!("expected a decode error, got {other:?}"),
        }
    }

    /// Malformed responses are decode errors, never panics (#348).
    #[test]
    fn missing_fields_are_decode_errors() {
        assert_eq!(count(&json!({"count": 3})).unwrap(), 3);
        assert_eq!(
            decode_detail(count(&json!({})).unwrap_err()),
            "missing field count"
        );
        assert_eq!(
            decode_detail(str_field(&json!({"a": 1}), "a").unwrap_err()),
            "missing field a"
        );
        let e = change_from(&json!({"left": null})).unwrap_err();
        assert!(decode_detail(e).starts_with("change: "));
        let c = change_from(&json!({"path": "p"})).unwrap();
        assert_eq!((c.path.as_str(), c.left, c.right), ("p", None, None));
        let e = parse::<Vec<u32>>(json!("x"), "list").unwrap_err();
        assert!(decode_detail(e).starts_with("list: "));
    }

    #[test]
    fn reports_read_their_counts_and_refuse_unknown_kinds() {
        let f = fsck_report(&json!({
            "refs": 2, "commits": 3, "nodes": 4, "staged_records": 1,
            "data_objects": 5, "data_verified": 5, "rescanned": true,
            "problems": [{"kind": "data-missing", "key": "data/x", "detail": "gone"}],
        }))
        .unwrap();
        assert_eq!((f.refs, f.commits, f.nodes, f.data_verified), (2, 3, 4, 5));
        assert!(f.rescanned && f.problems.len() == 1);
        assert_eq!(f.problems[0].key, "data/x");
        let e = fsck_report(&json!({"problems": [{"kind": "gremlins", "key": "k", "detail": ""}]}))
            .unwrap_err();
        assert_eq!(decode_detail(e), "unknown problem kind gremlins");
        let e = fsck_report(&json!({"problems": [{"kind": "data-missing"}]})).unwrap_err();
        assert_eq!(decode_detail(e), "missing field key");
        let empty = fsck_report(&json!({})).unwrap();
        assert!(empty.problems.is_empty() && empty.refs == 0 && !empty.rescanned);

        let id = "ab".repeat(32);
        let s = signature_report(&json!({
            "commits": 3, "signed": 2, "verified": 1, "trusted_keys": 1,
            "problems": [{"commit": id, "kind": "commit-unsigned", "detail": "after a signed one"}],
        }))
        .unwrap();
        assert_eq!(
            (s.commits, s.signed, s.verified, s.trusted_keys),
            (3, 2, 1, 1)
        );
        assert_eq!(s.problems[0].kind, "commit-unsigned");
        let e =
            signature_report(&json!({"problems": [{"commit": id, "kind": "odd", "detail": ""}]}))
                .unwrap_err();
        assert_eq!(decode_detail(e), "unknown signature problem odd");
        let bad_id = signature_report(
            &json!({"problems": [{"commit": "xyz", "kind": "signature-invalid", "detail": ""}]}),
        );
        assert!(matches!(bad_id, Err(Error::Invalid { .. })), "{bad_id:?}");

        let g =
            gc_report(&json!({"data_deleted": 4, "data_bytes_deleted": 4096, "dry_run": false}));
        assert_eq!(
            (g.data_deleted, g.data_bytes_deleted, g.dry_run),
            (4, 4096, false)
        );
        assert!(
            gc_report(&json!({})).dry_run,
            "a report without the flag is a dry run"
        );
    }
}
