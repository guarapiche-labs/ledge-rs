//! Arrow values as native Python objects, for `Rows.to_pylist()` (#189).
//!
//! | Arrow | Python |
//! | --- | --- |
//! | null (any type) | `None` |
//! | boolean | `bool` |
//! | integers | `int` |
//! | floats (NaN and ±inf kept) | `float` |
//! | strings | `str` |
//! | binary | `bytes` |
//! | `Date32`, `Date64` | `datetime.date` |
//! | `Timestamp` with a time zone | `datetime.datetime` in UTC (the stored instant) |
//! | `Timestamp` without one | naive `datetime.datetime` |
//! | `Time32`, `Time64` | `datetime.time` |
//! | `Duration` | `datetime.timedelta` |
//! | decimals | `decimal.Decimal` |
//! | lists | `list` |
//! | structs | `dict` |
//! | maps | `list` of `(key, value)` tuples (keys may not be hashable) |
//! | dictionary-encoded | the decoded value |
//! | anything else | its Arrow display string |
//!
//! Arrow converts the raw values to `chrono` types (`arrow::temporal_conversions`)
//! and PyO3's `chrono` feature turns those into `datetime` objects. Python's
//! `datetime` has microsecond precision, so nanoseconds are truncated; years
//! outside 1-9999 raise `ValueError`, as `datetime` does.

use std::cell::OnceCell;

use arrow::array::{Array, AsArray, RecordBatch};
use arrow::datatypes::{
    DataType, Date32Type, Date64Type, DurationMicrosecondType, DurationMillisecondType,
    DurationNanosecondType, DurationSecondType, Float16Type, Float32Type, Float64Type, Int8Type,
    Int16Type, Int32Type, Int64Type, Time32MillisecondType, Time32SecondType,
    Time64MicrosecondType, Time64NanosecondType, TimeUnit, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use arrow::downcast_dictionary_array;
use arrow::temporal_conversions as tc;
use arrow::util::display::{ArrayFormatter, FormatOptions};
use pyo3::IntoPyObjectExt;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyList, PyTuple};

use crate::errors::LedgeError;

/// The rows of `batch` as a list of dicts, column name to value.
pub(crate) fn to_pylist<'py>(py: Python<'py>, batch: &RecordBatch) -> PyResult<Bound<'py, PyList>> {
    let conv = Converter::new(py);
    let schema = batch.schema();
    let rows = PyList::empty(py);
    for i in 0..batch.num_rows() {
        let row = PyDict::new(py);
        for (field, column) in schema.fields().iter().zip(batch.columns()) {
            row.set_item(field.name(), conv.value(column.as_ref(), i)?)?;
        }
        rows.append(row)?;
    }
    Ok(rows)
}

struct Converter<'py> {
    py: Python<'py>,
    decimal: OnceCell<Bound<'py, PyAny>>,
}

