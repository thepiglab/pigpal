//! The end-to-end sequence model of `ecgnet.finetune_seq.E2E`: Transformer window encoder (`ecgnet.model.Encoder`)
//! and GRU head (`ecgnet.seqhead.SeqHead("gru")`), loaded from an `ecgnet.stream.export_bundle` `.npz`.
//!
//! The encoder is either the bidirectional window encoder (normalize_windows: one median and spread per lead window,
//! full attention) or the causal one (EncCfg.causal: normalize_causal, i.e. each patch centred and scaled by the mean
//! and spread of that lead's samples up to and including the patch, the log-spread fed per patch; attention only to
//! keys at or before the query's time, any lead).

use std::collections::HashMap;

use crate::json::Json;
use crate::kernels::{attention, gelu, layer_norm, Linear};
use crate::npz::{read_npz, Array};
use crate::Error;

pub const N_LEAD_IDS: usize = 16;

struct Block {
    n1g: Vec<f32>,
    n1b: Vec<f32>,
    n2g: Vec<f32>,
    n2b: Vec<f32>,
    qkv: Linear,
    proj: Linear,
    fc1: Linear,
    fc2: Linear,
}

/// Bundle metadata the runtime uses.
#[derive(Clone, Debug)]
pub struct Meta {
    pub d: usize,
    pub depth: usize,
    pub heads: usize,
    pub mlp_hidden: usize,
    pub patch: usize,
    pub win: usize,
    pub n_patch: usize,
    pub fs: usize,
    pub hidden: usize,
    pub n_out: usize,
    pub d_extra: usize,
    pub hand: bool,
    pub n_hand: usize,
    pub ctx_leads: usize,
    pub head_names: Vec<String>,
    pub lead_id_default: usize,
    /// causal encoder (EncCfg.causal)
    pub causal: bool,
    /// the whole meta JSON string
    pub json: String,
}

pub struct Encoder {
    embed: Linear,
    pos: Vec<f32>,
    lead: Vec<f32>,
    scale_w: Vec<f32>,
    scale_b: Vec<f32>,
    blocks: Vec<Block>,
    ng: Vec<f32>,
    nb: Vec<f32>,
}

pub struct Head {
    inp: Linear,
    w_ih: Linear,
    w_hh: Linear,
    ng: Vec<f32>,
    nb: Vec<f32>,
    out: Linear,
}

pub struct Model {
    pub meta: Meta,
    pub enc: Encoder,
    pub head: Head,
    /// hand-feature standardisation (hand models only)
    pub pre_mu: Vec<f64>,
    pub pre_sd: Vec<f64>,
}

/// Per-thread working memory of the encoder for up to `leads` leads (allocated once, reused for every window).
pub struct Scratch {
    leads: usize,
    z: Vec<f32>,
    sort: Vec<f32>,
    x: Vec<f32>,
    h: Vec<f32>,
    qkv: Vec<f32>,
    att: Vec<f32>,
    mlp: Vec<f32>,
    kp: Vec<f32>,
    vp: Vec<f32>,
    s: Vec<f32>,
    pool: Vec<f64>,
    /// causal encoders: log-spread per lead and patch, and the time index of every token
    ls: Vec<f32>,
    tidx: Vec<u32>,
    // head
    inp: Vec<f32>,
    u: Vec<f32>,
    gi: Vec<f32>,
    gh: Vec<f32>,
    y: Vec<f32>,
}

