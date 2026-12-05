//! Integer expression evaluator.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalError {
    DivByZero,
    Overflow,
    /// 0-based byte offset of the offending character (expr.len() for unexpected end).
    Unexpected(usize),
}

pub fn eval(expr: &str) -> Result<i64, EvalError> {
    let _ = expr;
    todo!()
}
