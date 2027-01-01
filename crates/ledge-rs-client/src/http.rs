//! Transport errors, `429` retries with `Retry-After`, and problem documents mapped back to core errors.

use std::time::Duration;

use ledge_rs_core::{Error, Result};
use reqwest::Response;
use serde_json::Value;

pub(crate) fn transport(e: &reqwest::Error) -> Error {
    Error::Remote {
        status: e.status().map_or(0, |s| s.as_u16()),
        kind: "transport".into(),
        detail: e.to_string(),
    }
}

/// Times a request refused with `429` is sent again (design 0014).
pub(crate) const RATE_LIMIT_RETRIES: u32 = 3;
/// Times a request refused with `503 concurrent-update` is sent again: the
/// server guarantees nothing changed (a busy branch, or a full merge queue;
/// design 0019).
pub(crate) const BUSY_RETRIES: u32 = 2;
/// The longest wait between those tries, whatever `Retry-After` says.
pub(crate) const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

/// How long to wait before retrying a `429`: its `Retry-After` seconds
/// (1 s if absent), capped at [`MAX_RETRY_WAIT`], plus up to 250 ms of
/// jitter so clients limited together don't retry together.
pub(crate) fn retry_after(resp: &Response, attempt: u32) -> Duration {
    let secs = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1);
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
        .wrapping_add(attempt.wrapping_mul(7_919))
        % 250;
    Duration::from_secs(secs).min(MAX_RETRY_WAIT) + Duration::from_millis(u64::from(jitter))
}

/// Whether a `503` is `concurrent-update` (the server ran nothing). Reading
/// the body consumes the response, so it is rebuilt from the same bytes for
/// a caller that gets it back.
pub(crate) async fn concurrent_update(resp: Response) -> Result<(Response, bool)> {
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.bytes().await.map_err(|e| transport(&e))?;
    let busy = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("title").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|t| t == "concurrent-update");
    let mut rebuilt = ::http::Response::new(body);
    *rebuilt.status_mut() = status;
    *rebuilt.headers_mut() = headers;
    Ok((Response::from(rebuilt), busy))
}

/// Map a problem+json response to the core error it came from.
///
/// The server's `detail` is usually the core error's message, which wraps
/// the error's value (`not found: ref x`). The value is taken back out
/// before rebuilding the error, so its message isn't wrapped twice (#80).
/// Details the server wrote itself pass through unchanged.
pub(crate) async fn problem(resp: Response) -> Error {
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let kind = body["title"].as_str().unwrap_or("").to_owned();
    let detail = body["detail"]
        .as_str()
        .unwrap_or(status.as_str())
        .to_owned();
    let inner = |prefix: &str, suffix: &str| -> String {
        detail
            .strip_prefix(prefix)
            .and_then(|d| d.strip_suffix(suffix))
            .unwrap_or(&detail)
            .to_owned()
    };
    match kind.as_str() {
        "not-found" | "object-not-found" => Error::NotFound(inner("not found: ", "")),
        "already-exists" => Error::AlreadyExists(inner("already exists: ", "")),
        "merge-conflict" => Error::Conflict(body["paths"].as_array().map_or_default(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })),
        "head-moved" => head_moved(&body, &detail).unwrap_or(Error::Remote {
            status: status.as_u16(),
            kind,
            detail,
        }),
        "dirty-branch" => {
            Error::DestinationDirty(inner("destination branch ", " has uncommitted changes"))
        }
        "no-changes" => Error::NoChanges(inner("no changes to commit on branch ", "")),
        "nothing-to-merge" => Error::NothingToMerge(inner("nothing to merge: ", "")),
        "branch-protected" => {
            Error::BranchProtected(inner("branch ", " is protected: it accepts only merges"))
        }
        "concurrent-update" => {
            Error::ConcurrentUpdate(inner("branch ", " was updated concurrently; retry"))
        }
        "invalid-argument" => invalid(&detail),
        "unauthenticated" => Error::Unauthenticated(inner("unauthenticated: ", "")),
        "forbidden" => Error::Forbidden(inner("forbidden: ", "")),
        "commit-collected" => match inner(
            "commit ",
            " was garbage-collected: some of its data was deleted",
        )
        .parse()
        {
            Ok(id) => Error::CommitCollected(id),
            Err(_) => Error::Remote {
                status: status.as_u16(),
                kind,
                detail,
            },
        },
        _ => Error::Remote {
            status: status.as_u16(),
            kind,
            detail,
        },
    }
}

/// A `head-moved` problem (design 0017) back into `Error::HeadMoved`: the
/// heads and paths from its fields, the branch from its detail.
fn head_moved(body: &Value, detail: &str) -> Option<Error> {
    let branch = detail
        .strip_prefix("branch ")?
        .split_once(" moved from ")?
        .0;
    Some(Error::HeadMoved {
        branch: branch.to_owned(),
        expected: body["expected"].as_str()?.parse().ok()?,
        head: body["head"].as_str()?.parse().ok()?,
        paths: body["paths"].as_array().map_or_default(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        }),
    })
}

/// `invalid <what>: "<value>"` (the core error's message) back into
/// `Error::Invalid`; any other detail becomes an invalid "argument".
pub(crate) fn invalid(detail: &str) -> Error {
    let parsed = detail.strip_prefix("invalid ").and_then(|rest| {
        let (what, value) = rest.split_once(": \"")?;
        // the value is Rust-debug-quoted; JSON string syntax covers the usual escapes
        let value = serde_json::from_str::<String>(&format!("\"{value}"))
            .ok()
            .or_else(|| value.strip_suffix('"').map(str::to_owned))?;
        Some((what.to_owned(), value))
    });
    match parsed {
        Some((what, value)) => Error::Invalid {
            what: what.into(),
            value,
        },
        None => Error::Invalid {
            what: "argument".into(),
            value: detail.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_round_trips_the_core_message() {
        for (what, value) in [
            ("path", "/abs"),
            ("path", "a: \"b\" \\ c"),
            ("branch name", "Bad Name"),
            ("scope (`*` or a repository-name glob: [a-z0-9-*?])", "x y"),
            ("path", "tab\there, é"),
        ] {
            let core = Error::Invalid {
                what: what.into(),
                value: value.into(),
            };
            let back = invalid(&core.to_string());
            assert_eq!(back.to_string(), core.to_string(), "{what} {value:?}");
            assert!(
                matches!(&back, Error::Invalid { what: w, value: v } if w == what && v == value),
                "{back:?}"
            );
        }
        // a detail the server wrote itself
        assert_eq!(
            invalid("bad request body").to_string(),
            "invalid argument: \"bad request body\""
        );
    }
}
