//! CPython float arithmetic that ports must reproduce bit for bit.

/// Python 3.12+ `sum()` over floats: Neumaier-compensated, so it can differ from a plain fold by an ULP.
pub fn py_sum(values: impl IntoIterator<Item = f64>) -> f64 {
    let mut values = values.into_iter();
    let Some(first) = values.next() else { return 0.0 };
    let mut total = 0.0 + first;
    let mut c = 0.0;
    for x in values {
        let t = total + x;
        c += if total.abs() >= x.abs() { (total - t) + x } else { (x - t) + total };
        total = t;
    }
    if c != 0.0 && c.is_finite() { total + c } else { total }
}

#[cfg(test)]
mod tests {
    use super::py_sum;

    // Expected values are CPython 3.12 `sum(...)` results.
    #[test]
    fn matches_cpython_312_sum() {
        assert_eq!(py_sum([0.1; 10]), 1.0);
        assert_eq!(py_sum([1e100, 1.0, -1e100]), 1.0);
        assert_eq!(py_sum([0.1, 0.2, 0.3]), 0.6);
        assert_eq!(py_sum([-0.0]).to_bits(), 0.0f64.to_bits());
        assert_eq!(py_sum(std::iter::empty()), 0.0);
    }
}
