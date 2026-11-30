//! On-device runtime for the ecg-net atrial-fibrillation early-warning models.
//!
//! * [`model::Model`] / [`stream::Streamer`]: the end-to-end model (`ecgnet.finetune_seq.E2E`) from an
//!   `ecgnet.stream.export_bundle` `.npz`, one 10-second window at a time with carried GRU state.
//! * [`features::Features`]: the 49 hand features of `ecgnet.features.window_features`.
//! * [`gbm::Gbm`] / [`gbm::GbmStream`]: the boosted-tree baseline of `ecgnet.export_baseline` over those features
//!   with their causal context.
//! * [`labelfree::LabelFree`]: the label-free drop of beat-to-beat variability against the stream's own past.
//! * [`encoder::EncoderModel`]: frozen window encoders (patch Transformer or causal S4D, [`s4d`]) with read-outs.
//! * [`alarm::Alarm`]: the alarm rule (causal mean over 3 windows against a threshold, one alarm per 5 minutes).

pub mod alarm;
pub mod encoder;
pub mod f16;
pub mod features;
pub mod gbm;
pub mod json;
pub mod kernels;
pub mod labelfree;
pub mod model;
pub mod npz;
pub mod s4d;
pub mod stream;

pub use encoder::{EncScratch, EncoderModel};
pub use model::Model;
pub use stream::{run_recording, Embedder, Streamer};

#[derive(Debug)]
pub enum Error {
    Format(String),
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Format(s) => write!(f, "format: {s}"),
            Error::Io(s) => write!(f, "io: {s}"),
        }
    }
}

impl std::error::Error for Error {}