impl Scratch {
    pub fn new(m: &Meta, leads: usize) -> Scratch {
        let n = leads * m.n_patch;
        let d = m.d;
        Scratch {
            leads,
            z: vec![0.0; leads * m.win],
            sort: vec![0.0; m.win],
            x: vec![0.0; n * d],
            h: vec![0.0; n * d],
            qkv: vec![0.0; n * 3 * d],
            att: vec![0.0; n * d],
            mlp: vec![0.0; n * m.mlp_hidden],
            kp: vec![0.0; n.div_ceil(16) * 16 * (d / m.heads)],
            vp: vec![0.0; n * (d / m.heads).div_ceil(16) * 16],
            s: vec![0.0; n * n],
            pool: vec![0.0; d],
            ls: vec![0.0; n],
            tidx: (0..n).map(|i| (i % m.n_patch) as u32).collect(),
            inp: vec![0.0; d + m.d_extra],
            u: vec![0.0; m.hidden],
            gi: vec![0.0; 3 * m.hidden],
            gh: vec![0.0; 3 * m.hidden],
            y: vec![0.0; m.hidden],
        }
    }
    pub fn bytes(&self) -> usize {
        4 * (self.z.len() + self.sort.len() + self.x.len() + self.h.len() + self.qkv.len() + self.att.len()
            + self.mlp.len() + self.kp.len() + self.vp.len() + self.s.len() + 2 * self.pool.len() + self.ls.len() + self.tidx.len() + self.inp.len() + self.u.len() + self.gi.len()
            + self.gh.len() + self.y.len())
    }
}

pub(crate) fn take(a: &mut HashMap<String, Array>, k: &str, shape: &[usize]) -> Result<Vec<f32>, Error> {
    let arr = a.remove(k).ok_or_else(|| Error::Format(format!("bundle has no {k}")))?;
    if arr.shape != shape {
        return Err(Error::Format(format!("{k}: shape {:?}, expected {shape:?}", arr.shape)));
    }
    arr.into_f32()
}

pub(crate) fn lin(a: &mut HashMap<String, Array>, name: &str, n: usize, k: usize, bias: bool) -> Result<Linear, Error> {
    let w = take(a, &format!("{name}.weight"), &[n, k])?;
    let b = if bias { Some(take(a, &format!("{name}.bias"), &[n])?) } else { None };
    Ok(Linear::new(&w, b.as_deref(), n, k))
}

pub(crate) fn us(j: &Json, k: &str) -> Result<usize, Error> {
    j.get(k).and_then(|v| v.num()).map(|v| v as usize).ok_or_else(|| Error::Format(format!("meta has no {k}")))
}

/// Causal flag of an enc_cfg; refuses backbones this runtime does not implement.
pub(crate) fn enc_causal(ec: &Json) -> Result<bool, Error> {
    let backbone = ec.get("backbone").and_then(|v| v.str()).unwrap_or("transformer");
    let stem = ec.get("stem").and_then(|v| v.str()).unwrap_or("patch");
    if backbone != "transformer" || stem != "patch" {
        return Err(Error::Format(format!("encoder backbone {backbone} / stem {stem}: only the patch Transformer")));
    }
    Ok(ec.get("causal").and_then(|v| v.num()).unwrap_or(0.0) != 0.0)
}

/// The encoder's weights (prefix "enc.") of a bundle.
pub(crate) fn load_encoder(a: &mut HashMap<String, Array>, meta: &Meta) -> Result<Encoder, Error> {
    let (d, patch, mh) = (meta.d, meta.patch, meta.mlp_hidden);
    Ok(Encoder {
        embed: lin(a, "enc.embed", d, patch, true)?,
        pos: take(a, "enc.pos", &[meta.n_patch, d])?,
        lead: take(a, "enc.lead.weight", &[N_LEAD_IDS, d])?,
        scale_w: take(a, "enc.scale.weight", &[d, 1])?,
        scale_b: take(a, "enc.scale.bias", &[d])?,
        blocks: (0..meta.depth)
            .map(|i| {
                let p = format!("enc.blocks.{i}");
                Ok(Block {
                    n1g: take(a, &format!("{p}.n1.weight"), &[d])?,
                    n1b: take(a, &format!("{p}.n1.bias"), &[d])?,
                    n2g: take(a, &format!("{p}.n2.weight"), &[d])?,
                    n2b: take(a, &format!("{p}.n2.bias"), &[d])?,
                    qkv: lin(a, &format!("{p}.qkv"), 3 * d, d, true)?,
                    proj: lin(a, &format!("{p}.proj"), d, d, true)?,
                    fc1: lin(a, &format!("{p}.fc1"), mh, d, true)?,
                    fc2: lin(a, &format!("{p}.fc2"), d, mh, true)?,
                })
            })
            .collect::<Result<_, Error>>()?,
        ng: take(a, "enc.norm.weight", &[d])?,
        nb: take(a, "enc.norm.bias", &[d])?,
    })
}

