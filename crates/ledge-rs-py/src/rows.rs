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
//! Python's `datetime` has microsecond precision: nanoseconds are truncated
//! (toward the past). Dates use the proleptic Gregorian calendar, like Arrow
//! and Python; years outside 1-9999 raise `ValueError`, as `datetime` does.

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
use arrow::util::display::{ArrayFormatter, FormatOptions};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyBytes, PyDate, PyDateTime, PyDelta, PyDict, PyList, PyTime, PyTuple, PyTzInfo,
};

use crate::LedgeError;

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// A point in time split into days since 1970-01-01 and microseconds into
/// that day (`0..MICROS_PER_DAY`).
#[derive(Clone, Copy)]
struct DayTime {
    days: i64,
    micros: i64,
}

impl DayTime {
    /// `value` units of `per_second` per second since the epoch (or since
    /// midnight, for times of day). Finer units than microseconds are
    /// truncated toward the past, so an instant before the epoch stays on its day.
    fn from_units(value: i64, per_second: i64) -> Self {
        let micros = if per_second >= 1_000_000 {
            i128::from(value).div_euclid(i128::from(per_second / 1_000_000))
        } else {
            i128::from(value) * i128::from(1_000_000 / per_second)
        };
        let per_day = i128::from(MICROS_PER_DAY);
        Self {
            days: i64::try_from(micros.div_euclid(per_day)).unwrap_or(i64::MAX),
            micros: i64::try_from(micros.rem_euclid(per_day)).unwrap_or(0),
        }
    }
}

/// The proleptic Gregorian date `days` after 1970-01-01, as (year, month,
/// day): Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, small(month), small(day))
}

/// A value known to be in `0..=255` (calendar and clock fields).
fn small(v: i64) -> u8 {
    u8::try_from(v).unwrap_or(0)
}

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
    utc: OnceCell<Bound<'py, PyTzInfo>>,
}

impl<'py> Converter<'py> {
    fn new(py: Python<'py>) -> Self {
        Self {
            py,
            decimal: OnceCell::new(),
            utc: OnceCell::new(),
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
            DataType::Date32 => self.date(i64::from(a.as_primitive::<Date32Type>().value(i)))?,
            DataType::Date64 => {
                self.date(DayTime::from_units(a.as_primitive::<Date64Type>().value(i), 1_000).days)?
            }
            DataType::Timestamp(unit, tz) => {
                let t = match unit {
                    TimeUnit::Second => {
                        DayTime::from_units(a.as_primitive::<TimestampSecondType>().value(i), 1)
                    }
                    TimeUnit::Millisecond => DayTime::from_units(
                        a.as_primitive::<TimestampMillisecondType>().value(i),
                        1_000,
                    ),
                    TimeUnit::Microsecond => DayTime::from_units(
                        a.as_primitive::<TimestampMicrosecondType>().value(i),
                        1_000_000,
                    ),
                    TimeUnit::Nanosecond => DayTime::from_units(
                        a.as_primitive::<TimestampNanosecondType>().value(i),
                        1_000_000_000,
                    ),
                };
                self.datetime(t, tz.is_some())?
            }
            DataType::Time32(unit) => {
                let (v, per_second) = match unit {
                    TimeUnit::Second => (a.as_primitive::<Time32SecondType>().value(i), 1),
                    _ => (a.as_primitive::<Time32MillisecondType>().value(i), 1_000),
                };
                self.time(i64::from(v), per_second, a, i)?
            }
            DataType::Time64(unit) => {
                let (v, per_second) = match unit {
                    TimeUnit::Microsecond => (
                        a.as_primitive::<Time64MicrosecondType>().value(i),
                        1_000_000,
                    ),
                    _ => (
                        a.as_primitive::<Time64NanosecondType>().value(i),
                        1_000_000_000,
                    ),
                };
                self.time(v, per_second, a, i)?
            }
            DataType::Duration(unit) => {
                let micros = match unit {
                    TimeUnit::Second => a
                        .as_primitive::<DurationSecondType>()
                        .value(i)
                        .checked_mul(1_000_000),
                    TimeUnit::Millisecond => a
                        .as_primitive::<DurationMillisecondType>()
                        .value(i)
                        .checked_mul(1_000),
                    TimeUnit::Microsecond => {
                        Some(a.as_primitive::<DurationMicrosecondType>().value(i))
                    }
                    TimeUnit::Nanosecond => {
                        Some(a.as_primitive::<DurationNanosecondType>().value(i) / 1_000)
                    }
                };
                match micros.and_then(|m| self.delta(m).ok()) {
                    Some(d) => d,
                    None => display(py, a, i)?,
                }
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
                let d = a.as_any_dictionary();
                let key = d.normalized_keys()[i];
                self.value(d.values().as_ref(), key)?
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

    /// The date `days` after 1970-01-01. Outside Python's range (years
    /// 1-9999) this raises `ValueError`, as `datetime.date` does.
    fn date(&self, days: i64) -> PyResult<Bound<'py, PyAny>> {
        let (year, month, day) = civil_from_days(days);
        Ok(PyDate::new(self.py, year_i32(year)?, month, day)?.into_any())
    }

    /// `utc`: the column has a time zone, so the value is an instant (Arrow
    /// stores it in UTC); return it as an aware datetime in UTC.
    fn datetime(&self, t: DayTime, utc: bool) -> PyResult<Bound<'py, PyAny>> {
        let (year, month, day) = civil_from_days(t.days);
        let (hour, minute, second, micro) = clock(t.micros);
        let tz = if utc {
            Some(cached(
                &self.utc,
                || Ok(PyTzInfo::utc(self.py)?.to_owned()),
            )?)
        } else {
            None
        };
        Ok(PyDateTime::new(
            self.py,
            year_i32(year)?,
            month,
            day,
            hour,
            minute,
            second,
            micro,
            tz,
        )?
        .into_any())
    }

    /// A time of day, `value` units of `per_second` per second since
    /// midnight. A value outside one day is shown as Arrow displays it.
    fn time(
        &self,
        value: i64,
        per_second: i64,
        a: &dyn Array,
        i: usize,
    ) -> PyResult<Bound<'py, PyAny>> {
        let t = DayTime::from_units(value, per_second);
        if t.days != 0 {
            return display(self.py, a, i);
        }
        let (hour, minute, second, micro) = clock(t.micros);
        Ok(PyTime::new(self.py, hour, minute, second, micro, None)?.into_any())
    }

