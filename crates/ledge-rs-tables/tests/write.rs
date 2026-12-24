//! Writing tables (#300): deterministic bytes, Parquet settings, casts and
//! refusals, through the public API.

use std::sync::Arc;

use ledge_rs_tables::Format;
use ledge_rs_tables::arrow;
use ledge_rs_tables::arrow::array::{
    Array, Int32Array, Int64Array, ListArray, RecordBatch, RunArray, StringArray,
};
use ledge_rs_tables::arrow::compute::concat_batches;
use ledge_rs_tables::arrow::datatypes::{
    DataType, Field, Int32Type, IntervalUnit, Schema, SchemaRef,
};
use ledge_rs_tables::write::{Compression, Plan, WriteOptions, write_all};

fn table(n: i64) -> (SchemaRef, RecordBatch) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]));
    let ids = Int64Array::from_iter_values(0..n);
    let names = StringArray::from_iter((0..n).map(|i| (i % 7 != 0).then(|| format!("n{i}"))));
    let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(ids), Arc::new(names)]).unwrap();
    (schema, b)
}

/// Split `b` into batches of the given sizes (the rest in the last one).
fn split(b: &RecordBatch, sizes: &[usize]) -> Vec<RecordBatch> {
    let mut out = Vec::new();
    let mut at = 0;
    for &s in sizes {
        let s = s.min(b.num_rows() - at);
        out.push(b.slice(at, s));
        at += s;
    }
    out.push(b.slice(at, b.num_rows() - at));
    out
}

#[test]
fn the_same_rows_give_the_same_bytes_however_they_are_batched() {
    let (schema, b) = table(50_000);
    let opts = WriteOptions {
        row_group_size: Some(20_000),
        ..WriteOptions::default()
    };
    for format in [Format::Parquet, Format::Csv, Format::Tsv, Format::Json] {
        let (one, _) = write_all(format, &schema, std::slice::from_ref(&b), &opts).unwrap();
        for sizes in [&[1, 999, 7000][..], &[8192, 8193], &[3; 100], &[49_999]] {
            let (many, _) = write_all(format, &schema, &split(&b, sizes), &opts).unwrap();
            assert!(
                one == many,
                "{format:?}: batching {sizes:?} changed the bytes"
            );
        }
    }
}

#[test]
fn parquet_round_trips_with_a_fixed_created_by() {
    let (schema, b) = table(10);
    let opts = WriteOptions {
        created_by: "ledge-rs-py".into(),
        ..WriteOptions::default()
    };
    let (bytes, casts) =
        write_all(Format::Parquet, &schema, std::slice::from_ref(&b), &opts).unwrap();
    assert_eq!(casts.len(), 0);
    let r = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
        bytes::Bytes::from(bytes),
    )
    .unwrap();
    assert_eq!(
        r.metadata().file_metadata().created_by(),
        Some("ledge-rs-py")
    );
    let got: Vec<RecordBatch> = r.build().unwrap().map(Result::unwrap).collect();
    assert_eq!(concat_batches(&schema, &got).unwrap(), b);
}

#[test]
fn compression_is_applied_and_parsed() {
    let (schema, b) = table(1000);
    for (name, level, want) in [
        ("zstd", Some(3), "ZSTD"),
        ("gzip", None, "GZIP"),
        ("none", None, "UNCOMPRESSED"),
        ("Snappy", None, "SNAPPY"),
    ] {
        let opts = WriteOptions {
            compression: Compression::parse(name, level).unwrap(),
            ..WriteOptions::default()
        };
        let (bytes, _) =
            write_all(Format::Parquet, &schema, std::slice::from_ref(&b), &opts).unwrap();
        let r = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            bytes::Bytes::from(bytes),
        )
        .unwrap();
        let c = r.metadata().row_group(0).column(0).compression();
        assert!(c.to_string().starts_with(want), "{name}: {c}");
    }
    assert!(Compression::parse("lzo", None).is_err());
    assert!(Compression::parse("snappy", Some(1)).is_err());
}

