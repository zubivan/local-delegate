use calc::{eval, EvalError::*};

#[test]
fn values() {
    assert_eq!(eval("1 + 2 * 3"), Ok(7));
    assert_eq!(eval("(1 + 2) * 3"), Ok(9));
    assert_eq!(eval("10 - 4 - 3"), Ok(3));
    assert_eq!(eval("100 / 10 / 5"), Ok(2));
    assert_eq!(eval("-7 / 2"), Ok(-3));
    assert_eq!(eval("2*-3"), Ok(-6));
    assert_eq!(eval("--3"), Ok(3));
    assert_eq!(eval("  ( ( 42 ) )  "), Ok(42));
    assert_eq!(eval("-(2+3)*2"), Ok(-10));
}

#[test]
fn errors() {
    assert_eq!(eval("1/0"), Err(DivByZero));
    assert_eq!(eval("1/(2-2)"), Err(DivByZero));
    assert_eq!(eval("9223372036854775807 + 1"), Err(Overflow));
    assert_eq!(eval("99999999999999999999"), Err(Overflow));
    assert_eq!(eval("3037000500*3037000500"), Err(Overflow));
    assert_eq!(eval(""), Err(Unexpected(0)));
    assert_eq!(eval("1+"), Err(Unexpected(2)));
    assert_eq!(eval("(1+2"), Err(Unexpected(4)));
    assert_eq!(eval("1 + x"), Err(Unexpected(4)));
    assert_eq!(eval("1 2"), Err(Unexpected(2)));
    assert_eq!(eval("2)"), Err(Unexpected(1)));
}
