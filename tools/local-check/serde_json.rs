//! Local test shim: just enough of serde_json for updater.rs (Value, from_str, indexing).
use std::collections::BTreeMap;
use std::fmt;
#[derive(Debug, Clone, PartialEq)]
pub enum Value { Null, Bool(bool), Number(f64), String(String), Array(Vec<Value>), Object(BTreeMap<String, Value>) }
static NULL: Value = Value::Null;
#[derive(Debug)] pub struct Error(String);
impl fmt::Display for Error { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str(&self.0) } }
impl std::error::Error for Error {}
pub trait FromJson: Sized { fn from_value(v: Value) -> Result<Self, Error>; }
impl FromJson for Value { fn from_value(v: Value) -> Result<Self, Error> { Ok(v) } }
pub fn from_str<T: FromJson>(s: &str) -> Result<T, Error> {
    let mut p = P { b: s.as_bytes(), i: 0 };
    let v = p.value()?; p.ws();
    if p.i != p.b.len() { return Err(Error("trailing".into())); }
    T::from_value(v)
}
impl Value {
    pub fn as_str(&self) -> Option<&str> { if let Value::String(s) = self { Some(s) } else { None } }
    pub fn as_u64(&self) -> Option<u64> { if let Value::Number(n) = self { if *n >= 0.0 && n.fract() == 0.0 { return Some(*n as u64) } } None }
    pub fn as_array(&self) -> Option<&Vec<Value>> { if let Value::Array(a) = self { Some(a) } else { None } }
}
impl std::ops::Index<&str> for Value { type Output = Value; fn index(&self, k: &str) -> &Value { match self { Value::Object(m) => m.get(k).unwrap_or(&NULL), _ => &NULL } } }
impl std::ops::Index<usize> for Value { type Output = Value; fn index(&self, k: usize) -> &Value { match self { Value::Array(a) => a.get(k).unwrap_or(&NULL), _ => &NULL } } }
struct P<'a> { b: &'a [u8], i: usize }
impl<'a> P<'a> {
    fn ws(&mut self) { while self.i < self.b.len() && (self.b[self.i] as char).is_ascii_whitespace() { self.i += 1 } }
    fn err<T>(&self, m: &str) -> Result<T, Error> { Err(Error(format!("{m} at {}", self.i))) }
    fn value(&mut self) -> Result<Value, Error> {
        self.ws();
        match self.b.get(self.i) {
            Some(b'{') => { self.i += 1; let mut m = BTreeMap::new(); self.ws();
                if self.b.get(self.i) == Some(&b'}') { self.i += 1; return Ok(Value::Object(m)) }
                loop { self.ws(); let k = match self.value()? { Value::String(s) => s, _ => return self.err("key") }; self.ws();
                    if self.b.get(self.i) != Some(&b':') { return self.err(":") } self.i += 1;
                    let v = self.value()?; m.insert(k, v); self.ws();
                    match self.b.get(self.i) { Some(b',') => self.i += 1, Some(b'}') => { self.i += 1; return Ok(Value::Object(m)) } _ => return self.err("obj") } } }
            Some(b'[') => { self.i += 1; let mut a = Vec::new(); self.ws();
                if self.b.get(self.i) == Some(&b']') { self.i += 1; return Ok(Value::Array(a)) }
                loop { a.push(self.value()?); self.ws();
                    match self.b.get(self.i) { Some(b',') => self.i += 1, Some(b']') => { self.i += 1; return Ok(Value::Array(a)) } _ => return self.err("arr") } } }
            Some(b'"') => { self.i += 1; let mut s = String::new();
                loop { match self.b.get(self.i) { None => return self.err("str"),
                    Some(b'"') => { self.i += 1; return Ok(Value::String(s)) }
                    Some(b'\\') => { let c = self.b.get(self.i + 1).copied(); self.i += 2;
                        match c { Some(b'n') => s.push('\n'), Some(b't') => s.push('\t'), Some(b'r') => s.push('\r'), Some(b'b') => s.push('\u{8}'), Some(b'f') => s.push('\u{c}'),
                            Some(b'u') => { let h = std::str::from_utf8(&self.b[self.i..self.i + 4]).unwrap(); self.i += 4; s.push(char::from_u32(u32::from_str_radix(h, 16).unwrap()).unwrap_or('?')) }
                            Some(c) => s.push(c as char), None => return self.err("esc") } }
                    Some(_) => { let st = self.i; while self.i < self.b.len() && self.b[self.i] != b'"' && self.b[self.i] != b'\\' { self.i += 1 } s.push_str(std::str::from_utf8(&self.b[st..self.i]).unwrap()) } } } }
            Some(b't') if self.b[self.i..].starts_with(b"true") => { self.i += 4; Ok(Value::Bool(true)) }
            Some(b'f') if self.b[self.i..].starts_with(b"false") => { self.i += 5; Ok(Value::Bool(false)) }
            Some(b'n') if self.b[self.i..].starts_with(b"null") => { self.i += 4; Ok(Value::Null) }
            Some(_) => { let st = self.i; while self.i < self.b.len() && b"+-0123456789.eE".contains(&self.b[self.i]) { self.i += 1 }
                std::str::from_utf8(&self.b[st..self.i]).unwrap().parse().map(Value::Number).or_else(|_| self.err("num")) }
            None => self.err("eof"),
        }
    }
}
