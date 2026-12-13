//! Local shim of ndarray (2-D views over slices only).
use std::fmt;
#[derive(Debug)] pub struct ShapeError;
impl fmt::Display for ShapeError { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("shape error") } }
impl std::error::Error for ShapeError {}
pub struct ArrayView2<'a, T> { data: &'a [T] }
pub struct ArrayViewMut2<'a, T> { data: &'a mut [T] }
impl<'a, T> ArrayView2<'a, T> {
    pub fn from_shape(sh: (usize, usize), d: &'a [T]) -> Result<Self, ShapeError> { if sh.0 * sh.1 == d.len() { Ok(Self { data: d }) } else { Err(ShapeError) } }
    pub fn as_slice(&self) -> Option<&[T]> { Some(self.data) }
}
impl<'a, T> ArrayViewMut2<'a, T> {
    pub fn from_shape(sh: (usize, usize), d: &'a mut [T]) -> Result<Self, ShapeError> { if sh.0 * sh.1 == d.len() { Ok(Self { data: d }) } else { Err(ShapeError) } }
    pub fn as_slice_mut(&mut self) -> Option<&mut [T]> { Some(self.data) }
}
