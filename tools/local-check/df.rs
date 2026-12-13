//! Local shim of deep_filter: NOT the model. A pure 1440-sample delay (the real model's
//! latency), so pipeline timing/buffering/alignment can be tested without the network.
pub mod tract {
    use ndarray::{ArrayView2, ArrayViewMut2};
    #[derive(Default)] pub struct DfParams;
    #[derive(Clone)]
    pub struct RuntimeParams { pub min_db_thresh: f32, pub max_db_erb_thresh: f32, pub max_db_df_thresh: f32, pub atten_lim_db: f32, pub post_filter: bool }
    impl RuntimeParams {
        pub fn default_with_ch(_ch: usize) -> Self { Self { min_db_thresh: -10.0, max_db_erb_thresh: 30.0, max_db_df_thresh: 20.0, atten_lim_db: 100.0, post_filter: false } }
        pub fn with_atten_lim(mut self, a: f32) -> Self { self.atten_lim_db = a; self }
        pub fn with_post_filter(mut self, _b: f32) -> Self { self.post_filter = true; self }
    }
    pub struct DfTract { pub hop_size: usize, line: std::collections::VecDeque<f32> }
    impl DfTract {
        pub fn new(_p: DfParams, _rp: &RuntimeParams) -> anyhow::Result<Self> { Ok(Self { hop_size: 480, line: std::iter::repeat(0.0).take(1440).collect() }) }
        pub fn set_atten_lim(&mut self, _a: f32) {}
        pub fn process(&mut self, i: ArrayView2<f32>, mut o: ArrayViewMut2<f32>) -> anyhow::Result<f32> {
            let inp = i.as_slice().unwrap(); let out = o.as_slice_mut().unwrap();
            for (x, y) in inp.iter().zip(out.iter_mut()) { self.line.push_back(*x); *y = self.line.pop_front().unwrap(); }
            Ok(20.0)
        }
    }
}
