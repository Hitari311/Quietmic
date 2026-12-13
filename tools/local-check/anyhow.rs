//! Local shim of anyhow (subset).
use std::fmt;
pub struct Error { msg: String, causes: Vec<String> }
impl Error {
    pub fn msg<M: fmt::Display>(m: M) -> Self { Error { msg: m.to_string(), causes: vec![] } }
    fn wrap<C: fmt::Display>(self, c: C) -> Self { let mut causes = vec![self.msg]; causes.extend(self.causes); Error { msg: c.to_string(), causes } }
}
impl<E: std::error::Error + Send + Sync + 'static> From<E> for Error { fn from(e: E) -> Self { Error::msg(e) } }
impl fmt::Display for Error { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, "{}", self.msg)?; if f.alternate() { for c in &self.causes { write!(f, ": {c}")?; } } Ok(()) } }
impl fmt::Debug for Error { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, "{:#}", self) } }
pub type Result<T, E = Error> = std::result::Result<T, E>;
pub trait Context<T, E> {
    fn context<C: fmt::Display + Send + Sync + 'static>(self, c: C) -> Result<T, Error>;
    fn with_context<C: fmt::Display + Send + Sync + 'static, F: FnOnce() -> C>(self, f: F) -> Result<T, Error>;
}
impl<T, E: Into<Error>> Context<T, E> for std::result::Result<T, E> {
    fn context<C: fmt::Display + Send + Sync + 'static>(self, c: C) -> Result<T, Error> { self.map_err(|e| e.into().wrap(c)) }
    fn with_context<C: fmt::Display + Send + Sync + 'static, F: FnOnce() -> C>(self, f: F) -> Result<T, Error> { self.map_err(|e| e.into().wrap(f())) }
}
impl<T> Context<T, ()> for Option<T> {
    fn context<C: fmt::Display + Send + Sync + 'static>(self, c: C) -> Result<T, Error> { self.ok_or_else(|| Error::msg(c)) }
    fn with_context<C: fmt::Display + Send + Sync + 'static, F: FnOnce() -> C>(self, f: F) -> Result<T, Error> { self.ok_or_else(|| Error::msg(f())) }
}
#[macro_export] macro_rules! anyhow { ($($t:tt)*) => { $crate::Error::msg(format!($($t)*)) } }
#[macro_export] macro_rules! bail { ($($t:tt)*) => { return Err($crate::anyhow!($($t)*)) } }
#[macro_export] macro_rules! ensure { ($c:expr, $($t:tt)*) => { if !$c { return Err($crate::anyhow!($($t)*)) } } }
