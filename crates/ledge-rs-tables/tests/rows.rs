//! Row-level diffs (design 0009): multiset semantics, every format, schema
//! drift, and reading through a repository.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use ledge_rs_core::{RepoOptions, Repository, TreeConfig};
use ledge_rs_tables::arrow::array::{Int64Array, RecordBatch, StringArray};
use ledge_rs_tables::arrow::datatypes::{DataType, Field, Schema};
use ledge_rs_tables::{
    Error, Format, RowDiff, diff_rows, display_rows, format_of, json_rows, read, row_diff,
};

fn table(format: Format, s: &str) -> ledge_rs_tables::Table {
    read(format, Bytes::from(s.to_owned())).unwrap()
}

fn csv_diff(old: &str, new: &str) -> RowDiff {
    row_diff(
        "t.csv",
        Some(table(Format::Csv, old)),
        Some(table(Format::Csv, new)),
    )
    .unwrap()
}

fn rows(b: &RecordBatch) -> Vec<Vec<String>> {
    display_rows(b, usize::MAX)
        .unwrap()
        .into_iter()
        .map(|r| {
            r.into_iter()
                .map(|v| v.unwrap_or_else(|| "∅".into()))
                .collect()
        })
        .collect()
}

fn r(v: &[&str]) -> Vec<String> {
    v.iter().map(ToString::to_string).collect()
}

#[test]
fn multiset_difference() {
    let d = csv_diff("id,v\n1,a\n2,b\n2,b\n", "id,v\n1,a\n2,b\n3,c\n");
    assert_eq!(
        rows(&d.removed),
        [r(&["2", "b"])],
        "one of the two duplicates"
    );
    assert_eq!(rows(&d.added), [r(&["3", "c"])]);
    assert_eq!(d.schema.fields().len(), 2);
    assert!(!d.is_empty());
}

#[test]
fn order_does_not_matter_and_output_keeps_file_order() {
    let d = csv_diff("id,v\n1,a\n2,b\n3,c\n", "id,v\n3,c\n1,a\n2,b\n");
    assert!(d.is_empty());
    let d = csv_diff("id,v\n9,z\n1,a\n8,y\n", "id,v\n1,a\n");
    assert_eq!(rows(&d.removed), [r(&["9", "z"]), r(&["8", "y"])]);
}

#[test]
fn nulls_compare_equal_to_nulls() {
    let d = csv_diff("id,v\n1,\n2,b\n", "id,v\n1,\n2,c\n");
    assert_eq!(rows(&d.removed), [r(&["2", "b"])]);
    assert_eq!(rows(&d.added), [r(&["2", "c"])]);
    let d = csv_diff("id,v\n1,a\n", "id,v\n1,\n");
    assert_eq!(
        json_rows(&d.added).unwrap(),
        [serde_json::json!({"id": 1, "v": null})]
    );
}

#[test]
fn added_and_deleted_files() {
    let t = table(Format::Csv, "id\n1\n2\n");
    let d = row_diff("t.csv", None, Some(t.clone())).unwrap();
    assert_eq!((d.removed.num_rows(), d.added.num_rows()), (0, 2));
    let d = row_diff("t.csv", Some(t), None).unwrap();
    assert_eq!((d.removed.num_rows(), d.added.num_rows()), (2, 0));
}

#[test]
fn changed_columns_are_reported() {
    let e = row_diff(
        "t.csv",
        Some(table(Format::Csv, "id,v\n1,a\n")),
        Some(table(Format::Csv, "id,w\n1,a\n")),
    )
    .unwrap_err();
    assert!(
        matches!(&e, Error::SchemaChanged { old, new, .. } if old == &["id", "v"] && new == &["id", "w"]),
        "{e}"
    );
    assert!(e.to_string().contains("columns changed"));
}

#[test]
fn tsv_and_json_lines() {
    let d = row_diff(
        "t.tsv",
        Some(table(Format::Tsv, "id\tv\n1\ta\n")),
        Some(table(Format::Tsv, "id\tv\n1\tb\n")),
    )
    .unwrap();
    assert_eq!(rows(&d.added), [r(&["1", "b"])]);
    let d = row_diff(
        "t.jsonl",
        Some(table(
            Format::Json,
            "{\"id\":1,\"v\":\"a\"}\n{\"id\":2,\"v\":\"b\"}\n",
        )),
        Some(table(Format::Json, "{\"id\":2,\"v\":\"b\"}\n")),
    )
    .unwrap();
    assert_eq!(rows(&d.removed), [r(&["1", "a"])]);
}

fn parquet(ids: &[i64], vs: &[&str]) -> Bytes {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("v", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(ids.to_vec())),
            Arc::new(StringArray::from(vs.to_vec())),
        ],
    )
    .unwrap();
    let mut buf = Vec::new();
    let mut w = parquet::arrow::ArrowWriter::try_new(&mut buf, schema, None).unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
    Bytes::from(buf)
}

