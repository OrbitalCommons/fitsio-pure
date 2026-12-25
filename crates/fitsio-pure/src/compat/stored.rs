//! How numbers are stored in integer images and columns.

/// An integer type pixels and cells are stored as.
pub(crate) trait StoredInt: TryFrom<i128> {
    const MIN: f64;
    const MAX: f64;
}

macro_rules! impl_stored_int {
    ($($t:ty),*) => {$(
        impl StoredInt for $t {
            const MIN: f64 = <$t>::MIN as f64;
            const MAX: f64 = <$t>::MAX as f64;
        }
    )*};
}

impl_stored_int!(u8, i16, i32, i64);

/// The integer that stores `value` in an image or column scaled by `scale` and
/// `zero` (`BSCALE` and `BZERO`, or `TSCALn` and `TZEROn`), or `None` where
/// cfitsio reports `NUM_OVERFLOW`.
///
/// As in cfitsio, without scaling the value is truncated toward zero, and so
/// it is by the convention for `u64` (a `zero` of 2^63). Any other scaling,
/// including the conventions for `i8`, `u16` and `u32`, rounds it to the
/// nearest integer, halves away from zero. Either way a value more than 0.49
/// outside the range of `S` doesn't fit.
///
/// NaN, and values that a truncated `u64` can hold but not an `i64`, are
/// converted by cfitsio with casts C leaves undefined. Here NaN doesn't fit,
/// and the others are stored as they are.
pub(crate) fn store_float<S: StoredInt>(value: f64, scale: f64, zero: f64) -> Option<S> {
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    const MARGIN: f64 = 0.49;
    let offset = match (scale, zero) {
        (1.0, 0.0 | TWO_POW_63) => Some(zero),
        _ => None,
    };
    // The truncated types are range checked before the offset is taken off, as
    // near zero an `f64` can't hold what is left.
    let (number, shift) = match offset {
        Some(offset) => (value, offset),
        None => ((value - zero) / scale, 0.0),
    };
    let fits = S::MIN + shift - MARGIN <= number && number <= S::MAX + shift + MARGIN;
    let whole = match offset {
        Some(_) => number.trunc(),
        None => number.round(),
    };
    S::try_from(whole as i128 - shift as i128)
        .ok()
        .filter(|_| fits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unscaled_floats_truncate_and_scaled_ones_round() {
        let values = [0.6, 1.5, 2.5, -0.4, -0.6, -1.5, 100.9];
        let stored = |scale, zero| values.map(|v| store_float::<i16>(v, scale, zero).unwrap());
        assert_eq!(stored(1.0, 0.0), [0, 1, 2, 0, 0, -1, 100]);
        assert_eq!(stored(1.0, 1.0), [0, 1, 2, -1, -2, -3, 100]);
        assert_eq!(stored(0.5, 0.0), [1, 3, 5, -1, -1, -3, 202]);
        assert_eq!(stored(-1.0, 0.0), [-1, -2, -3, 0, 1, 2, -101]);
    }

    #[test]
    fn values_just_out_of_range_fit_as_in_cfitsio() {
        let unscaled = |v| store_float::<u8>(v, 1.0, 0.0);
        assert_eq!(unscaled(255.48), Some(255));
        assert_eq!(unscaled(255.495), None);
        assert_eq!(unscaled(-0.48), Some(0));
        assert_eq!(unscaled(-0.5), None);
        assert_eq!(unscaled(f64::NAN), None);
        assert_eq!(unscaled(f64::INFINITY), None);
        assert_eq!(store_float::<i16>(65_535.48, 1.0, 32_768.0), Some(i16::MAX));
        assert_eq!(store_float::<i16>(65_535.495, 1.0, 32_768.0), None);
        assert_eq!(store_float::<i64>(2f64.powi(63), 1.0, 0.0), None);
        assert_eq!(store_float::<i64>(-2f64.powi(63), 1.0, 0.0), Some(i64::MIN));
    }

    #[test]
    fn u64s_keep_their_low_digits() {
        let stored =
            |v: f64| store_float::<i64>(v, 1.0, 2f64.powi(63)).map(|v| (v as u64) ^ (1 << 63));
        for (value, expected) in [
            (0.6, 0),
            (1.5, 1),
            (100.9, 100),
            (-0.4, 0),
            (1e19, 10u64.pow(19)),
        ] {
            assert_eq!(stored(value), Some(expected), "{value}");
        }
        assert_eq!(stored(-0.5), None);
        assert_eq!(stored(2f64.powi(64)), None);
    }
}
