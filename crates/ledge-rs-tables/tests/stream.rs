//! Streaming reads (#300): every format round-trips in batches, columns in
//! the order asked for, and Parquet fetches only the columns it reads.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use futures::TryStreamExt;
use ledge_rs_core::{Repo, RepoOptions, Repository, TreeConfig};
use ledge_rs_tables::arrow::array::{Int64Array, RecordBatch, StringArray};
use ledge_rs_tables::arrow::compute::concat_batches;
use ledge_rs_tables::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use ledge_rs_tables::stream::{BATCH_ROWS, TableStream, open, open_with_limit};
use ledge_rs_tables::write::{WriteOptions, write_all};
use ledge_rs_tables::{Error, Format};
use object_store::memory::InMemory;

fn table(n: i64) -> (SchemaRef, RecordBatch) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, true),
        Field::new("name", DataType::Utf8, true),
        Field::new("score", DataType::Int64, true),
    ]));
    let b = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from_iter_values(0..n)),
            Arc::new(StringArray::from_iter_values(
                (0..n).map(|i| format!("n{i}")),
            )),
            Arc::new(Int64Array::from_iter_values((0..n).map(|i| i * 10))),
        ],
    )
    .unwrap();
    (schema, b)
}

async fn repo_with(path: &str, bytes: Vec<u8>) -> (Arc<dyn Repo>, String) {
    let r = Repository::create(
        Arc::new(InMemory::new()),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", path, Bytes::from(bytes)).await.unwrap();
    let c = r.commit("main", "t", BTreeMap::new()).await.unwrap();
    (Arc::new(r), c.to_string())
}

async fn collect(t: TableStream) -> RecordBatch {
    let schema = t.schema.clone();
    let batches: Vec<RecordBatch> = t.batches.try_collect().await.unwrap();
    assert!(batches.iter().all(|b| b.num_rows() <= BATCH_ROWS));
    concat_batches(&schema, &batches).unwrap()
}

#[tokio::test]
async fn every_format_round_trips_in_batches() {
    let (schema, b) = table(20_000);
    for (path, format) in [
        ("t.parquet", Format::Parquet),
        ("t.csv", Format::Csv),
        ("t.tsv", Format::Tsv),
        ("t.jsonl", Format::Json),
    ] {
        let (bytes, _) = write_all(
            format,
            &schema,
            std::slice::from_ref(&b),
            &WriteOptions::default(),
        )
        .unwrap();
        let (repo, commit) = repo_with(path, bytes).await;
        let t = open(repo, &commit, path, format, None).await.unwrap();
        assert_eq!(collect(t).await, b, "{path}");
    }
}

#[tokio::test]
async fn columns_are_read_in_the_order_asked_for() {
    let (schema, b) = table(100);
    let want = vec!["score".to_owned(), "id".to_owned()];
    let expected = b.project(&[2, 0]).unwrap();
    for (path, format) in [
        ("t.parquet", Format::Parquet),
        ("t.csv", Format::Csv),
        ("t.jsonl", Format::Json),
    ] {
        let (bytes, _) = write_all(
            format,
            &schema,
            std::slice::from_ref(&b),
            &WriteOptions::default(),
        )
        .unwrap();
        let (repo, commit) = repo_with(path, bytes).await;
        let t = open(repo.clone(), &commit, path, format, Some(&want))
            .await
            .unwrap();
        assert_eq!(collect(t).await, expected, "{path}");
        let err = open(repo, &commit, path, format, Some(&["nope".to_owned()]))
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::NoSuchColumn { ref column, .. } if column == "nope"),
            "{err}"
        );
    }
}

#[tokio::test]
async fn parquet_fetches_only_the_columns_asked_for() {
    // A small column next to a large one: reading only the small one
    // must not download the large one.
    let rows = 20_000;
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("blob", DataType::Utf8, false),
    ]));
    let blob: String = "x".repeat(200);
    let b = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from_iter_values(0..rows)),
            Arc::new(StringArray::from_iter_values(
                (0..rows).map(|i| format!("{i}{blob}")),
            )),
        ],
    )
    .unwrap();
    let opts = WriteOptions {
        compression: ledge_rs_tables::write::Compression::None,
        ..WriteOptions::default()
    };
    let (bytes, _) = write_all(Format::Parquet, &schema, std::slice::from_ref(&b), &opts).unwrap();
    let size = bytes.len() as u64;
    let store = ledge_rs_core::Store::new(Arc::new(InMemory::new()), "");
    let r = Repository::create_on(
        store.clone(),
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "t.parquet", Bytes::from(bytes))
        .await
        .unwrap();
    let commit = r.commit("main", "t", BTreeMap::new()).await.unwrap();
    let repo: Arc<dyn Repo> = Arc::new(r);
    let before = store.stats().bytes_read;
    let table = open(
        repo,
        &commit.to_string(),
        "t.parquet",
        Format::Parquet,
        Some(&["id".to_owned()]),
    )
    .await
    .unwrap();
    assert_eq!(collect(table).await, b.project(&[0]).unwrap());
    let read = store.stats().bytes_read - before;
    assert!(
        read < size / 4,
        "read {read} of {size} bytes for a column that is a few % of the file"
    );
}