impl Encoder {
    /// Window embedding [d] of up to ctx_leads leads (own lead first). Each window holds `win` float16-rounded
    /// samples (NaN = missing); `lids` the lead identities (0..16).
    pub fn embed(&self, m: &Meta, windows: &[&[f32]], lids: &[usize], sc: &mut Scratch, out: &mut [f32]) {
        let (d, win, np, l) = (m.d, m.win, m.n_patch, windows.len());
        assert!(l >= 1 && l <= sc.leads && lids.len() == l && out.len() == d);
        let n = l * np;
        let mut ok = [false; 8];
        let mut log_s = [0f32; 8];
        assert!(l <= 8);
        if m.causal {
            for (li, w) in windows.iter().enumerate() {
                ok[li] = normalize_causal(w, m.patch, &mut sc.z[li * win..(li + 1) * win], &mut sc.ls[li * np..(li + 1) * np]);
            }
        }
        // normalize_windows
        for (li, w) in windows.iter().enumerate() {
            if m.causal {
                break;
            }
            assert_eq!(w.len(), win, "window length");
            let z = &mut sc.z[li * win..(li + 1) * win];
            let mut nnan = 0usize;
            for (zi, &v) in z.iter_mut().zip(w.iter()) {
                if v.is_nan() {
                    nnan += 1;
                    *zi = 0.0;
                } else {
                    *zi = v;
                }
            }
            sc.sort.copy_from_slice(z);
            let mid = (win - 1) / 2; // torch.median: the lower middle value
            let (_, med, _) = sc.sort.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            let med = *med;
            let mut s1 = 0f64;
            for v in z.iter_mut() {
                *v -= med;
                s1 += *v as f64;
            }
            let mean = s1 / win as f64;
            let mut s2 = 0f64;
            for &v in z.iter() {
                let e = v as f64 - mean;
                s2 += e * e;
            }
            let s = (s2 / (win - 1) as f64).sqrt() as f32;
            ok[li] = s > 2e-3 && nnan * 10 < win;
            let den = s.max(2e-2);
            for v in z.iter_mut() {
                *v = (*v / den).clamp(-12.0, 12.0);
            }
            log_s[li] = s.max(2e-3).ln();
        }
        // tokens
        let e = self;
        e.embed.forward(&sc.z, m.patch, n, &mut sc.x, d, false);
        for li in 0..l {
            let lead = &e.lead[lids[li] * d..(lids[li] + 1) * d];
            for p in 0..np {
                let ls = if m.causal { sc.ls[li * np + p] } else { log_s[li] };
                let row = &mut sc.x[(li * np + p) * d..(li * np + p + 1) * d];
                let pos = &e.pos[p * d..(p + 1) * d];
                for c in 0..d {
                    row[c] = ((row[c] + pos[c]) + lead[c]) + (ls * e.scale_w[c] + e.scale_b[c]);
                }
            }
        }
        // transformer blocks
        for b in &e.blocks {
            layer_norm(&sc.x[..n * d], &mut sc.h[..n * d], d, &b.n1g, &b.n1b);
            b.qkv.forward(&sc.h, d, n, &mut sc.qkv, 3 * d, false);
            let tkey = if m.causal { Some(&sc.tidx[..n]) } else { None };
            attention(&sc.qkv, n, d, m.heads, &mut sc.att, &mut sc.kp, &mut sc.vp, &mut sc.s, tkey);
            b.proj.forward(&sc.att, d, n, &mut sc.x, d, true);
            layer_norm(&sc.x[..n * d], &mut sc.h[..n * d], d, &b.n2g, &b.n2b);
            b.fc1.forward(&sc.h, d, n, &mut sc.mlp, m.mlp_hidden, false);
            gelu(&mut sc.mlp[..n * m.mlp_hidden]);
            b.fc2.forward(&sc.mlp, m.mlp_hidden, n, &mut sc.x, d, true);
        }
        layer_norm(&sc.x[..n * d], &mut sc.h[..n * d], d, &e.ng, &e.nb);
        // mean over the tokens of leads with signal (all leads if none has)
        let any = ok[..l].iter().any(|&o| o);
        let acc = &mut sc.pool;
        acc.fill(0.0);
        let mut wsum = 0usize;
        for li in 0..l {
            if any && !ok[li] {
                continue;
            }
            wsum += np;
            for t in li * np..(li + 1) * np {
                let row = &sc.h[t * d..(t + 1) * d];
                for c in 0..d {
                    acc[c] += row[c] as f64;
                }
            }
        }
        for c in 0..d {
            out[c] = (acc[c] / wsum as f64) as f32;
        }
    }