#[test]
fn parquet_files() {
    let d = row_diff(
        "t.parquet",
        Some(read(Format::Parquet, parquet(&[1, 2, 3], &["a", "b", "c"])).unwrap()),
        Some(read(Format::Parquet, parquet(&[1, 3, 4], &["a", "c", "d"])).unwrap()),
    )
    .unwrap();
    assert_eq!(rows(&d.removed), [r(&["2", "b"])]);
    assert_eq!(rows(&d.added), [r(&["4", "d"])]);
    assert_eq!(
        d.schema.field(0).data_type(),
        &DataType::Int64,
        "types kept"
    );
}

#[test]
fn formats_by_extension() {
    assert_eq!(format_of("a/b.CSV"), Some(Format::Csv));
    assert_eq!(format_of("x.pq"), Some(Format::Parquet));
    assert_eq!(format_of("x.ndjson"), Some(Format::Json));
    assert_eq!(format_of("a/b.txt"), None);
    assert_eq!(format_of("noext"), None);
}

async fn repo() -> Repository {
    let r = Repository::create(
        Arc::new(object_store::memory::InMemory::new()),
        "",
        "main",
        TreeConfig::default(),
        RepoOptions::default(),
    )
    .await
    .unwrap();
    r.set_protected_branches(vec![]).await.unwrap();
    r
}

#[tokio::test]
async fn through_a_repository() {
    let repo = repo().await;
    let b = |s: &str| Bytes::from(s.to_owned());
    repo.put("main", "t.csv", b("id,score\n1,10\n2,20\n"))
        .await
        .unwrap();
    repo.commit("main", "v1", BTreeMap::new()).await.unwrap();
    // the score column drifts from integers to floats: compared as written
    repo.put("main", "t.csv", b("id,score\n1,10\n2,20.5\n"))
        .await
        .unwrap();
    // uncommitted changes are not part of a diff
    assert!(
        diff_rows(&repo, "main~0", "main", "t.csv")
            .await
            .unwrap()
            .is_empty()
    );
    repo.put("main", "new.csv", b("id\n1\n")).await.unwrap();
    repo.put("main", "bad.json", b("{not json")).await.unwrap();
    repo.commit("main", "v2", BTreeMap::new()).await.unwrap();
    let d = diff_rows(&repo, "main~1", "main", "t.csv").await.unwrap();
    assert_eq!(rows(&d.removed), [r(&["2", "20"])]);
    assert_eq!(rows(&d.added), [r(&["2", "20.5"])]);

    // added on one side only
    let d = diff_rows(&repo, "main~1", "main", "new.csv").await.unwrap();
    assert_eq!((d.removed.num_rows(), d.added.num_rows()), (0, 1));

    assert!(matches!(
        diff_rows(&repo, "main~1", "main", "nope.csv")
            .await
            .unwrap_err(),
        Error::Core(ledge_rs_core::Error::NotFound(_))
    ));
    assert!(matches!(
        diff_rows(&repo, "main~1", "main", "a.txt")
            .await
            .unwrap_err(),
        Error::NotTabular(_)
    ));
    assert!(matches!(
        diff_rows(&repo, "main~1", "main", "bad.json")
            .await
            .unwrap_err(),
        Error::Read { .. }
    ));
}

/// #48: column changes are reported with the diff, whether or not the rows
/// can still be compared.
#[test]
fn column_changes_are_described() {
    use ledge_rs_tables::{ColumnDiff, diff_tables};
    let csv = |s: &str| Some(Bytes::from(s.to_owned()));
    let d = diff_tables(
        "t.csv",
        Format::Csv,
        csv("id,name\n1,a\n"),
        csv("id,name,city\n1,a,x\n"),
    )
    .unwrap();
    assert_eq!(d.columns.added, [("city".to_owned(), "Utf8".to_owned())]);
    assert!(d.columns.removed.is_empty() && !d.columns.reordered);
    assert!(matches!(d.rows, Err(Error::SchemaChanged { .. })));

    let d = diff_tables(
        "t.csv",
        Format::Csv,
        csv("id,name\n1,a\n"),
        csv("name,id\na,1\n"),
    )
    .unwrap();
    assert!(d.columns.reordered && d.columns.added.is_empty());

    // Inferred types aren't schema changes in the text formats.
    let d = diff_tables(
        "t.csv",
        Format::Csv,
        csv("id,v\n1,1\n"),
        csv("id,v\n1,1.5\n"),
    )
    .unwrap();
    assert_eq!(d.columns, ColumnDiff::default());
    assert_eq!(d.rows.unwrap().added.num_rows(), 1);

    // Parquet's types are declared: a type change is reported.
    let ints = parquet(&[1, 2], &["a", "b"]);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new("v", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(StringArray::from(vec!["1", "2"])),
            Arc::new(StringArray::from(vec!["a", "b"])),
        ],
    )
    .unwrap();
    let mut buf = Vec::new();
    let mut w = parquet::arrow::ArrowWriter::try_new(&mut buf, schema, None).unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
    let d = diff_tables(
        "t.parquet",
        Format::Parquet,
        Some(ints),
        Some(Bytes::from(buf)),
    )
    .unwrap();
    assert_eq!(
        d.columns.retyped,
        [("id".to_owned(), "Int64".to_owned(), "Utf8".to_owned())]
    );
    assert!(!d.columns.is_empty());

    // One side missing: no column diff.
    let d = diff_tables("t.csv", Format::Csv, None, csv("id\n1\n")).unwrap();
    assert!(d.columns.is_empty());
}
