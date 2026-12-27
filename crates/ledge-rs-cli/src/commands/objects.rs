//! `ledge put`, `cat`, `stat`, `ls`, `rm`, `cp` and `mv`: files on a branch.

use bytes::Bytes;
use futures::TryStreamExt as _;
use ledge_rs_core::{CopyOptions, Error, ObjectOptions, Repo};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::Failure;
use crate::cli::Cmd;
use crate::output::{report_count, stdout_failed};

/// Run one of this group's commands.
pub(crate) async fn run(cmd: Cmd, r: &dyn Repo, json_out: bool) -> Result<(), Failure> {
    match cmd {
        Cmd::Put {
            branch,
            source,
            path,
            content_type,
            metadata,
        } => put(r, json_out, &branch, &source, &path, content_type, metadata).await?,
        Cmd::Cat { reference, path } => {
            let (_, mut stream) = r
                .read_stream(&reference, &path)
                .await?
                .ok_or_else(|| Error::NotFound(format!("{reference}:{path}")))?;
            let mut out = tokio::io::stdout();
            while let Some(chunk) = futures::TryStreamExt::try_next(&mut stream).await? {
                if let Err(e) = out.write_all(&chunk).await {
                    stdout_failed(&e);
                }
            }
            if let Err(e) = out.flush().await {
                stdout_failed(&e);
            }
        }
        Cmd::Stat { reference, path } => {
            let e = r
                .stat(&reference, &path)
                .await?
                .ok_or_else(|| Error::NotFound(format!("{reference}:{path}")))?;
            outln!(
                "{}",
                serde_json::to_string_pretty(&json!({"path": path, "entry": e}))
                    .expect("serializable")
            );
        }
        Cmd::Ls {
            reference,
            prefix,
            recursive: true,
        } => {
            if json_out {
                let entries = r.list(&reference, &prefix).await?;
                let v: Vec<_> = entries
                    .iter()
                    .map(|(p, e)| json!({"path": p, "type": "file", "size": e.size}))
                    .collect();
                outln!("{}", serde_json::Value::Array(v));
            } else {
                let mut entries = ledge_rs_core::list_stream(r, &reference, &prefix);
                while let Some((p, e)) = entries.try_next().await? {
                    outln!("{:>12}  {p}", e.size);
                }
            }
        }
        Cmd::Ls {
            reference, prefix, ..
        } => list_dir(r, json_out, &reference, &prefix).await?,
        Cmd::Rm {
            branch,
            path,
            recursive: false,
        } => r.delete(&branch, &path).await?,
        Cmd::Rm { branch, path, .. } => {
            let n = r.delete_prefix(&branch, &path).await?;
            report_count(json_out, "Deleted", n);
        }
        Cmd::Cp {
            branch,
            src,
            dst,
            recursive,
            from_ref,
        } => {
            let opts = CopyOptions {
                source_ref: from_ref,
                recursive,
            };
            let n = r.copy(&branch, &src, &dst, &opts).await?;
            report_count(json_out, "Copied", n);
        }
        Cmd::Mv {
            branch,
            src,
            dst,
            recursive,
        } => {
            let n = r.rename(&branch, &src, &dst, recursive).await?;
            report_count(json_out, "Moved", n);
        }
        _ => unreachable!("not a objects command"),
    }
    Ok(())
}

/// Read `r` as a stream of chunks (constant memory, for `ledge put`).
fn reader_stream<R>(r: R) -> ledge_rs_core::UploadStream
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use futures::StreamExt as _;
    const CHUNK: usize = 1 << 20;
    futures::stream::try_unfold(r, |mut r| async move {
        let mut buf = vec![0u8; CHUNK];
        let n = r.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((Bytes::from(buf), r)))
    })
    .boxed()
}

/// `ledge ls` without `-r`: one directory, its files and sub-directories.
async fn list_dir(
    r: &dyn Repo,
    json_out: bool,
    reference: &str,
    prefix: &str,
) -> Result<(), Failure> {
    let mut items: Vec<(String, Option<u64>)> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = r
            .list_dir(reference, prefix, after.as_deref(), 1000)
            .await?;
        items.extend(page.entries.into_iter().map(|(p, e)| (p, Some(e.size))));
        items.extend(page.prefixes.into_iter().map(|d| (d, None)));
        match page.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    items.sort();
    if json_out {
        let v: Vec<_> = items
            .iter()
            .map(|(p, size)| match size {
                Some(n) => json!({"path": p, "type": "file", "size": n}),
                None => json!({"path": p, "type": "dir"}),
            })
            .collect();
        outln!("{}", serde_json::Value::Array(v));
    } else {
        for (p, size) in items {
            match size {
                Some(n) => outln!("{n:>12}  {p}"),
                None => outln!("{:>12}  {p}", "dir"),
            }
        }
    }
    Ok(())
}

/// `ledge put`: a file (or stdin, `-`), streamed.
async fn put(
    r: &dyn Repo,
    json_out: bool,
    branch: &str,
    source: &std::path::Path,
    path: &str,
    content_type: Option<String>,
    metadata: Vec<(String, String)>,
) -> Result<(), Failure> {
    let body = if source.as_os_str() == "-" {
        reader_stream(tokio::io::stdin())
    } else {
        reader_stream(tokio::fs::File::open(source).await?)
    };
    let o = ObjectOptions {
        content_type,
        metadata: metadata.into_iter().collect(),
    };
    let e = r.put_stream(branch, path, body, &o).await?;
    if json_out {
        outln!(
            "{}",
            json!({"path": path, "size": e.size, "checksum": e.checksum})
        );
    }
    Ok(())
}