#[test]
fn csv_writes_nested_columns_as_json_text_and_reports_it() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "tags",
        DataType::List(Arc::new(Field::new_list_field(DataType::Int32, true))),
        true,
    )]));
    let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
        Some(vec![Some(1), Some(2)]),
        None,
        Some(vec![]),
    ]);
    let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(list)]).unwrap();
    let (bytes, casts) = write_all(Format::Csv, &schema, &[b], &WriteOptions::default()).unwrap();
    // A null in a one-column row is quoted, so it is not read as a blank line.
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "tags\n\"[1,2]\"\n\"\"\n[]\n"
    );
    assert_eq!(casts.len(), 1);
    assert_eq!(
        casts[0].to_string(),
        "column \"tags\": List(Int32) → JSON text (Utf8)"
    );
    // JSON lines and Parquet store lists as they are.
    assert_eq!(Plan::new(Format::Json, &schema).unwrap().casts().len(), 0);
    assert_eq!(
        Plan::new(Format::Parquet, &schema).unwrap().casts().len(),
        0
    );
}

#[test]
fn parquet_decodes_run_end_encoding_and_reports_it() {
    let ree = RunArray::<Int32Type>::try_new(
        &Int32Array::from(vec![2, 3]),
        &Int64Array::from(vec![7, 9]),
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "r",
        ree.data_type().clone(),
        true,
    )]));
    let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(ree)]).unwrap();
    let (bytes, casts) =
        write_all(Format::Parquet, &schema, &[b], &WriteOptions::default()).unwrap();
    assert_eq!(casts.len(), 1);
    assert_eq!(casts[0].to, "Int64");
    let r = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
        bytes::Bytes::from(bytes),
    )
    .unwrap();
    let got: Vec<RecordBatch> = r.build().unwrap().map(Result::unwrap).collect();
    let col = got[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap();
    assert_eq!(col.values(), &[7, 7, 9]);
}

#[test]
fn types_without_a_meaningful_cast_are_refused_by_name() {
    let union = DataType::Union(
        arrow::datatypes::UnionFields::try_new(
            vec![0, 1],
            vec![
                Field::new("i", DataType::Int64, false),
                Field::new("s", DataType::Utf8, false),
            ],
        )
        .unwrap(),
        arrow::datatypes::UnionMode::Sparse,
    );
    let mdn = DataType::Interval(IntervalUnit::MonthDayNano);
    for (t, format, ok) in [
        (union.clone(), Format::Parquet, false),
        (union.clone(), Format::Csv, false),
        (union, Format::Json, false),
        (mdn.clone(), Format::Parquet, false),
        (mdn.clone(), Format::Csv, true),
        (mdn, Format::Json, true),
    ] {
        let schema = Schema::new(vec![Field::new("u", t.clone(), true)]);
        match Plan::new(format, &schema) {
            Ok(_) => assert!(ok, "{t} as {format:?} should be refused"),
            Err(e) => {
                assert!(!ok, "{t} as {format:?}: {e}");
                assert!(e.to_string().contains("\"u\""), "{e}");
            }
        }
    }
}

#[test]
fn an_empty_csv_still_has_its_header() {
    let (schema, _) = table(0);
    let (bytes, _) = write_all(Format::Csv, &schema, &[], &WriteOptions::default()).unwrap();
    assert_eq!(bytes, b"id,name\n");
    let (bytes, _) = write_all(Format::Parquet, &schema, &[], &WriteOptions::default()).unwrap();
    assert!(bytes.starts_with(b"PAR1"), "an empty Parquet file is valid");
}

#[test]
fn named_time_zones_are_written_as_text() {
    let ts = arrow::array::TimestampMicrosecondArray::from(vec![0]).with_timezone("UTC");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "t",
        ts.data_type().clone(),
        false,
    )]));
    let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(ts)]).unwrap();
    for format in [Format::Csv, Format::Json] {
        let (bytes, _) = write_all(
            format,
            &schema,
            std::slice::from_ref(&b),
            &WriteOptions::default(),
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("1970-01-01T00:00:00"), "{format:?}: {text}");
    }
}
