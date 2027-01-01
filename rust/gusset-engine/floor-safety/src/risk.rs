//! Risk scores and thresholds: finite numbers in `[0, 1]`, nothing else.

/// Accepts a finite number in `[0, 1]`.
///
/// A percentage (`75` for `0.75`) is refused, not scaled: a threshold of 75
/// would be one that no score can reach. NaN fails the range test, because
/// every comparison with it is false.
pub fn validate_unit(value: f64, what: &'static str) -> Result<(), String> {
    if (0.0..=1.0).contains(&value) {
        Ok(())
    } else {
        Err(format!("{what} is not a finite number in [0, 1]"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_closed_unit_interval_is_valid() {
        for ok in [0.0, -0.0, f64::MIN_POSITIVE, 0.5, 1.0] {
            assert!(validate_unit(ok, "x").is_ok(), "{ok}");
        }
        for bad in [
            f64::NAN,
            -f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -f64::MIN_POSITIVE,
            1.0 + f64::EPSILON,
            75.0,
            f64::MAX,
        ] {
            assert!(validate_unit(bad, "x").is_err(), "{bad}");
        }
    }
}