    pub fn n_params(&self) -> usize {
        let mut pe = self.embed.n_params() + self.pos.len() + self.lead.len() + self.scale_w.len() + self.scale_b.len()
            + self.ng.len() + self.nb.len();
        for b in &self.blocks {
            pe += b.qkv.n_params() + b.proj.n_params() + b.fc1.n_params() + b.fc2.n_params() + 4 * b.n1g.len();
        }
        pe
    }
}

impl Model {
    /// Load from the bytes of a bundle `.npz`; the bytes can be dropped afterwards.
    pub fn from_npz(bytes: &[u8]) -> Result<Model, Error> {
        let mut a = read_npz(bytes)?;
        let js = a
            .remove("meta")
            .and_then(|m| m.as_str().map(|s| s.to_string()))
            .ok_or_else(|| Error::Format("bundle has no meta string".into()))?;
        let j = Json::parse(&js)?;
        if j.get("format").and_then(|v| v.str()) != Some("ecgnet-stream") {
            return Err(Error::Format("not an ecgnet-stream bundle".into()));
        }
        let ver = j.get("version").and_then(|v| v.num()).unwrap_or(1.0) as u32;
        if ver > 2 {
            return Err(Error::Format(format!("bundle version {ver} is newer than this reader (2)")));
        }
        let ec = j.get("enc_cfg").ok_or_else(|| Error::Format("meta has no enc_cfg".into()))?;
        let d = us(ec, "d")?;
        let patch = us(ec, "patch")?;
        let win = us(ec, "win")?;
        let mlp = ec.get("mlp").and_then(|v| v.num()).unwrap_or(4.0);
        let heads_n = us(ec, "heads")?;
        let depth = us(ec, "depth")?;
        let hand = j.get("hand").and_then(|v| v.num()).unwrap_or(0.0) != 0.0;
        let meta = Meta {
            d,
            depth,
            heads: heads_n,
            mlp_hidden: (d as f64 * mlp) as usize,
            patch,
            win,
            n_patch: win / patch,
            fs: j.get("fs").and_then(|v| v.num()).unwrap_or(250.0) as usize,
            hidden: us(&j, "hidden")?,
            n_out: us(&j, "n_out")?,
            d_extra: us(&j, "d_extra")?,
            hand,
            n_hand: j.get("n_hand").and_then(|v| v.num()).unwrap_or(0.0) as usize,
            ctx_leads: j.get("ctx_leads").and_then(|v| v.num()).unwrap_or(1.0) as usize,
            head_names: j
                .get("heads")
                .and_then(|v| v.arr())
                .map(|v| v.iter().filter_map(|x| x.str().map(|s| s.to_string())).collect())
                .unwrap_or_default(),
            lead_id_default: j.get("lead_id_default").and_then(|v| v.num()).unwrap_or(1.0) as usize,
            causal: enc_causal(ec)?,
            json: js.clone(),
        };
        if j.get("layers").and_then(|v| v.num()).unwrap_or(1.0) != 1.0 {
            return Err(Error::Format("only one GRU layer is supported".into()));
        }
        if meta.ctx_leads < 1 || d % heads_n != 0 || win % patch != 0 {
            return Err(Error::Format("inconsistent enc_cfg / ctx_leads".into()));
        }
        if meta.d_extra != meta.n_hand + 1 {
            return Err(Error::Format(format!("d_extra {} != n_hand {} + 1", meta.d_extra, meta.n_hand)));
        }
        let enc = load_encoder(&mut a, &meta)?;
        let hd = meta.hidden;
        let w_ih = take(&mut a, "head.body.rnn.weight_ih_l0", &[3 * hd, hd])?;
        let w_hh = take(&mut a, "head.body.rnn.weight_hh_l0", &[3 * hd, hd])?;
        let b_ih = take(&mut a, "head.body.rnn.bias_ih_l0", &[3 * hd])?;
        let b_hh = take(&mut a, "head.body.rnn.bias_hh_l0", &[3 * hd])?;
        let head = Head {
            inp: lin(&mut a, "head.inp", hd, d + meta.d_extra, true)?,
            w_ih: Linear::new(&w_ih, Some(&b_ih), 3 * hd, hd),
            w_hh: Linear::new(&w_hh, Some(&b_hh), 3 * hd, hd),
            ng: take(&mut a, "head.body.norm.weight", &[hd])?,
            nb: take(&mut a, "head.body.norm.bias", &[hd])?,
            out: lin(&mut a, "head.out", meta.n_out, hd, true)?,
        };
        let (pre_mu, pre_sd) = if hand {
            let mu = a.remove("pre_mu").ok_or_else(|| Error::Format("hand bundle without pre_mu".into()))?;
            let sd = a.remove("pre_sd").ok_or_else(|| Error::Format("hand bundle without pre_sd".into()))?;
            (mu.to_f64()?, sd.to_f64()?)
        } else {
            (vec![], vec![])
        };
        if hand && (pre_mu.len() != meta.n_hand || meta.n_hand != crate::features::F) {
            return Err(Error::Format(format!("hand bundle with {} features; this runtime computes {}",
                                             meta.n_hand, crate::features::F)));
        }
        Ok(Model { meta, enc, head, pre_mu, pre_sd })
    }

