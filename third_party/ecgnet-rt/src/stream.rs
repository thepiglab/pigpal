//! Window-by-window streaming with carried GRU state, the counterpart of `ecgnet.stream.Streamer`.
//!
//! One window, as the Python reference: samples rounded to float16 (what the store holds), encoder embedding of the
//! own lead (plus up to ctx_leads - 1 extra leads, own lead first), extra GRU inputs [standardised hand features
//! (hand models only)] + [log1p(gap)] (gap = windows missing since the previous push, 0 for the first window after
//! reset), GRU step, logits. Memory is fixed after construction: no allocation per window.

use std::sync::Arc;

use crate::f16::round_f16;
use crate::model::{Model, Scratch};

pub struct Streamer {
    model: Arc<Model>,
    sc: Scratch,
    h: Vec<f32>,
    n: u64,
    pub lead_id: usize,
    /// rounded samples waiting for a full window, per lead (row-major [leads][win])
    buf: Vec<f32>,
    fill: usize,
    rows: usize,
    /// the window being scored, per lead
    win16: Vec<f32>,
    emb: Vec<f32>,
    extra: Vec<f32>,
    logits: Vec<f32>,
}

impl Streamer {
    /// `max_leads`: how many leads this stream will give (1, or up to the bundle's ctx_leads).
    pub fn new(model: Arc<Model>, lead_id: usize, max_leads: usize) -> Streamer {
        let m = &model.meta;
        let leads = max_leads.clamp(1, m.ctx_leads.max(1));
        Streamer {
            sc: Scratch::new(m, leads),
            h: vec![0.0; m.hidden],
            n: 0,
            lead_id,
            buf: vec![0.0; leads * m.win],
            fill: 0,
            rows: 0,
            win16: vec![0.0; leads * m.win],
            emb: vec![0.0; m.d],
            extra: vec![0.0; m.d_extra],
            logits: vec![0.0; m.n_out],
            model,
        }
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    pub fn model_arc(&self) -> Arc<Model> {
        Arc::clone(&self.model)
    }

    /// Next recording: state, sample buffer and window count back to zero.
    pub fn reset(&mut self) {
        self.h.fill(0.0);
        self.n = 0;
        self.fill = 0;
        self.rows = 0;
    }

    /// Windows pushed since reset.
    pub fn windows(&self) -> u64 {
        self.n
    }

    /// Working memory of this streamer in bytes (the model's weights are shared and not counted).
    pub fn bytes(&self) -> usize {
        self.sc.bytes() + 4 * (self.h.len() + self.buf.len() + self.win16.len() + self.emb.len() + self.extra.len()
            + self.logits.len())
    }

    fn max_leads(&self) -> usize {
        self.buf.len() / self.model.meta.win
    }

    /// Score one window of the own lead (`win` samples in mV, NaN = missing) with optional extra leads
    /// (window, lead id) of the same 10 s; returns the logits [n_out].
    pub fn push(&mut self, window: &[f32], gap: usize, extra: &[(&[f32], usize)]) -> &[f32] {
        let win = self.model.meta.win;
        assert_eq!(window.len(), win, "window must hold {win} samples");
        assert!(1 + extra.len() <= self.max_leads(), "{} extra leads, this streamer takes {}", extra.len(),
                self.max_leads() - 1);
        for (d, &s) in self.win16[..win].iter_mut().zip(window) {
            *d = round_f16(s as f64);
        }
        let mut lids = [0usize; 8];
        lids[0] = self.lead_id;
        for (k, (w, lid)) in extra.iter().enumerate() {
            assert_eq!(w.len(), win);
            assert!(*lid < crate::model::N_LEAD_IDS, "lead id {lid}");
            for (d, &s) in self.win16[(k + 1) * win..(k + 2) * win].iter_mut().zip(w.iter()) {
                *d = round_f16(s as f64);
            }
            lids[k + 1] = *lid;
        }
        self.score_rounded(1 + extra.len(), &lids, gap)
    }

    /// Score the windows held in win16 (already rounded) for `l` leads.
    fn score_rounded(&mut self, l: usize, lids: &[usize; 8], gap: usize) -> &[f32] {
        let win = self.model.meta.win;
        let model = Arc::clone(&self.model);
        {
            let views: [&[f32]; 8] = std::array::from_fn(|k| if k < l { &self.win16[k * win..(k + 1) * win] } else { &[][..] });
            model.embed(&views[..l], &lids[..l], &mut self.sc, &mut self.emb);
        }
        self.fill_extra(gap, None);
        model.head_step(&self.emb, &self.extra, &mut self.h, &mut self.sc, &mut self.logits);
        self.n += 1;
        &self.logits
    }

    fn fill_extra(&mut self, gap: usize, hand: Option<&[f32]>) {
        let m = &self.model.meta;
        let g = if self.n > 0 { (gap as f64).ln_1p() as f32 } else { 0.0 };
        if m.hand {
            let raw;
            let hv: &[f32] = match hand {
                Some(h) => h,
                None => {
                    raw = crate::features::window_features(&self.win16[..m.win]);
                    &raw
                }
            };
            for i in 0..m.n_hand {
                let z = (hv[i] as f64 - self.model.pre_mu[i]) / self.model.pre_sd[i];
                let z = if z.is_nan() { 0.0 } else { z };
                self.extra[i] = z.clamp(-8.0, 8.0) as f32;
            }
        }
        self.extra[m.d_extra - 1] = g;
    }

    /// Feed an embedding computed elsewhere (e.g. by `Embedder` in another thread) through the GRU head. `hand`: raw
    /// hand features of the window (hand models only).
    pub fn push_embedding(&mut self, emb: &[f32], gap: usize, hand: Option<&[f32]>) -> &[f32] {
        assert_eq!(emb.len(), self.model.meta.d);
        assert!(!self.model.meta.hand || hand.is_some(), "hand model: pass the window's hand features");
        self.emb.copy_from_slice(emb);
        self.fill_extra(gap, hand);
        let model = Arc::clone(&self.model);
        model.head_step(&self.emb, &self.extra, &mut self.h, &mut self.sc, &mut self.logits);
        self.n += 1;
        &self.logits
    }

    /// Contiguous samples of the own lead, any chunk length; one result per completed window is appended to `out`
    /// (n_out logits each). Returns the number of completed windows.
    pub fn push_samples(&mut self, samples: &[f32], out: &mut Vec<f32>) -> usize {
        self.push_samples_multi(&[samples], &[], out)
    }

    /// Several leads at once: rows[0] the own lead, rows[1..] extra leads with ids `extra_lids`; all rows the same
    /// length. Keep the number of rows fixed until reset().
    pub fn push_samples_multi(&mut self, rows: &[&[f32]], extra_lids: &[usize], out: &mut Vec<f32>) -> usize {
        let win = self.model.meta.win;
        let l = rows.len();
        assert!(l >= 1 && l <= self.max_leads() && extra_lids.len() == l - 1, "rows / extra lead ids");
        if self.rows == 0 {
            self.rows = l;
        }
        assert_eq!(self.rows, l, "number of leads changed since reset()");
        let n = rows[0].len();
        assert!(rows.iter().all(|r| r.len() == n), "rows of different lengths");
        let mut lids = [0usize; 8];
        lids[0] = self.lead_id;
        lids[1..l].copy_from_slice(extra_lids);
        let mut done = 0;
        let mut i = 0;
        while i < n {
            let take = (win - self.fill).min(n - i);
            for (k, r) in rows.iter().enumerate() {
                let dst = &mut self.buf[k * win + self.fill..k * win + self.fill + take];
                for (d, &s) in dst.iter_mut().zip(&r[i..i + take]) {
                    *d = round_f16(s as f64);
                }
            }
            self.fill += take;
            i += take;
            if self.fill == win {
                self.win16[..l * win].copy_from_slice(&self.buf[..l * win]);
                self.fill = 0;
                let lg = self.score_rounded(l, &lids, 0);
                out.extend_from_slice(lg);
                done += 1;
            }
        }
        done
    }

    /// Samples of a float64 source (rounded to float16 directly from float64, as numpy does).
    pub fn push_samples_f64(&mut self, samples: &[f64], out: &mut Vec<f32>) -> usize {
        let win = self.model.meta.win;
        assert!(self.rows == 0 || self.rows == 1);
        self.rows = 1;
        let mut done = 0;
        for &s in samples {
            self.buf[self.fill] = round_f16(s);
            self.fill += 1;
            if self.fill == win {
                self.win16[..win].copy_from_slice(&self.buf[..win]);
                self.fill = 0;
                let lids = [self.lead_id, 0, 0, 0, 0, 0, 0, 0];
                let lg = self.score_rounded(1, &lids, 0);
                out.extend_from_slice(lg);
                done += 1;
            }
        }
        done
    }
}

/// Encoder only, for computing window embeddings in parallel (whole recordings): the GRU then runs over them in
/// order with `Streamer::push_embedding`.
pub struct Embedder {
    model: Arc<Model>,
    sc: Scratch,
    win16: Vec<f32>,
}

impl Embedder {
    pub fn new(model: Arc<Model>, max_leads: usize) -> Embedder {
        let leads = max_leads.clamp(1, model.meta.ctx_leads.max(1));
        Embedder { sc: Scratch::new(&model.meta, leads), win16: vec![0.0; leads * model.meta.win], model }
    }
    /// Embedding of one window (own lead first; raw samples, rounded here).
    pub fn embed(&mut self, windows: &[&[f32]], lids: &[usize], out: &mut [f32]) {
        let win = self.model.meta.win;
        for (k, w) in windows.iter().enumerate() {
            for (d, &s) in self.win16[k * win..(k + 1) * win].iter_mut().zip(w.iter()) {
                *d = round_f16(s as f64);
            }
        }
        let l = windows.len();
        let views: [&[f32]; 8] = std::array::from_fn(|k| if k < l { &self.win16[k * win..(k + 1) * win] } else { &[][..] });
        self.model.embed(&views[..l], lids, &mut self.sc, out);
    }
}

/// Whole recording of one lead: logits [n_windows x n_out] for every complete window.
pub fn run_recording(model: Arc<Model>, samples: &[f32], lead_id: usize) -> Vec<f32> {
    let n_out = model.meta.n_out;
    let nw = samples.len() / model.meta.win;
    let mut s = Streamer::new(model, lead_id, 1);
    let mut out = Vec::with_capacity(nw * n_out);
    s.push_samples(samples, &mut out);
    out
}
