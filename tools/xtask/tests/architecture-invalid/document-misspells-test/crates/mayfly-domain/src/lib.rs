//! Fixture: a document that names a test behind a slash.

/// Doubles `n`. Pinned by `tests::should_double_when_given_a_number`.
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