    pub fn n_params(&self) -> (usize, usize) {
        let e = &self.enc;
        let mut pe = e.embed.n_params() + e.pos.len() + e.lead.len() + e.scale_w.len() + e.scale_b.len()
            + e.ng.len() + e.nb.len();
        for b in &e.blocks {
            pe += b.qkv.n_params() + b.proj.n_params() + b.fc1.n_params() + b.fc2.n_params() + 4 * b.n1g.len();
        }
        let h = &self.head;
        let ph = h.inp.n_params() + h.w_ih.n_params() + h.w_hh.n_params() + h.ng.len() + h.nb.len() + h.out.n_params();
        (pe, ph)
    }

    #[cfg(all(feature = "accelerate", target_os = "macos"))]
    fn wt_len(x: &Linear) -> usize {
        x.wt.len()
    }
    #[cfg(not(all(feature = "accelerate", target_os = "macos")))]
    fn wt_len(_: &Linear) -> usize {
        0
    }

    /// Bytes held by the loaded weights (packed, padded).
    pub fn weight_bytes(&self) -> usize {
        let l = |x: &Linear| 4 * (x.w.len() + x.b.len() + Self::wt_len(x));
        let e = &self.enc;
        let mut s = l(&e.embed) + 4 * (e.pos.len() + e.lead.len() + e.scale_w.len() + e.scale_b.len() + 2 * e.ng.len());
        for b in &e.blocks {
            s += l(&b.qkv) + l(&b.proj) + l(&b.fc1) + l(&b.fc2) + 16 * b.n1g.len();
        }
        let h = &self.head;
        s + l(&h.inp) + l(&h.w_ih) + l(&h.w_hh) + l(&h.out) + 8 * h.ng.len() + 8 * (self.pre_mu.len())
    }

