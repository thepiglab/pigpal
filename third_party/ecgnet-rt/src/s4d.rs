//! Causal S4D window encoder (`ecgnet.model.Encoder` with backbone "s4", not bidirectional, no chunking) from an
//! "ecgnet-encoder" bundle, one lead.
//!
//! Per window of `win` samples (float16-rounded, NaN = missing): the causal per-patch normalisation of
//! `normalize_causal`, the causal CNN stem (`CausalStem`: conv kernel 2 s1 / stride s1 on z left-padded by s1, GELU,
//! conv kernel 2 s2 / stride s2 left-padded by s2, s1 s2 = patch), tokens t = stem (1 + lead_gain) + lead + scale(log
//! spread), then `S4Block`s (pre-norm S4D mixer -> GELU -> GLU output mixing, then an MLP) and a final layer norm; the
//! embedding is the mean of the outputs over the window's tokens.
//!
//! The S4D layer is run as its recurrence: per channel h and complex mode n, s_t = Ab s_{t-1} + u_t (zero initial
//! state), y_t = Re(sum_n Cp s_t) + D u_t, with Ab = exp(dt A) and Cp = 2 C' precomputed by the exporter.
//!
//! One implementation serves both paths: tokens are processed in batches (all matrix multiplies batched over the
//! tokens of the batch, the recurrence vectorised over channels), carrying the state between batches. The window path
//! is one batch of all tokens of the window; the streaming path ([`S4dStream`]) takes samples in chunks of any length
//! and runs each token as soon as its patch is complete (tokens completed by the same push share one batch, up to the
//! scratch capacity). Every token sees exactly the same arithmetic in both, so they agree to the last bit when the
//! matrix multiplies are row-independent (the packed kernels are).

use std::collections::HashMap;

use crate::f16::round_f16_f32;
use crate::json::Json;
use crate::kernels::{exp_slice, gelu, layer_norm, Linear};
use crate::model::{lin, take, us, Meta, N_LEAD_IDS};
use crate::npz::Array;
use crate::Error;

/// Channels per vector group of the recurrence (four 4-lane vectors).
const G: usize = 16;

struct Ssm {
    /// per group of 16 channels and per mode, 64 floats: Re Ab [16], Im Ab [16], Re Cp [16], Im Cp [16]
    coef: Vec<f32>,
    dskip: Vec<f32>,
}

struct Mlp {
    n2g: Vec<f32>,
    n2b: Vec<f32>,
    fc1: Linear,
    fc2: Linear,
}

struct S4Block {
    n1g: Vec<f32>,
    n1b: Vec<f32>,
    ssm: Ssm,
    mix: Linear,
    mlp: Option<Mlp>,
}

pub struct S4dEncoder {
    pub d: usize,
    pub patch: usize,
    pub win: usize,
    pub n_patch: usize,
    /// complex modes per channel (s4_state / 2)
    pub modes: usize,
    pub mlp_hidden: usize,
    s1: usize,
    s2: usize,
    c: usize,
    c1: Linear,
    c2: Linear,
    lead: Vec<f32>,
    /// 1 + lead_gain, per lead id (all ones without FiLM)
    gain1: Vec<f32>,
    scale_w: Vec<f32>,
    scale_b: Vec<f32>,
    blocks: Vec<S4Block>,
    ng: Vec<f32>,
    nb: Vec<f32>,
}

/// Refuses S4-family configurations this runtime does not implement.
pub(crate) fn check_cfg(ec: &Json) -> Result<(), Error> {
    let bidir = ec.get("bidir").and_then(|v| v.num()).unwrap_or(0.0) != 0.0;
    let chunk = ec.get("chunk").and_then(|v| v.str()).unwrap_or("none");
    if bidir || chunk != "none" {
        return Err(Error::Format(format!("s4 encoder with bidir {bidir} / chunk {chunk}: only causal, unchunked")));
    }
    Ok(())
}

