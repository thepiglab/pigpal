//! Encoder-only bundles (`ecgnet.export_encoder`, format "ecgnet-encoder"): a frozen window encoder (bidirectional or
//! causal) plus linear read-outs on its pooled one-lead embedding:
//!   delin    PR, P duration, QRS, QT, QRS onset to T peak, RR (ms; ridge regressions fitted on LUDB)
//!   quality  signal-quality class logits (1 good, 2 fair, 3 poor; logistic regression fitted on BUT QDB)
//! Each read-out: x = (where(finite(e), e, med) - mu) / sd; out = x W^T + b.
//!
//! The encoder is the patch Transformer (`model::Encoder`) or, for enc_cfg.backbone "s4", the causal S4D encoder
//! (`s4d::S4dEncoder`, which also streams token by token).

use crate::f16::round_f16;
use crate::json::Json;
use crate::model::{enc_causal, load_encoder, take, us, Encoder, Meta, Scratch};
use crate::npz::read_npz;
use crate::s4d::{S4dEncoder, S4dScratch};
use crate::Error;

/// The window encoder of an encoder bundle.
pub enum EncKind {
    Transformer(Encoder),
    S4d(S4dEncoder),
}

impl EncKind {
    pub fn n_params(&self) -> usize {
        match self {
            EncKind::Transformer(e) => e.n_params(),
            EncKind::S4d(e) => e.n_params(),
        }
    }
}

/// Working memory of [`EncoderModel::embed`] (one per thread).
pub enum EncScratch {
    Transformer(Scratch),
    S4d(S4dScratch),
}

impl EncScratch {
    pub fn bytes(&self) -> usize {
        match self {
            EncScratch::Transformer(s) => s.bytes(),
            EncScratch::S4d(s) => s.bytes(),
        }
    }
}

pub struct Readout {
    pub name: String,
    pub outputs: Vec<String>,
    med: Vec<f32>,
    mu: Vec<f32>,
    sd: Vec<f32>,
    w: Vec<f32>, // [k, d]
    b: Vec<f32>,
}

impl Readout {
    pub fn apply(&self, e: &[f32], out: &mut [f32]) {
        let d = e.len();
        let k = self.b.len();
        for j in 0..k {
            let row = &self.w[j * d..(j + 1) * d];
            let mut s = self.b[j] as f64;
            for c in 0..d {
                let v = if e[c].is_finite() { e[c] } else { self.med[c] };
                s += ((v - self.mu[c]) as f64 / self.sd[c] as f64) * row[c] as f64;
            }
            out[j] = s as f32;
        }
    }
}

pub struct EncoderModel {
    pub meta: Meta,
    pub enc: EncKind,
    pub readouts: Vec<Readout>,
    pub json: Json,
}

impl EncoderModel {
    pub fn from_npz(bytes: &[u8]) -> Result<EncoderModel, Error> {
        let mut a = read_npz(bytes)?;
        let js = a
            .remove("meta")
            .and_then(|m| m.as_str().map(|s| s.to_string()))
            .ok_or_else(|| Error::Format("encoder bundle has no meta".into()))?;
        let j = Json::parse(&js)?;
        if j.get("format").and_then(|v| v.str()) != Some("ecgnet-encoder") {
            return Err(Error::Format("not an ecgnet-encoder bundle".into()));
        }
        let ec = j.get("enc_cfg").ok_or_else(|| Error::Format("meta has no enc_cfg".into()))?;
        let d = us(ec, "d")?;
        let patch = us(ec, "patch")?;
        let win = us(ec, "win")?;
        let mlp = ec.get("mlp").and_then(|v| v.num()).unwrap_or(4.0);
        let s4 = ec.get("backbone").and_then(|v| v.str()) == Some("s4");
        let meta = Meta {
            d,
            depth: us(ec, "depth")?,
            heads: if s4 { ec.get("heads").and_then(|v| v.num()).unwrap_or(1.0) as usize } else { us(ec, "heads")? },
            mlp_hidden: (d as f64 * mlp) as usize,
            patch,
            win,
            n_patch: win / patch,
            fs: 250,
            hidden: 0,
            n_out: 0,
            d_extra: 0,
            hand: false,
            n_hand: 0,
            ctx_leads: 1,
            head_names: vec![],
            lead_id_default: j.get("lead_id_default").and_then(|v| v.num()).unwrap_or(1.0) as usize,
            causal: if s4 { true } else { enc_causal(ec)? },
            json: js.clone(),
        };
        let enc = if s4 {
            EncKind::S4d(S4dEncoder::load(&mut a, ec, &meta)?)
        } else {
            EncKind::Transformer(load_encoder(&mut a, &meta)?)
        };
        let mut readouts = Vec::new();
        if let Some(ro) = j.get("readouts").and_then(|v| v.obj()) {
            for (name, info) in ro {
                let outputs: Vec<String> = if let Some(t) = info.get("targets").and_then(|v| v.arr()) {
                    t.iter().filter_map(|x| x.str().map(|s| s.to_string())).collect()
                } else if let Some(c) = info.get("classes").and_then(|v| v.arr()) {
                    c.iter().filter_map(|x| x.num().map(|v| format!("{}", v as i64))).collect()
                } else {
                    vec![]
                };
                let k = outputs.len();
                readouts.push(Readout {
                    med: take(&mut a, &format!("{name}.med"), &[d])?,
                    mu: take(&mut a, &format!("{name}.mu"), &[d])?,
                    sd: take(&mut a, &format!("{name}.sd"), &[d])?,
                    w: take(&mut a, &format!("{name}.W"), &[k, d])?,
                    b: take(&mut a, &format!("{name}.b"), &[k])?,
                    name: name.clone(),
                    outputs,
                });
            }
        }
        Ok(EncoderModel { meta, enc, readouts, json: j })
    }

    pub fn scratch(&self) -> EncScratch {
        match &self.enc {
            EncKind::Transformer(_) => EncScratch::Transformer(Scratch::new(&self.meta, 1)),
            EncKind::S4d(e) => EncScratch::S4d(e.scratch(e.n_patch)),
        }
    }

    /// The S4D encoder (None for a Transformer bundle), e.g. for streaming with `s4d::S4dStream`.
    pub fn s4d(&self) -> Option<&S4dEncoder> {
        match &self.enc {
            EncKind::S4d(e) => Some(e),
            EncKind::Transformer(_) => None,
        }
    }

    pub fn readout(&self, name: &str) -> Option<&Readout> {
        self.readouts.iter().find(|r| r.name == name)
    }

    /// Embedding [d] of one window of one lead (raw samples in mV, rounded to float16 here, NaN = missing).
    /// `sc` from [`EncoderModel::scratch`].
    pub fn embed(&self, window: &[f32], lead_id: usize, sc: &mut EncScratch, w16: &mut Vec<f32>, out: &mut [f32]) {
        match (&self.enc, sc) {
            (EncKind::Transformer(e), EncScratch::Transformer(sc)) => {
                w16.clear();
                w16.extend(window.iter().map(|&v| round_f16(v as f64)));
                e.embed(&self.meta, &[&w16[..]], &[lead_id], sc, out);
            }
            (EncKind::S4d(e), EncScratch::S4d(sc)) => e.embed(sc, lead_id, window, out),
            _ => panic!("scratch of another encoder kind"),
        }
    }
}
