//! Byte ranges of objects (ranged reads, #118).

use std::ops::Range;

use crate::error::{Error, Result};

/// A byte range of an object, as in an HTTP `Range` header but with an
/// exclusive end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteRange {
    /// `start..end`, end exclusive. An end past the object is clamped.
    Bounded {
        /// First byte.
        start: u64,
        /// One past the last byte.
        end: u64,
    },
    /// From `start` to the end of the object.
    From(u64),
    /// The last `n` bytes (all of them if the object is shorter).
    Suffix(u64),
}

impl ByteRange {
    /// The end-exclusive range to read from an object of `size` bytes.
    ///
    /// Empty or reversed bounded ranges are invalid. A range that starts at
    /// or past the end (including any range of an empty object, and a
    /// zero-length suffix) is [`Error::RangeNotSatisfiable`].
    pub fn resolve(self, size: u64) -> Result<Range<u64>> {
        let unsatisfiable = || Error::RangeNotSatisfiable { size };
        match self {
            ByteRange::Bounded { start, end } if end <= start => Err(Error::invalid(
                "byte range (end must be after start)",
                format!("{start}..{end}"),
            )),
            ByteRange::Bounded { start, .. } | ByteRange::From(start) if start >= size => {
                Err(unsatisfiable())
            }
            ByteRange::Bounded { start, end } => Ok(start..end.min(size)),
            ByteRange::From(start) => Ok(start..size),
            ByteRange::Suffix(0) => Err(unsatisfiable()),
            ByteRange::Suffix(_) if size == 0 => Err(unsatisfiable()),
            ByteRange::Suffix(n) => Ok(size.saturating_sub(n)..size),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ByteRange::{Bounded, From, Suffix};
    use crate::Error;

    #[test]
    fn resolves_like_http() {
        assert_eq!(Bounded { start: 2, end: 5 }.resolve(10).unwrap(), 2..5);
        assert_eq!(Bounded { start: 8, end: 50 }.resolve(10).unwrap(), 8..10);
        assert_eq!(From(3).resolve(10).unwrap(), 3..10);
        assert_eq!(Suffix(4).resolve(10).unwrap(), 6..10);
        assert_eq!(Suffix(40).resolve(10).unwrap(), 0..10);
        for r in [Bounded { start: 10, end: 11 }, From(10), Suffix(0)] {
            assert!(
                matches!(r.resolve(10), Err(Error::RangeNotSatisfiable { size: 10 })),
                "{r:?}"
            );
        }
        assert!(matches!(
            Suffix(5).resolve(0),
            Err(Error::RangeNotSatisfiable { size: 0 })
        ));
        assert!(matches!(
            Bounded { start: 5, end: 5 }.resolve(10),
            Err(Error::Invalid { .. })
        ));
    }
}
