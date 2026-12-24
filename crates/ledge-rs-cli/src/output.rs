//! Printing: command output (`outln!`, which ends quietly on a closed pipe),
//! changes, counts and row diffs.

use ledge_rs_core::Change;
#[cfg(feature = "tables")]
use ledge_rs_core::Repo;
use serde_json::json;

#[cfg(feature = "tables")]
use crate::Failure;

/// `println!` for command output. If stdout is a closed pipe (`ledge log |
/// head -1`), `ledge` stops quietly with status 0, as `git` does, instead of
/// panicking like `println!` (#249).
macro_rules! outln {
    () => {
        $crate::output::write_out(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::output::write_out(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// Write to stdout; see [`outln!`].
pub(crate) fn write_out(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if let Err(e) = std::io::stdout().lock().write_fmt(args) {
        stdout_failed(&e);
    }
}

/// Stdout can't be written: a closed pipe ends `ledge` quietly (status 0);
/// anything else is an error (status 1).
pub(crate) fn stdout_failed(e: &std::io::Error) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    eprintln!("ledge: writing to stdout: {e}");
    std::process::exit(1);
}

pub(crate) fn kind(c: &Change) -> &'static str {
    match (&c.left, &c.right) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        _ => "changed",
    }
}

pub(crate) fn report_count(json_out: bool, verb: &str, n: usize) {
    if json_out {
        outln!("{}", json!({"count": n}));
    } else {
        let s = if n == 1 { "" } else { "s" };
        outln!("{verb} {n} path{s} (uncommitted)");
    }
}

pub(crate) fn print_changes(json_out: bool, changes: &[Change]) {
    if json_out {
        let v: Vec<_> = changes
            .iter()
            .map(|c| json!({"path": c.path, "change": kind(c)}))
            .collect();
        outln!("{}", serde_json::Value::Array(v));
    } else {
        for c in changes {
            let mark = match kind(c) {
                "added" => 'A',
                "removed" => 'D',
                _ => 'M',
            };
            outln!("{mark}\t{}", c.path);
        }
    }
}

/// `true` if `spec` names `path`: the path itself or a directory above it.
pub(crate) fn matches_path(spec: &str, path: &str) -> bool {
    let dir = spec.trim_end_matches('/');
    dir.is_empty() || path == spec || path.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// `diff --rows`: each changed file, and for tables its removed (`-`) and
/// added (`+`) rows. Files that can't be compared as tables say why.
#[cfg(feature = "tables")]
pub(crate) async fn print_row_diffs(
    json_out: bool,
    r: &dyn Repo,
    left: &str,
    right: &str,
    changes: &[Change],
) -> Result<(), Failure> {
    let mut out = Vec::new();
    for c in changes {
        let mark = match kind(c) {
            "added" => 'A',
            "removed" => 'D',
            _ => 'M',
        };
        let d = ledge_rs_tables::diff_rows(r, left, right, &c.path).await;
        if json_out {
            out.push(match d {
                Ok(d) => json!({
                    "path": c.path,
                    "change": kind(c),
                    "columns": d.schema.fields().iter().map(|f| f.name()).collect::<Vec<_>>(),
                    "removed": ledge_rs_tables::json_rows(&d.removed).map_err(|e| e.to_string())?,
                    "added": ledge_rs_tables::json_rows(&d.added).map_err(|e| e.to_string())?,
                }),
                Err(e) => json!({"path": c.path, "change": kind(c), "error": e.to_string()}),
            });
            continue;
        }
        match d {
            Ok(d) => {
                outln!(
                    "{mark}\t{}\t-{} +{} rows",
                    c.path,
                    d.removed.num_rows(),
                    d.added.num_rows()
                );
                let header: Vec<&str> = d
                    .schema
                    .fields()
                    .iter()
                    .map(|f| f.name().as_str())
                    .collect();
                outln!("\t±\t{}", header.join("\t"));
                for (sign, batch) in [('-', &d.removed), ('+', &d.added)] {
                    let rows = ledge_rs_tables::display_rows(batch, usize::MAX)
                        .map_err(|e| e.to_string())?;
                    for row in rows {
                        let cells: Vec<&str> =
                            row.iter().map(|v| v.as_deref().unwrap_or("")).collect();
                        outln!("\t{sign}\t{}", cells.join("\t"));
                    }
                }
            }
            Err(ledge_rs_tables::Error::NotTabular(_)) => outln!("{mark}\t{}", c.path),
            Err(e) => outln!("{mark}\t{}\t(no row diff: {e})", c.path),
        }
    }
    if json_out {
        outln!("{}", serde_json::Value::Array(out));
    }
    Ok(())
}
