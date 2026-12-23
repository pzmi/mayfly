//! Fixture: a test in a module, and an item a comment names.

fn twice(n: u32) -> u32 {
    mayfly_domain::double(n)
}

mod zero {
    use super::twice;

    #[test]
    fn should_keep_zero_when_doubled() {
        // given
        let n = 0;

        // when
        let doubled = twice(n);

        // then
        assert_eq!(doubled, 0);
    }
}