    /// Window embedding [d] of up to ctx_leads leads (own lead first). Each window holds `win` float16-rounded
    /// samples (NaN = missing); `lids` the lead identities (0..16).
    pub fn embed(&self, windows: &[&[f32]], lids: &[usize], sc: &mut Scratch, out: &mut [f32]) {
        self.enc.embed(&self.meta, windows, lids, sc, out);
    }

    /// One GRU step: input [embedding (d), extra (d_extra)], state h [hidden] updated in place, logits [n_out].
    pub fn head_step(&self, emb: &[f32], extra: &[f32], h: &mut [f32], sc: &mut Scratch, logits: &mut [f32]) {
        let m = &self.meta;
        let (d, hd) = (m.d, m.hidden);
        assert!(emb.len() == d && extra.len() == m.d_extra && h.len() == hd && logits.len() == m.n_out);
        sc.inp[..d].copy_from_slice(emb);
        sc.inp[d..].copy_from_slice(extra);
        let hh = &self.head;
        hh.inp.forward(&sc.inp, d + m.d_extra, 1, &mut sc.u, hd, false);
        hh.w_ih.forward(&sc.u, hd, 1, &mut sc.gi, 3 * hd, false);
        hh.w_hh.forward(h, hd, 1, &mut sc.gh, 3 * hd, false);
        for c in 0..hd {
            let r = crate::kernels::sigmoid(sc.gi[c] + sc.gh[c]);
            let z = crate::kernels::sigmoid(sc.gi[hd + c] + sc.gh[hd + c]);
            let nn = (sc.gi[2 * hd + c] + r * sc.gh[2 * hd + c]).tanh();
            h[c] = (1.0 - z) * nn + z * h[c];
        }
        layer_norm(h, &mut sc.y, hd, &hh.ng, &hh.nb);
        hh.out.forward(&sc.y, hd, 1, logits, m.n_out, false);
    }
}

/// normalize_causal of one lead window: z (NaN -> 0) and the per-patch log-spread; returns the whole-window
/// signal flag (unbiased std of the zero-filled window > 2e-3 and under 10 % missing). float32 sums as torch does.
fn normalize_causal(w: &[f32], patch: usize, z: &mut [f32], ls: &mut [f32]) -> bool {
    let win = w.len();
    let np = win / patch;
    let (mut c1, mut c2, mut cn) = (0f32, 0f32, 0f32);
    let mut nnan = 0usize;
    let mut s1 = 0f64;
    for p in 0..np {
        let seg = &w[p * patch..(p + 1) * patch];
        let (mut a1, mut a2, mut an) = (0f32, 0f32, 0f32);
        for &v in seg {
            if v.is_nan() {
                nnan += 1;
            } else {
                a1 += v;
                a2 += v * v;
                an += 1.0;
                s1 += v as f64;
            }
        }
        c1 += a1;
        c2 += a2;
        cn += an;
        let n = cn.max(1.0);
        let mu = c1 / n;
        let s = (c2 / n - mu * mu).max(0.0).sqrt();
        let den = s.max(2e-2);
        for (k, &v) in seg.iter().enumerate() {
            z[p * patch + k] = if v.is_nan() { 0.0 } else { ((v - mu) / den).clamp(-12.0, 12.0) };
        }
        ls[p] = s.max(2e-3).ln();
    }
    // whole-window flag: std (unbiased) of the window with NaN as 0
    let mean = s1 / win as f64;
    let mut q = 0f64;
    for &v in w {
        let x = if v.is_nan() { 0.0 } else { v as f64 };
        q += (x - mean) * (x - mean);
    }
    let sd = (q / (win - 1) as f64).sqrt();
    sd > 2e-3 && nnan * 10 < win
}