#[tokio::test]
async fn a_missing_file_is_not_found() {
    let (repo, commit) = repo_with("x.csv", b"a\n1\n".to_vec()).await;
    for (path, format) in [("y.parquet", Format::Parquet), ("y.csv", Format::Csv)] {
        let err = open(repo.clone(), &commit, path, format, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Core(ledge_rs_core::Error::NotFound(_))),
            "{err}"
        );
    }
}

#[tokio::test]
async fn a_last_line_without_newline_is_read() {
    let (repo, commit) = repo_with("x.csv", b"a,b\n1,x\n2,y".to_vec()).await;
    let t = open(repo, &commit, "x.csv", Format::Csv, None)
        .await
        .unwrap();
    assert_eq!(collect(t).await.num_rows(), 2);
}

#[tokio::test]
async fn open_with_limit_parquet_skips_later_row_groups() {
    let rows = 10_000;
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("blob", DataType::Utf8, false),
    ]));
    let blob: String = "x".repeat(200);
    let b = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from_iter_values(0..rows)),
            Arc::new(StringArray::from_iter_values(
                (0..rows).map(|i| format!("{i}{blob}")),
            )),
        ],
    )
    .unwrap();
    let opts = WriteOptions {
        compression: ledge_rs_tables::write::Compression::None,
        row_group_size: Some(1_000),
        ..WriteOptions::default()
    };
    let (bytes, _) = write_all(Format::Parquet, &schema, std::slice::from_ref(&b), &opts).unwrap();
    let size = bytes.len() as u64;
    let store = ledge_rs_core::Store::new(Arc::new(InMemory::new()), "");
    let r = Repository::create_on(
        store.clone(),
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r.put("main", "t.parquet", Bytes::from(bytes))
        .await
        .unwrap();
    let commit = r.commit("main", "t", BTreeMap::new()).await.unwrap();
    let repo: Arc<dyn Repo> = Arc::new(r);

    // limit = 0: schema only, zero row-group bytes read (only footer).
    let before = store.stats().bytes_read;
    let t0 = open_with_limit(
        repo.clone(),
        &commit.to_string(),
        "t.parquet",
        Format::Parquet,
        None,
        Some(0),
    )
    .await
    .unwrap();
    assert_eq!(t0.schema, schema);
    let batches0: Vec<RecordBatch> = t0.batches.try_collect().await.unwrap();
    assert_eq!(batches0, []);
    let read0 = store.stats().bytes_read - before;
    assert!(
        read0 < size / 10,
        "read {read0} of {size} bytes for limit=0"
    );

    // limit = 5: stops in the first row group.
    let before = store.stats().bytes_read;
    let t5 = open_with_limit(
        repo.clone(),
        &commit.to_string(),
        "t.parquet",
        Format::Parquet,
        None,
        Some(5),
    )
    .await
    .unwrap();
    assert_eq!(collect(t5).await, b.slice(0, 5));
    let read5 = store.stats().bytes_read - before;
    assert!(read5 < size / 4, "read {read5} of {size} bytes for limit=5");

    // limit > row count: returns all rows.
    let tall = open_with_limit(
        repo,
        &commit.to_string(),
        "t.parquet",
        Format::Parquet,
        None,
        Some(50_000),
    )
    .await
    .unwrap();
    assert_eq!(collect(tall).await.num_rows(), 10_000);
}

#[tokio::test]
async fn open_with_limit_csv() {
    let (schema, b) = table(100);
    let (bytes, _) = write_all(
        Format::Csv,
        &schema,
        std::slice::from_ref(&b),
        &WriteOptions::default(),
    )
    .unwrap();
    let (repo, commit) = repo_with("t.csv", bytes).await;

    let t0 = open_with_limit(repo.clone(), &commit, "t.csv", Format::Csv, None, Some(0))
        .await
        .unwrap();
    assert_eq!(t0.schema.fields().len(), 3);
    let batches0: Vec<RecordBatch> = t0.batches.try_collect().await.unwrap();
    assert_eq!(batches0, []);

    let t2 = open_with_limit(repo, &commit, "t.csv", Format::Csv, None, Some(2))
        .await
        .unwrap();
    assert_eq!(collect(t2).await, b.slice(0, 2));
}
