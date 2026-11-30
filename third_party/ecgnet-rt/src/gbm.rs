//! Boosted-tree baseline exported by `ecgnet.export_baseline`: LightGBM trees (binary objective) over the 49 hand
//! features of a window with their causal context (bench.causal_context: the window, means over the last 6 and 30
//! windows, last-6 mean minus the mean of windows 30 to 180 back), probability = sigmoid(sum of reached leaves).

use crate::features::{Features, F};
use crate::json::Json;
use crate::npz::read_npz;
use crate::Error;

pub const N_CTX: usize = 4 * F;
const SPAN_S: usize = 6;
const SPAN_L: usize = 30;
const BASE_LO: usize = 30;
const BASE_HI: usize = 180;

pub struct Trees {
    pub name: String,
    feature: Vec<u16>,
    threshold: Vec<f64>,
    left: Vec<i32>,
    right: Vec<i32>,
    /// bit 0 default_left, bits 1-2 missing type (0 none, 1 zero, 2 NaN)
    flags: Vec<u8>,
    leaf: Vec<f64>,
    node0: Vec<u32>,
    leaf0: Vec<u32>,
}

impl Trees {
    pub fn n_trees(&self) -> usize {
        self.node0.len() - 1
    }
    pub fn n_nodes(&self) -> usize {
        self.feature.len()
    }
    /// Raw score (sum of leaves) of one input row.
    pub fn raw(&self, x: &[f32]) -> f64 {
        let mut s = 0.0;
        for t in 0..self.n_trees() {
            let (n0, n1, l0) = (self.node0[t] as usize, self.node0[t + 1] as usize, self.leaf0[t] as usize);
            if n0 == n1 {
                s += self.leaf[l0];
                continue;
            }
            let mut i = n0;
            loop {
                let mut v = x[self.feature[i] as usize] as f64;
                let fl = self.flags[i];
                let mt = (fl >> 1) & 3;
                if v.is_nan() && mt != 2 {
                    v = 0.0;
                }
                let go_left = if (mt == 1 && v.abs() <= 1e-35) || (mt == 2 && v.is_nan()) {
                    fl & 1 != 0
                } else {
                    v <= self.threshold[i]
                };
                let c = if go_left { self.left[i] } else { self.right[i] };
                if c < 0 {
                    s += self.leaf[l0 + (-c - 1) as usize];
                    break;
                }
                i = n0 + c as usize;
            }
        }
        s
    }
    pub fn prob(&self, x: &[f32]) -> f64 {
        1.0 / (1.0 + (-self.raw(x)).exp())
    }
}

pub struct Gbm {
    pub heads: Vec<Trees>,
    pub meta: Json,
    pub meta_json: String,
}