impl<'py> Converter<'py> {
    fn new(py: Python<'py>) -> Self {
        Self {
            py,
            decimal: OnceCell::new(),
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per Arrow type
    fn value(&self, a: &dyn Array, i: usize) -> PyResult<Bound<'py, PyAny>> {
        let py = self.py;
        if a.is_null(i) {
            return Ok(py.None().into_bound(py));
        }
        macro_rules! prim {
            ($t:ty) => {
                a.as_primitive::<$t>()
                    .value(i)
                    .into_pyobject(py)?
                    .into_any()
            };
        }
        Ok(match a.data_type() {
            DataType::Null => py.None().into_bound(py),
            DataType::Boolean => PyBool::new(py, a.as_boolean().value(i))
                .to_owned()
                .into_any(),
            DataType::Int8 => prim!(Int8Type),
            DataType::Int16 => prim!(Int16Type),
            DataType::Int32 => prim!(Int32Type),
            DataType::Int64 => prim!(Int64Type),
            DataType::UInt8 => prim!(UInt8Type),
            DataType::UInt16 => prim!(UInt16Type),
            DataType::UInt32 => prim!(UInt32Type),
            DataType::UInt64 => prim!(UInt64Type),
            DataType::Float16 => f32::from(a.as_primitive::<Float16Type>().value(i))
                .into_pyobject(py)?
                .into_any(),
            DataType::Float32 => prim!(Float32Type),
            DataType::Float64 => prim!(Float64Type),
            DataType::Utf8 => a.as_string::<i32>().value(i).into_pyobject(py)?.into_any(),
            DataType::LargeUtf8 => a.as_string::<i64>().value(i).into_pyobject(py)?.into_any(),
            DataType::Utf8View => a.as_string_view().value(i).into_pyobject(py)?.into_any(),
            DataType::Binary => PyBytes::new(py, a.as_binary::<i32>().value(i)).into_any(),
            DataType::LargeBinary => PyBytes::new(py, a.as_binary::<i64>().value(i)).into_any(),
            DataType::BinaryView => PyBytes::new(py, a.as_binary_view().value(i)).into_any(),
            DataType::FixedSizeBinary(_) => {
                PyBytes::new(py, a.as_fixed_size_binary().value(i)).into_any()
            }
            DataType::Date32 => {
                let d = tc::date32_to_datetime(a.as_primitive::<Date32Type>().value(i));
                or_display(d.map(|t| t.date()), py, a, i)?
            }
            DataType::Date64 => {
                let d = tc::date64_to_datetime(a.as_primitive::<Date64Type>().value(i));
                or_display(d.map(|t| t.date()), py, a, i)?
            }
            DataType::Timestamp(unit, tz) => {
                let t = match unit {
                    TimeUnit::Second => tc::timestamp_s_to_datetime(
                        a.as_primitive::<TimestampSecondType>().value(i),
                    ),
                    TimeUnit::Millisecond => tc::timestamp_ms_to_datetime(
                        a.as_primitive::<TimestampMillisecondType>().value(i),
                    ),
                    TimeUnit::Microsecond => tc::timestamp_us_to_datetime(
                        a.as_primitive::<TimestampMicrosecondType>().value(i),
                    ),
                    TimeUnit::Nanosecond => tc::timestamp_ns_to_datetime(
                        a.as_primitive::<TimestampNanosecondType>().value(i),
                    ),
                };
                // With a time zone, the value is an instant (stored in UTC):
                // an aware datetime in UTC. Without one, a naive datetime.
                match t {
                    Some(t) if tz.is_some() => t.and_utc().into_pyobject(py)?.into_any(),
                    t => or_display(t, py, a, i)?,
                }
            }
            DataType::Time32(unit) => {
                let t = match unit {
                    TimeUnit::Second => {
                        tc::time32s_to_time(a.as_primitive::<Time32SecondType>().value(i))
                    }
                    _ => tc::time32ms_to_time(a.as_primitive::<Time32MillisecondType>().value(i)),
                };
                or_display(t, py, a, i)?
            }
            DataType::Time64(unit) => {
                let t = match unit {
                    TimeUnit::Microsecond => {
                        tc::time64us_to_time(a.as_primitive::<Time64MicrosecondType>().value(i))
                    }
                    _ => tc::time64ns_to_time(a.as_primitive::<Time64NanosecondType>().value(i)),
                };
                or_display(t, py, a, i)?
            }
            DataType::Duration(unit) => {
                let d = match unit {
                    TimeUnit::Second => tc::try_duration_s_to_duration(
                        a.as_primitive::<DurationSecondType>().value(i),
                    ),
                    TimeUnit::Millisecond => tc::try_duration_ms_to_duration(
                        a.as_primitive::<DurationMillisecondType>().value(i),
                    ),
                    TimeUnit::Microsecond => Some(tc::duration_us_to_duration(
                        a.as_primitive::<DurationMicrosecondType>().value(i),
                    )),
                    TimeUnit::Nanosecond => Some(tc::duration_ns_to_duration(
                        a.as_primitive::<DurationNanosecondType>().value(i),
                    )),
                };
                or_display(d, py, a, i)?
            }
            DataType::Decimal32(..)
            | DataType::Decimal64(..)
            | DataType::Decimal128(..)
            | DataType::Decimal256(..) => {
                let decimal = cached(&self.decimal, || py.import("decimal")?.getattr("Decimal"))?;
                decimal.call1((display_str(a, i)?,))?
            }
            DataType::List(_) => self.list(a.as_list::<i32>().value(i).as_ref())?,
            DataType::LargeList(_) => self.list(a.as_list::<i64>().value(i).as_ref())?,
            DataType::FixedSizeList(..) => self.list(a.as_fixed_size_list().value(i).as_ref())?,
            DataType::Struct(_) => {
                let s = a.as_struct();
                let d = PyDict::new(py);
                for (name, column) in s.column_names().into_iter().zip(s.columns()) {
                    d.set_item(name, self.value(column.as_ref(), i)?)?;
                }
                d.into_any()
            }
            DataType::Map(..) => {
                let entries = a.as_map().value(i);
                let (keys, values) = (entries.column(0), entries.column(1));
                let out = PyList::empty(py);
                for j in 0..entries.len() {
                    let pair = PyTuple::new(
                        py,
                        [
                            self.value(keys.as_ref(), j)?,
                            self.value(values.as_ref(), j)?,
                        ],
                    )?;
                    out.append(pair)?;
                }
                out.into_any()
            }
            DataType::Dictionary(..) => {
                let values = a.as_any_dictionary().values();
                // Only the key at `i`: `normalized_keys()` copies every key
                // of the column, which made a column O(n^2) (#284). Out of
                // range keys are clamped, as `normalized_keys()` does.
                let key = downcast_dictionary_array!(a => a.key(i), _ => None);
                match key {
                    Some(k) if !values.is_empty() => {
                        self.value(values.as_ref(), k.min(values.len() - 1))?
                    }
                    _ => py.None().into_bound(py),
                }
            }
            _ => display(py, a, i)?,
        })
    }

    fn list(&self, items: &dyn Array) -> PyResult<Bound<'py, PyAny>> {
        let out = PyList::empty(self.py);
        for j in 0..items.len() {
            out.append(self.value(items, j)?)?;
        }
        Ok(out.into_any())
    }
}

/// `cell`'s value, initialized by `init` on first use.
fn cached<T>(cell: &OnceCell<T>, init: impl FnOnce() -> PyResult<T>) -> PyResult<&T> {
    if let Some(v) = cell.get() {
        return Ok(v);
    }
    let v = init()?;
    Ok(cell.get_or_init(|| v))
}

/// `value` as a Python object, or the Arrow display string when Arrow can't
/// represent it as a `chrono` value (out of range).
fn or_display<'py, T: IntoPyObject<'py>>(
    value: Option<T>,
    py: Python<'py>,
    a: &dyn Array,
    i: usize,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Some(v) => v.into_bound_py_any(py),
        None => display(py, a, i),
    }
}

fn display_str(a: &dyn Array, i: usize) -> PyResult<String> {
    let f = ArrayFormatter::try_new(a, &FormatOptions::default())
        .map_err(|e| LedgeError::new_err(e.to_string()))?;
    Ok(f.value(i).to_string())
}

fn display<'py>(py: Python<'py>, a: &dyn Array, i: usize) -> PyResult<Bound<'py, PyAny>> {
    Ok(display_str(a, i)?.into_pyobject(py)?.into_any())
}