impl S4dEncoder {
    /// The encoder weights (prefix "enc.") of an S4D bundle.
    pub(crate) fn load(a: &mut HashMap<String, Array>, ec: &Json, meta: &Meta) -> Result<S4dEncoder, Error> {
        check_cfg(ec)?;
        let (d, patch, mh) = (meta.d, meta.patch, meta.mlp_hidden);
        if d % G != 0 || meta.win % patch != 0 {
            return Err(Error::Format(format!("s4 encoder: d {d} must be a multiple of {G}, win of patch")));
        }
        let modes = us(ec, "s4_state")? / 2;
        let s1 = if patch % 5 == 0 { 5 } else if patch % 2 == 0 { 2 } else { 1 };
        let s2 = patch / s1;
        let c = (d / 4).max(16);
        let c1w = take(a, "enc.stem.c1.weight", &[c, 1, 2 * s1])?;
        let c1b = take(a, "enc.stem.c1.bias", &[c])?;
        let c2w = take(a, "enc.stem.c2.weight", &[d, c, 2 * s2])?;
        let c2b = take(a, "enc.stem.c2.bias", &[d])?;
        // torch [out, in channel, tap] -> [out, tap, in channel]: the input of one output step is then 2 s2 rows
        // of the first convolution's [time, channel] output, contiguous
        let k2 = 2 * s2;
        let mut w2 = vec![0f32; d * k2 * c];
        for o in 0..d {
            for ch in 0..c {
                for j in 0..k2 {
                    w2[(o * k2 + j) * c + ch] = c2w[(o * c + ch) * k2 + j];
                }
            }
        }
        let gain = if a.contains_key("enc.lead_gain.weight") {
            take(a, "enc.lead_gain.weight", &[N_LEAD_IDS, d])?
        } else {
            vec![0f32; N_LEAD_IDS * d]
        };
        let mlp = ec.get("mlp").and_then(|v| v.num()).unwrap_or(4.0) != 0.0;
        let blocks = (0..meta.depth)
            .map(|i| {
                let p = format!("enc.blocks.{i}");
                let ab = take(a, &format!("{p}.ssm.Ab"), &[d, modes, 2])?;
                let cp = take(a, &format!("{p}.ssm.Cp"), &[d, modes, 2])?;
                let mut coef = vec![0f32; d * modes * 4];
                for h in 0..d {
                    let (g, l) = (h / G, h % G);
                    for n in 0..modes {
                        let base = (g * modes + n) * 4 * G + l;
                        coef[base] = ab[(h * modes + n) * 2];
                        coef[base + G] = ab[(h * modes + n) * 2 + 1];
                        coef[base + 2 * G] = cp[(h * modes + n) * 2];
                        coef[base + 3 * G] = cp[(h * modes + n) * 2 + 1];
                    }
                }
                Ok(S4Block {
                    n1g: take(a, &format!("{p}.n1.weight"), &[d])?,
                    n1b: take(a, &format!("{p}.n1.bias"), &[d])?,
                    ssm: Ssm { coef, dskip: take(a, &format!("{p}.ssm.D"), &[d])? },
                    mix: lin(a, &format!("{p}.mix"), 2 * d, d, true)?,
                    mlp: if mlp {
                        Some(Mlp {
                            n2g: take(a, &format!("{p}.n2.weight"), &[d])?,
                            n2b: take(a, &format!("{p}.n2.bias"), &[d])?,
                            fc1: lin(a, &format!("{p}.fc1"), mh, d, true)?,
                            fc2: lin(a, &format!("{p}.fc2"), d, mh, true)?,
                        })
                    } else {
                        None
                    },
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(S4dEncoder {
            d,
            patch,
            win: meta.win,
            n_patch: meta.win / patch,
            modes,
            mlp_hidden: mh,
            s1,
            s2,
            c,
            c1: Linear::new(&c1w, Some(&c1b), c, 2 * s1),
            c2: Linear::new(&w2, Some(&c2b), d, k2 * c),
            lead: take(a, "enc.lead.weight", &[N_LEAD_IDS, d])?,
            gain1: gain.iter().map(|&g| 1.0 + g).collect(),
            scale_w: take(a, "enc.scale.weight", &[d, 1])?,
            scale_b: take(a, "enc.scale.bias", &[d])?,
            blocks,
            ng: take(a, "enc.norm.weight", &[d])?,
            nb: take(a, "enc.norm.bias", &[d])?,
        })
    }

    pub fn n_params(&self) -> usize {
        let mut n = self.c1.n_params() + self.c2.n_params() + 2 * self.lead.len() + 4 * self.d;
        for b in &self.blocks {
            n += 2 * self.d + b.ssm.coef.len() + self.d + b.mix.n_params();
            if let Some(m) = &b.mlp {
                n += 2 * self.d + m.fc1.n_params() + m.fc2.n_params();
            }
        }
        n
    }

    /// Scratch for batches of up to `cap` tokens (the window path uses `n_patch`).
    pub fn scratch(&self, cap: usize) -> S4dScratch {
        let (d, c, cap) = (self.d, self.c, cap.max(1));
        let mh = if self.blocks.iter().any(|b| b.mlp.is_some()) { self.mlp_hidden } else { 0 };
        S4dScratch {
            cap,
            ssm: vec![0.0; self.blocks.len() * d * self.modes * 2],
            sums: [0.0; 3],
            raw: vec![0.0; self.patch],
            nraw: 0,
            tok: 0,
            kb: 0,
            pool: vec![0.0; d],
            emb: vec![0.0; d],
            z: vec![0.0; self.s1 + self.patch * cap],
            ls: vec![0.0; cap],
            col: vec![0.0; cap * (2 * self.s2 * c).max(2 * self.s1 * self.s2)],
            h1: vec![0.0; (self.s2 + self.s2 * cap) * c],
            x: vec![0.0; cap * d],
            h: vec![0.0; cap * d],
            y: vec![0.0; cap * d],
            a: vec![0.0; cap * 2 * d],
            e: vec![0.0; cap * d],
            m: vec![0.0; cap * mh],
        }
    }

    /// Start a new window (zero state).
    pub fn reset(&self, sc: &mut S4dScratch) {
        sc.ssm.fill(0.0);
        sc.sums = [0.0; 3];
        sc.nraw = 0;
        sc.tok = 0;
        sc.kb = 0;
        sc.pool.fill(0.0);
        sc.z[..self.s1].fill(0.0);
        sc.h1[..self.s2 * self.c].fill(0.0);
    }

    /// Embedding [d] of one window (`win` raw samples, rounded to float16 here, NaN = missing) of lead `lid`.
    pub fn embed(&self, sc: &mut S4dScratch, lid: usize, window: &[f32], out: &mut [f32]) {
        assert!(window.len() == self.win && out.len() == self.d, "window length / output size");
        self.reset(sc);
        self.push(sc, lid, window, |ev| {
            if let S4dEvent::Window { emb } = ev {
                out.copy_from_slice(emb);
            }
        });
    }

    /// Feed raw samples (any number; rounded to float16 here, NaN = missing) of lead `lid`. Every token is emitted
    /// once its patch is complete (before this returns), every window's pooled embedding after its last token; the
    /// state then restarts for the next window.
    pub fn push<F: FnMut(S4dEvent)>(&self, sc: &mut S4dScratch, lid: usize, x: &[f32], mut emit: F) {
        assert!(lid < N_LEAD_IDS, "lead id");
        let patch = self.patch;
        for &v in x {
            sc.raw[sc.nraw] = round_f16_f32(v);
            sc.nraw += 1;
            if sc.nraw < patch {
                continue;
            }
            sc.nraw = 0;
            self.normalise_patch(sc);
            if sc.kb == sc.cap || sc.tok + sc.kb == self.n_patch {
                self.run_batch(sc, lid, &mut emit);
            }
        }
        if sc.kb > 0 {
            self.run_batch(sc, lid, &mut emit);
        }
    }

    /// normalize_causal for the completed patch in `raw`: z into batch slot kb, log-spread into ls[kb]
    /// (float32 sums in the order of the window form).
    fn normalise_patch(&self, sc: &mut S4dScratch) {
        let (mut a1, mut a2, mut an) = (0f32, 0f32, 0f32);
        for &v in &sc.raw {
            if !v.is_nan() {
                a1 += v;
                a2 += v * v;
                an += 1.0;
            }
        }
        sc.sums[0] += a1;
        sc.sums[1] += a2;
        sc.sums[2] += an;
        let n = sc.sums[2].max(1.0);
        let mu = sc.sums[0] / n;
        let s = (sc.sums[1] / n - mu * mu).max(0.0).sqrt();
        let den = s.max(2e-2);
        let o = self.s1 + sc.kb * self.patch;
        for (k, &v) in sc.raw.iter().enumerate() {
            sc.z[o + k] = if v.is_nan() { 0.0 } else { ((v - mu) / den).clamp(-12.0, 12.0) };
        }
        sc.ls[sc.kb] = s.max(2e-3).ln();
        sc.kb += 1;
    }

    fn run_batch<F: FnMut(S4dEvent)>(&self, sc: &mut S4dScratch, lid: usize, emit: &mut F) {
        let k = sc.kb;
        let (d, c, s1, s2, patch) = (self.d, self.c, self.s1, self.s2, self.patch);
        let n = k * d;
        // stem: first convolution on [s1 carried samples | k patches], GELU, second on [s2 carried rows | 2 s2 k rows]
        // (the overlapping input rows are copied out, im2col, since BLAS takes no row stride below the row length)
        let (k1, k2) = (2 * s1, 2 * s2 * c);
        for q in 0..s2 * k {
            sc.col[q * k1..(q + 1) * k1].copy_from_slice(&sc.z[q * s1..q * s1 + k1]);
        }
        self.c1.forward(&sc.col, k1, s2 * k, &mut sc.h1[s2 * c..], c, false);
        gelu(&mut sc.h1[s2 * c..(s2 + s2 * k) * c]);
        for r in 0..k {
            sc.col[r * k2..(r + 1) * k2].copy_from_slice(&sc.h1[r * s2 * c..r * s2 * c + k2]);
        }
        self.c2.forward(&sc.col, k2, k, &mut sc.x, d, false);
        sc.z.copy_within(patch * k..patch * k + s1, 0);
        sc.h1.copy_within(s2 * k * c..(s2 * k + s2) * c, 0);
        // tokens
        let lead = &self.lead[lid * d..(lid + 1) * d];
        let g1 = &self.gain1[lid * d..(lid + 1) * d];
        for r in 0..k {
            let ls = sc.ls[r];
            let row = &mut sc.x[r * d..(r + 1) * d];
            for ch in 0..d {
                row[ch] = (row[ch] * g1[ch] + lead[ch]) + (ls * self.scale_w[ch] + self.scale_b[ch]);
            }
        }
        // blocks
        let per = d * self.modes * 2;
        for (bi, b) in self.blocks.iter().enumerate() {
            layer_norm(&sc.x[..n], &mut sc.h[..n], d, &b.n1g, &b.n1b);
            ssm_scan(&b.ssm, self.modes, &mut sc.ssm[bi * per..(bi + 1) * per], &sc.h[..n], &mut sc.y[..n], k, d);
            gelu(&mut sc.y[..n]);
            b.mix.forward(&sc.y, d, k, &mut sc.a, 2 * d, false);
            for r in 0..k {
                let gate = &sc.a[r * 2 * d + d..(r + 1) * 2 * d];
                let e = &mut sc.e[r * d..(r + 1) * d];
                for ch in 0..d {
                    e[ch] = -gate[ch];
                }
            }
            exp_slice(&mut sc.e[..n]);
            for r in 0..k {
                let val = &sc.a[r * 2 * d..r * 2 * d + d];
                let e = &sc.e[r * d..(r + 1) * d];
                let row = &mut sc.x[r * d..(r + 1) * d];
                for ch in 0..d {
                    row[ch] += val[ch] * (1.0 / (1.0 + e[ch]));
                }
            }
            if let Some(m) = &b.mlp {
                let mh = self.mlp_hidden;
                layer_norm(&sc.x[..n], &mut sc.h[..n], d, &m.n2g, &m.n2b);
                m.fc1.forward(&sc.h, d, k, &mut sc.m, mh, false);
                gelu(&mut sc.m[..k * mh]);
                m.fc2.forward(&sc.m, mh, k, &mut sc.x, d, true);
            }
        }
        layer_norm(&sc.x[..n], &mut sc.h[..n], d, &self.ng, &self.nb);
        for r in 0..k {
            let row = &sc.h[r * d..(r + 1) * d];
            for ch in 0..d {
                sc.pool[ch] += row[ch] as f64;
            }
            emit(S4dEvent::Token { index: sc.tok + r, out: row });
        }
        sc.tok += k;
        sc.kb = 0;
        if sc.tok == self.n_patch {
            for ch in 0..d {
                sc.emb[ch] = (sc.pool[ch] / self.n_patch as f64) as f32;
            }
            emit(S4dEvent::Window { emb: &sc.emb });
            self.reset(sc);
        }
    }
}

/// What [`S4dEncoder::push`] emits.
pub enum S4dEvent<'a> {
    /// final output [d] of token `index` (0-based within its window)
    Token { index: usize, out: &'a [f32] },
    /// pooled embedding [d] of a completed window
    Window { emb: &'a [f32] },
}

/// State and working memory of the S4D encoder. The state proper (what is carried between tokens) is the S4D
/// states, the running normalisation sums, the incomplete patch, the stem's carried samples and rows, and the
/// pooled sum; the rest is per-batch working memory (sized by the batch capacity).
pub struct S4dScratch {
    cap: usize,
    ssm: Vec<f32>,
    sums: [f32; 3],
    raw: Vec<f32>,
    nraw: usize,
    tok: usize,
    kb: usize,
    pool: Vec<f64>,
    emb: Vec<f32>,
    z: Vec<f32>,
    ls: Vec<f32>,
    col: Vec<f32>,
    h1: Vec<f32>,
    x: Vec<f32>,
    h: Vec<f32>,
    y: Vec<f32>,
    a: Vec<f32>,
    e: Vec<f32>,
    m: Vec<f32>,
}

impl S4dScratch {
    /// Bytes of the carried state (S4D states, sums, partial patch, stem overlap, pooled sum).
    pub fn state_bytes(&self, enc: &S4dEncoder) -> usize {
        4 * (self.ssm.len() + 3 + self.raw.len() + enc.s1 + enc.s2 * enc.c) + 8 * self.pool.len() + 3 * 8
    }
    /// Bytes of everything (state and per-batch working memory).
    pub fn bytes(&self) -> usize {
        4 * (self.ssm.len() + 3 + self.raw.len() + self.emb.len() + self.z.len() + self.ls.len() + self.col.len() + self.h1.len()
            + self.x.len() + self.h.len() + self.y.len() + self.a.len() + self.e.len() + self.m.len())
            + 8 * self.pool.len()
            + 4 * 8
    }
    pub fn capacity(&self) -> usize {
        self.cap
    }
}

/// Token-by-token streaming of one lead: push raw samples in chunks of any length.
pub struct S4dStream<'m> {
    pub enc: &'m S4dEncoder,
    pub lid: usize,
    pub sc: S4dScratch,
}

impl<'m> S4dStream<'m> {
    /// `cap`: most tokens run as one batch when a push completes several (1 = strictly one at a time).
    pub fn new(enc: &'m S4dEncoder, lid: usize, cap: usize) -> S4dStream<'m> {
        S4dStream { enc, lid, sc: enc.scratch(cap) }
    }
    pub fn reset(&mut self) {
        self.enc.reset(&mut self.sc);
    }
    pub fn push<F: FnMut(S4dEvent)>(&mut self, x: &[f32], emit: F) {
        self.enc.push(&mut self.sc, self.lid, x, emit);
    }
    pub fn state_bytes(&self) -> usize {
        self.sc.state_bytes(self.enc)
    }
}

/// S4D over k time steps of u [k x d] into y [k x d], state (per group of 16 channels and mode: Re [16], Im [16])
/// carried in and out.
fn ssm_scan(s: &Ssm, modes: usize, state: &mut [f32], u: &[f32], y: &mut [f32], k: usize, d: usize) {
    for t in 0..k {
        for ch in 0..d {
            y[t * d + ch] = s.dskip[ch] * u[t * d + ch];
        }
    }
    assert!(d % G == 0, "S4D channels must be a multiple of {G}");
    assert!(u.len() >= k * d && y.len() >= k * d && state.len() >= d * modes * 2 && s.coef.len() >= d * modes * 4);
    for g in 0..d / G {
        for n in 0..modes {
            let cf = &s.coef[(g * modes + n) * 4 * G..(g * modes + n + 1) * 4 * G];
            let st = &mut state[(g * modes + n) * 2 * G..(g * modes + n + 1) * 2 * G];
            // SAFETY: the bounds of cf, st (exact slices) and of u, y (k rows of d from column g*16) are checked
            unsafe { v4::scan16(cf.as_ptr(), st.as_mut_ptr(), u.as_ptr().add(g * G), y.as_mut_ptr().add(g * G), k, d) }
        }
    }
}

/// Four-lane vectors (NEON with fused multiply-add on aarch64, SIMD128 on wasm32 with simd128, arrays elsewhere)
/// and the 16-channel, one-mode recurrence on them.
mod v4 {
    #[cfg(target_arch = "aarch64")]
    mod imp {
        use std::arch::aarch64::*;
        pub type V = float32x4_t;
        #[inline(always)]
        pub unsafe fn ld(p: *const f32) -> V {
            vld1q_f32(p)
        }
        #[inline(always)]
        pub unsafe fn st(p: *mut f32, v: V) {
            vst1q_f32(p, v)
        }
        /// a + b c
        #[inline(always)]
        pub unsafe fn fma(a: V, b: V, c: V) -> V {
            vfmaq_f32(a, b, c)
        }
        /// a - b c
        #[inline(always)]
        pub unsafe fn fms(a: V, b: V, c: V) -> V {
            vfmsq_f32(a, b, c)
        }
        #[inline(always)]
        pub unsafe fn mul(a: V, b: V) -> V {
            vmulq_f32(a, b)
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    mod imp {
        use std::arch::wasm32::*;
        pub type V = v128;
        #[inline(always)]
        pub unsafe fn ld(p: *const f32) -> V {
            v128_load(p as *const v128)
        }
        #[inline(always)]
        pub unsafe fn st(p: *mut f32, v: V) {
            v128_store(p as *mut v128, v)
        }
        #[inline(always)]
        pub unsafe fn fma(a: V, b: V, c: V) -> V {
            f32x4_add(a, f32x4_mul(b, c))
        }
        #[inline(always)]
        pub unsafe fn fms(a: V, b: V, c: V) -> V {
            f32x4_sub(a, f32x4_mul(b, c))
        }
        #[inline(always)]
        pub unsafe fn mul(a: V, b: V) -> V {
            f32x4_mul(a, b)
        }
    }

    #[cfg(not(any(target_arch = "aarch64", all(target_arch = "wasm32", target_feature = "simd128"))))]
    mod imp {
        pub type V = [f32; 4];
        #[inline(always)]
        pub unsafe fn ld(p: *const f32) -> V {
            *(p as *const [f32; 4])
        }
        #[inline(always)]
        pub unsafe fn st(p: *mut f32, v: V) {
            *(p as *mut [f32; 4]) = v
        }
        #[inline(always)]
        pub unsafe fn fma(a: V, b: V, c: V) -> V {
            [a[0] + b[0] * c[0], a[1] + b[1] * c[1], a[2] + b[2] * c[2], a[3] + b[3] * c[3]]
        }
        #[inline(always)]
        pub unsafe fn fms(a: V, b: V, c: V) -> V {
            [a[0] - b[0] * c[0], a[1] - b[1] * c[1], a[2] - b[2] * c[2], a[3] - b[3] * c[3]]
        }
        #[inline(always)]
        pub unsafe fn mul(a: V, b: V) -> V {
            [a[0] * b[0], a[1] * b[1], a[2] * b[2], a[3] * b[3]]
        }
    }

    use imp::*;

    /// One mode of 16 channels over k steps: cf = [Re Ab, Im Ab, Re Cp, Im Cp] (16 each), sp = [Re s, Im s];
    /// u and y point at column 0 of the group in row 0, rows d floats apart; y accumulates Re(Cp s).
    #[inline(always)]
    pub unsafe fn scan16(cf: *const f32, sp: *mut f32, u: *const f32, y: *mut f32, k: usize, d: usize) {
        let ar = [ld(cf), ld(cf.add(4)), ld(cf.add(8)), ld(cf.add(12))];
        let ai = [ld(cf.add(16)), ld(cf.add(20)), ld(cf.add(24)), ld(cf.add(28))];
        let cr = [ld(cf.add(32)), ld(cf.add(36)), ld(cf.add(40)), ld(cf.add(44))];
        let ci = [ld(cf.add(48)), ld(cf.add(52)), ld(cf.add(56)), ld(cf.add(60))];
        let mut sr = [ld(sp), ld(sp.add(4)), ld(sp.add(8)), ld(sp.add(12))];
        let mut si = [ld(sp.add(16)), ld(sp.add(20)), ld(sp.add(24)), ld(sp.add(28))];
        for t in 0..k {
            let up = u.add(t * d);
            let yp = y.add(t * d);
            for v in 0..4 {
                let uu = ld(up.add(4 * v));
                // s <- Ab s + u (complex Ab, real u)
                let nr = fms(fma(uu, ar[v], sr[v]), ai[v], si[v]);
                let ni = fma(mul(ai[v], sr[v]), ar[v], si[v]);
                sr[v] = nr;
                si[v] = ni;
                st(yp.add(4 * v), fms(fma(ld(yp.add(4 * v)), cr[v], nr), ci[v], ni));
            }
        }
        for v in 0..4 {
            st(sp.add(4 * v), sr[v]);
            st(sp.add(16 + 4 * v), si[v]);
        }
    }
}