impl Gbm {
    pub fn from_npz(bytes: &[u8]) -> Result<Gbm, Error> {
        let mut a = read_npz(bytes)?;
        let js = a
            .remove("meta")
            .and_then(|m| m.as_str().map(|s| s.to_string()))
            .ok_or_else(|| Error::Format("tree model has no meta".into()))?;
        let meta = Json::parse(&js)?;
        if meta.get("format").and_then(|v| v.str()) != Some("ecgnet-gbm") {
            return Err(Error::Format("not an ecgnet-gbm file".into()));
        }
        let names: Vec<String> = meta
            .get("heads")
            .and_then(|v| v.arr())
            .map(|v| v.iter().filter_map(|x| x.str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let mut heads = Vec::new();
        for h in names {
            let mut g = |k: &str| a.remove(&format!("{h}.{k}")).ok_or_else(|| Error::Format(format!("missing {h}.{k}")));
            let feature = g("feature")?.to_i64()?;
            if feature.iter().any(|&f| f < 0 || f as usize >= N_CTX) {
                return Err(Error::Format("tree split on a column outside the context".into()));
            }
            let dl = g("default_left")?.to_i64()?;
            let mt = g("missing_type")?.to_i64()?;
            heads.push(Trees {
                feature: feature.iter().map(|&f| f as u16).collect(),
                threshold: g("threshold")?.to_f64()?,
                left: g("left")?.to_i64()?.iter().map(|&v| v as i32).collect(),
                right: g("right")?.to_i64()?.iter().map(|&v| v as i32).collect(),
                flags: dl.iter().zip(&mt).map(|(&d, &m)| (d as u8 & 1) | ((m as u8 & 3) << 1)).collect(),
                leaf: g("leaf_value")?.to_f64()?,
                node0: g("tree_node0")?.to_i64()?.iter().map(|&v| v as u32).collect(),
                leaf0: g("tree_leaf0")?.to_i64()?.iter().map(|&v| v as u32).collect(),
                name: h,
            });
        }
        Ok(Gbm { heads, meta, meta_json: js })
    }

    pub fn head(&self, name: &str) -> Option<usize> {
        self.heads.iter().position(|h| h.name == name)
    }

    /// Fixed alarm threshold of a head at a false-alarm rate ("1.0" or "0.2" per hour), on the smoothed probability.
    pub fn threshold(&self, head: &str, fa: &str) -> Option<f64> {
        self.meta.get("thresholds")?.get(head)?.get(fa)?.num()
    }
}

/// Causal context of a stream's feature vectors (bench.causal_context), constant memory: the running float64
/// prefix sums of the last 181 windows.
pub struct Context {
    ring: Vec<f64>, // (BASE_HI + 1) prefix vectors of F
    n: usize,       // windows pushed
    cur: [f64; F],
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    pub fn new() -> Context {
        Context { ring: vec![0.0; (BASE_HI + 1) * F], n: 0, cur: [0.0; F] }
    }
    pub fn reset(&mut self) {
        self.n = 0;
        self.cur = [0.0; F];
    }
    fn prefix(&self, k: usize) -> &[f64] {
        // prefix sum of the first k windows; valid for n - 180 <= k <= n
        let s = (k % (BASE_HI + 1)) * F;
        &self.ring[s..s + F]
    }
    /// Add window features (raw, NaN allowed) and write the 196 context inputs.
    pub fn push(&mut self, feat: &[f32; F], out: &mut [f32; N_CTX]) {
        if self.n == 0 {
            self.ring[..F].fill(0.0); // prefix 0
        }
        let mut x = [0f32; F];
        for i in 0..F {
            let v = feat[i];
            x[i] = if v.is_nan() { 0.0 } else if v.is_infinite() { if v > 0.0 { f32::MAX } else { f32::MIN } } else { v };
            self.cur[i] += x[i] as f64;
        }
        self.n += 1;
        let idx = self.n;
        let s = (idx % (BASE_HI + 1)) * F;
        self.ring[s..s + F].copy_from_slice(&self.cur);
        let tmean = |ctx: &Context, lo: usize, hi: usize, i: usize| -> f64 {
            let i1 = idx.saturating_sub(lo);
            let i0 = idx.saturating_sub(hi);
            (ctx.prefix(i1)[i] - ctx.prefix(i0)[i]) / ((i1 - i0).max(1)) as f64
        };
        for i in 0..F {
            out[i] = x[i];
            let m6 = tmean(self, 0, SPAN_S, i);
            out[F + i] = m6 as f32;
            out[2 * F + i] = tmean(self, 0, SPAN_L, i) as f32;
            out[3 * F + i] = (m6 - tmean(self, BASE_LO, BASE_HI, i)) as f32;
        }
    }
}

/// One stream through the tree baseline: features, context, probabilities per head.
pub struct GbmStream {
    pub feats: Features,
    pub ctx: Context,
    pub last_features: [f32; F],
    pub last_ctx: [f32; N_CTX],
}

impl Default for GbmStream {
    fn default() -> Self {
        Self::new()
    }
}

impl GbmStream {
    pub fn new() -> GbmStream {
        GbmStream { feats: Features::new(), ctx: Context::new(), last_features: [0.0; F], last_ctx: [0.0; N_CTX] }
    }
    pub fn reset(&mut self) {
        self.ctx.reset();
    }
    /// One window of raw samples (rounded to float16 here, as the store holds them): probabilities into `out`
    /// (one per head of `gbm`).
    pub fn push(&mut self, gbm: &Gbm, window: &[f32], out: &mut [f64]) {
        let mut w = [0f32; crate::features::WIN];
        for (d, &s) in w.iter_mut().zip(window) {
            *d = crate::f16::round_f16(s as f64);
        }
        self.push_rounded(gbm, &w, out);
    }
    pub fn push_rounded(&mut self, gbm: &Gbm, w: &[f32], out: &mut [f64]) {
        self.feats.compute(w, &mut self.last_features);
        let f = self.last_features;
        self.push_features(gbm, &f, out);
    }
    pub fn push_features(&mut self, gbm: &Gbm, f: &[f32; F], out: &mut [f64]) {
        self.last_features = *f;
        self.ctx.push(f, &mut self.last_ctx);
        for (o, h) in out.iter_mut().zip(&gbm.heads) {
            *o = h.prob(&self.last_ctx);
        }
    }
}
