//! Fixture: another file, with another test.

#[test]
fn should_keep_zero_when_doubled() {
    // given
    let n = 0;

    // when
    let doubled = mayfly_domain::double(n);

    // then
    assert_eq!(doubled, 0);
}