    fn delta(&self, total_micros: i64) -> PyResult<Bound<'py, PyAny>> {
        let days = i32::try_from(total_micros.div_euclid(MICROS_PER_DAY))
            .map_err(|_| LedgeError::new_err("duration out of range"))?;
        let rest = total_micros.rem_euclid(MICROS_PER_DAY);
        let (secs, us) = (rest / 1_000_000, rest % 1_000_000);
        Ok(PyDelta::new(
            self.py,
            days,
            i32::try_from(secs).unwrap_or(0),
            i32::try_from(us).unwrap_or(0),
            true,
        )?
        .into_any())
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

/// (hour, minute, second, microsecond) of `micros` into a day.
fn clock(micros: i64) -> (u8, u8, u8, u32) {
    let secs = micros / 1_000_000;
    (
        small(secs / 3_600),
        small(secs / 60 % 60),
        small(secs % 60),
        u32::try_from(micros % 1_000_000).unwrap_or(0),
    )
}

fn year_i32(year: i64) -> PyResult<i32> {
    i32::try_from(year).map_err(|_| {
        pyo3::exceptions::PyValueError::new_err(format!("year {year} is out of range"))
    })
}

fn display_str(a: &dyn Array, i: usize) -> PyResult<String> {
    let f = ArrayFormatter::try_new(a, &FormatOptions::default())
        .map_err(|e| LedgeError::new_err(e.to_string()))?;
    Ok(f.value(i).to_string())
}

fn display<'py>(py: Python<'py>, a: &dyn Array, i: usize) -> PyResult<Bound<'py, PyAny>> {
    Ok(display_str(a, i)?.into_pyobject(py)?.into_any())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(-25_508), (1900, 3, 1)); // 1900 is not a leap year
        assert_eq!(civil_from_days(-719_162), (1, 1, 1));
        assert_eq!(civil_from_days(2_932_896), (9999, 12, 31));
        assert_eq!(civil_from_days(20_808), (2026, 12, 21));
    }

    #[test]
    fn units_split_into_day_and_time() {
        let t = DayTime::from_units(0, 1);
        assert_eq!((t.days, t.micros), (0, 0));
        // One nanosecond before the epoch is still 1969-12-31, last microsecond.
        let t = DayTime::from_units(-1, 1_000_000_000);
        assert_eq!((t.days, t.micros), (-1, MICROS_PER_DAY - 1));
        let t = DayTime::from_units(86_400 + 3_661, 1);
        assert_eq!((t.days, clock(t.micros)), (1, (1, 1, 1, 0)));
        let t = DayTime::from_units(1_500, 1_000);
        assert_eq!(clock(t.micros), (0, 0, 1, 500_000));
        let t = DayTime::from_units(i64::MAX, 1_000_000_000);
        assert_eq!(civil_from_days(t.days).0, 2262);
    }
}
