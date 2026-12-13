//! Local shim of rtrb (mutex-based, same API subset).
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::fmt;
struct Inner<T> { q: VecDeque<T>, cap: usize }
pub struct RingBuffer<T>(std::marker::PhantomData<T>);
pub struct Producer<T> { i: Arc<Mutex<Inner<T>>> }
pub struct Consumer<T> { i: Arc<Mutex<Inner<T>>> }
#[derive(Debug)] pub struct PushError<T>(pub T);
#[derive(Debug)] pub struct PopError;
#[derive(Debug)] pub struct ChunkError;
impl fmt::Display for ChunkError { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("chunk") } }
impl<T: Copy + Default> RingBuffer<T> {
    pub fn new(cap: usize) -> (Producer<T>, Consumer<T>) { let i = Arc::new(Mutex::new(Inner { q: VecDeque::with_capacity(cap), cap })); (Producer { i: i.clone() }, Consumer { i }) }
}
impl<T: Copy + Default> Producer<T> {
    pub fn push(&mut self, v: T) -> Result<(), PushError<T>> { let mut g = self.i.lock().unwrap(); if g.q.len() >= g.cap { return Err(PushError(v)) } g.q.push_back(v); Ok(()) }
    pub fn slots(&self) -> usize { let g = self.i.lock().unwrap(); g.cap - g.q.len() }
    pub fn write_chunk(&mut self, n: usize) -> Result<WriteChunk<'_, T>, ChunkError> { if n > self.slots() { return Err(ChunkError) } Ok(WriteChunk { p: self, buf: vec![T::default(); n] }) }
    pub fn is_abandoned(&self) -> bool { Arc::strong_count(&self.i) < 2 }
}
impl<T: Copy + Default> Consumer<T> {
    pub fn pop(&mut self) -> Result<T, PopError> { self.i.lock().unwrap().q.pop_front().ok_or(PopError) }
    pub fn slots(&self) -> usize { self.i.lock().unwrap().q.len() }
    pub fn read_chunk(&mut self, n: usize) -> Result<ReadChunk<'_, T>, ChunkError> { let g = self.i.lock().unwrap(); if n > g.q.len() { return Err(ChunkError) } let buf: Vec<T> = g.q.iter().take(n).copied().collect(); drop(g); Ok(ReadChunk { c: self, buf }) }
    pub fn is_abandoned(&self) -> bool { Arc::strong_count(&self.i) < 2 }
}
pub struct WriteChunk<'a, T> { p: &'a mut Producer<T>, buf: Vec<T> }
impl<'a, T: Copy> WriteChunk<'a, T> {
    pub fn as_mut_slices(&mut self) -> (&mut [T], &mut [T]) { (&mut self.buf[..], &mut []) }
    pub fn commit_all(self) { let mut g = self.p.i.lock().unwrap(); g.q.extend(self.buf.iter().copied()); }
}
pub struct ReadChunk<'a, T> { c: &'a mut Consumer<T>, buf: Vec<T> }
impl<'a, T> ReadChunk<'a, T> {
    pub fn as_slices(&self) -> (&[T], &[T]) { (&self.buf[..], &[]) }
    pub fn commit_all(self) { let mut g = self.c.i.lock().unwrap(); let n = self.buf.len(); g.q.drain(..n); }
}
