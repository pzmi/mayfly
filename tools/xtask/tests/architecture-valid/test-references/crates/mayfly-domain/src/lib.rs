//! Fixture: every form of a reference to a test, each resolving.

/// Doubles `n`. Pinned by `tests::should_double_when_given_a_number`
/// and `tests/numbers.rs::zero::should_keep_zero_when_doubled` (its helper `tests/numbers.rs::twice`;
/// every `should_*` test of `tests/numbers.rs`).
pub fn double(n: u32) -> u32 {
    n * 2
}

#[cfg(test)]
mod tests {
    use super::double;

    #[test]
    fn should_double_when_given_a_number() {
        // given
        let n = 2;

        // when
        let doubled = double(n);

        // then
        assert_eq!(doubled, 4);
    }
}
