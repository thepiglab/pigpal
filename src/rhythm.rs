//! Rhythm watch: experimental warnings of cardiac emergencies from the Waveline stream.
//!
//! Runs in shadow mode: findings are shown and journaled, never sounded, and none
//! of this is validated on pigs. Two independent parts feed it:
//!
//! * Rules on the monitor's own readings: no heartbeat (monitor heart rate 0/1 with
//!   the ECG lead on), loss of the arterial pulse, very fast heart rate, ECG lead off.
//! * The ecgnet VT/VF boosted-tree model (human Holter and monitor ECG, 250 Hz, mV)
//!   on the raw ECG blocks, resampled to 250 Hz with an assumed gain. Out of
//!   distribution twice over: species and sample rate.
use crate::waveline::Record;
use anyhow::{anyhow, Result};
use ecgnet_rt::{
    alarm::Alarm,
    gbm::{Gbm, GbmStream},
};
use serde::Serialize;
use std::collections::BTreeMap;

/// ecgnet VT/VF trees (heads "detect" and "h2"), CC BY-NC-SA 4.0; see THIRD_PARTY.md.
const MODEL_NPZ: &[u8] = include_bytes!("../third_party/ecgnet-rt/models/gbm-vtvf.npz");

/// Assumed ECG gain. The byte scale is not calibrated: 0.01 mV per count puts the
/// typical 80–90 count QRS of the saved pig recordings near 0.85 mV.
pub const GAIN_MV_PER_COUNT: f32 = 0.01;
/// Observed resting value of the raw ECG bytes.
const BASELINE_COUNT: f32 = 128.0;
const FS_OUT: f64 = 250.0;
const WIN: usize = 2500;
const ECG_OFFSET: usize = 180;
const P1_OFFSET: usize = 668;
const HR_OFFSET: usize = 14;
/// Model false-alarm operating point, per hour on the human test set.
const FALSE_ALARMS_PER_HOUR: &str = "0.2";
/// The human thresholds at 0.2 false alarms/h (0.08 now, 0.50 within 2 min) fire
/// on stable pig ECG. In the one pig recording with an arrest (pig 6), the stable
/// two hours peaked at 0.63 / 0.52 and the terminal event held 0.86–0.96 / 0.65–0.86.
/// Provisional floors until more recordings are checked.
const PIG_VTVF_FLOOR: f64 = 0.65;
const PIG_VTVF_RISK_FLOOR: f64 = 0.60;
/// Windows with more missing signal than this pause the model findings.
const MAX_MISSING: f64 = 0.5;
/// A finding stays up until its condition has been absent this long.
const CLEAR_AFTER_S: f64 = 15.0;
/// Receipt gaps longer than this are filled with missing samples.
const GAP_S: f64 = 3.0;
/// After this long without data the model context restarts.
const RESET_GAP_S: f64 = 30.0 * 60.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Watch,
    Alarm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    NoHeartbeat,
    VtVf,
    PulseLost,
    VtVfRisk,
    FastRate,
    LeadOff,
}

impl Condition {
    pub fn title(self) -> &'static str {
        match self {
            Self::NoHeartbeat => "No heartbeat detected",
            Self::VtVf => "Possible VT/VF",
            Self::PulseLost => "Arterial pulse lost",
            Self::VtVfRisk => "VT/VF risk rising",
            Self::FastRate => "Very fast heart rate",
            Self::LeadOff => "ECG lead off",
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::NoHeartbeat => "no_heartbeat",
            Self::VtVf => "vt_vf",
            Self::PulseLost => "pulse_lost",
            Self::VtVfRisk => "vt_vf_risk",
            Self::FastRate => "fast_rate",
            Self::LeadOff => "lead_off",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub condition: Condition,
    pub level: Level,
    /// Stream time (seconds since the segment started) when the finding began.
    pub since_s: f64,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub enum Change {
    Started(Finding),
    /// A finding that stayed active but changed level (pulse loss escalates).
    Escalated(Finding),
    Cleared {
        condition: Condition,
        since_s: f64,
    },
}

/// One scored ECG window, for the journal.
#[derive(Clone, Debug, Serialize)]
pub struct WindowScore {
    pub end_s: f64,
    pub p_now: f64,
    pub p_soon: f64,
    pub smoothed_now: f64,
    pub smoothed_soon: f64,
    pub missing_fraction: f64,
    pub input_hz: f64,
}

#[derive(Default)]
pub struct Update {
    pub changes: Vec<Change>,
    pub windows: Vec<WindowScore>,
}

/// Snapshot for the UI.
#[derive(Clone, Debug)]
pub struct Status {
    pub level: Level,
    /// Most severe first.
    pub findings: Vec<Finding>,
    pub smoothed_now: Option<f64>,
    pub smoothed_soon: Option<f64>,
    pub threshold_now: f64,
    pub threshold_soon: f64,
    /// Seconds of ECG still needed before the first VT/VF score.
    pub warmup_left_s: Option<f64>,
    /// Scored before, but the latest window had too little usable ECG.
    pub model_paused: bool,
}

pub struct RhythmWatch {
    gbm: Gbm,
    stream: GbmStream,
    head_now: usize,
    head_soon: usize,
    alarm_now: Alarm,
    alarm_soon: Alarm,
    resampler: Resampler,
    window: Vec<f32>,
    windows: u64,
    smoothed: Option<(f64, f64)>,
    absent_since: BTreeMap<Condition, f64>,
    last_rx_s: Option<f64>,
    interval_s: f64,
    prev_ecg: Option<Vec<u8>>,
    rules: Rules,
    active: BTreeMap<Condition, Finding>,
}

impl RhythmWatch {
    pub fn new() -> Result<Self> {
        let gbm = Gbm::from_npz(MODEL_NPZ).map_err(|e| anyhow!("VT/VF model: {e}"))?;
        let head_now = gbm
            .head("detect")
            .ok_or_else(|| anyhow!("VT/VF model has no detect head"))?;
        let head_soon = gbm
            .head("h2")
            .ok_or_else(|| anyhow!("VT/VF model has no h2 head"))?;
        let thr = |h| {
            gbm.threshold(h, FALSE_ALARMS_PER_HOUR)
                .ok_or_else(|| anyhow!("VT/VF model has no {h} threshold"))
        };
        let (thr_now, thr_soon) = (thr("detect")?, thr("h2")?);
        Ok(Self {
            stream: GbmStream::new(),
            head_now,
            head_soon,
            alarm_now: Alarm::new(thr_now.max(PIG_VTVF_FLOOR), 3, 30),
            alarm_soon: Alarm::new(thr_soon.max(PIG_VTVF_RISK_FLOOR), 3, 30),
            gbm,
            resampler: Resampler::new(),
            window: Vec::with_capacity(WIN),
            windows: 0,
            smoothed: None,
            absent_since: BTreeMap::new(),
            last_rx_s: None,
            interval_s: 0.96,
            prev_ecg: None,
            rules: Rules::default(),
            active: BTreeMap::new(),
        })
    }

    /// Feed one complete record received at `at_s` (seconds since segment start).
    pub fn push(&mut self, record: &Record, at_s: f64) -> Update {
        let mut update = Update::default();
        let ecg = slice(record, ECG_OFFSET).unwrap_or(&[]);
        if let Some(last) = self.last_rx_s {
            let gap = at_s - last;
            if (0.5..=1.5).contains(&gap) {
                self.interval_s += 0.05 * (gap - self.interval_s);
            } else if gap > RESET_GAP_S {
                self.restart();
            } else if gap > GAP_S {
                let missing = ((gap / self.interval_s).round() as usize).saturating_sub(1);
                let per = ecg.len().max(72);
                for _ in 0..missing {
                    self.feed(&vec![f32::NAN; per], at_s, &mut update);
                }
                self.prev_ecg = None;
            }
        }
        self.last_rx_s = Some(at_s);
        let lead_off = lead_off(record, ecg);
        // A repeated non-flat block is a resend, not new signal.
        let repeat = self.prev_ecg.as_deref() == Some(ecg) && range(ecg) > 0;
        let samples: Vec<f32> = if lead_off || repeat {
            vec![f32::NAN; ecg.len()]
        } else {
            ecg.iter()
                .map(|&b| (b as f32 - BASELINE_COUNT) * GAIN_MV_PER_COUNT)
                .collect()
        };
        self.prev_ecg = Some(ecg.to_vec());
        self.feed(&samples, at_s, &mut update);
        let model = self.smoothed.map(|(now, soon)| {
            (
                now > self.alarm_now.threshold,
                soon > self.alarm_soon.threshold,
                now,
                soon,
            )
        });
        let wanted = self.rules.evaluate(record, ecg, lead_off, at_s, model);
        self.reconcile(wanted, at_s, &mut update);
        update
    }

    pub fn status(&self) -> Status {
        let mut findings: Vec<Finding> = self.active.values().cloned().collect();
        findings.sort_by(|a, b| b.level.cmp(&a.level).then(a.condition.cmp(&b.condition)));
        let collected = self.window.len() as f64 / FS_OUT;
        Status {
            level: findings.first().map_or(Level::Ok, |f| f.level),
            findings,
            smoothed_now: self.smoothed.map(|s| s.0),
            smoothed_soon: self.smoothed.map(|s| s.1),
            threshold_now: self.alarm_now.threshold,
            threshold_soon: self.alarm_soon.threshold,
            warmup_left_s: (self.windows < 3)
                .then(|| (30.0 - self.windows as f64 * 10.0 - collected).max(0.0)),
            model_paused: self.windows >= 3 && self.smoothed.is_none(),
        }
    }

    fn restart(&mut self) {
        self.stream.reset();
        self.alarm_now.reset();
        self.alarm_soon.reset();
        self.resampler = Resampler::new();
        self.window.clear();
        self.smoothed = None;
        self.prev_ecg = None;
    }

    fn feed(&mut self, samples: &[f32], at_s: f64, update: &mut Update) {
        let input_hz = samples.len().max(1) as f64 / self.interval_s;
        let mut out = Vec::new();
        self.resampler.push(samples, input_hz / FS_OUT, &mut out);
        for s in out {
            self.window.push(s);
            if self.window.len() == WIN {
                update.windows.push(self.score(at_s, input_hz));
                self.window.clear();
            }
        }
    }

    fn score(&mut self, end_s: f64, input_hz: f64) -> WindowScore {
        let mut p = vec![0.0; self.gbm.heads.len()];
        let missing = self.window.iter().filter(|s| !s.is_finite()).count();
        self.stream.push(&self.gbm, &self.window, &mut p);
        let (p_now, p_soon) = (p[self.head_now], p[self.head_soon]);
        let (smoothed_now, _) = self.alarm_now.push(p_now);
        let (smoothed_soon, _) = self.alarm_soon.push(p_soon);
        self.windows += 1;
        let missing_fraction = missing as f64 / WIN as f64;
        // Three windows (30 s) before the smoothed score means anything, and no
        // score from a window that is mostly missing signal.
        self.smoothed = (self.windows >= 3 && missing_fraction <= MAX_MISSING)
            .then_some((smoothed_now, smoothed_soon));
        WindowScore {
            end_s,
            p_now,
            p_soon,
            smoothed_now,
            smoothed_soon,
            missing_fraction,
            input_hz,
        }
    }

    fn reconcile(
        &mut self,
        wanted: Vec<(Condition, Level, String)>,
        at_s: f64,
        update: &mut Update,
    ) {
        let keep: Vec<Condition> = wanted.iter().map(|w| w.0).collect();
        self.absent_since.retain(|c, _| !keep.contains(c));
        let absent: Vec<Condition> = self
            .active
            .keys()
            .filter(|c| !keep.contains(c))
            .copied()
            .collect();
        for condition in absent {
            let since = *self.absent_since.entry(condition).or_insert(at_s);
            if at_s - since >= CLEAR_AFTER_S {
                self.absent_since.remove(&condition);
                let f = self.active.remove(&condition).unwrap();
                update.changes.push(Change::Cleared {
                    condition,
                    since_s: f.since_s,
                });
            }
        }
        for (condition, level, detail) in wanted {
            match self.active.get_mut(&condition) {
                Some(f) => {
                    f.detail = detail;
                    if level > f.level {
                        f.level = level;
                        update.changes.push(Change::Escalated(f.clone()));
                    }
                }
                None => {
                    let f = Finding {
                        condition,
                        level,
                        since_s: at_s,
                        detail,
                    };
                    update.changes.push(Change::Started(f.clone()));
                    self.active.insert(condition, f);
                }
            }
        }
    }
}

fn slice(record: &Record, offset: usize) -> Option<&[u8]> {
    record
        .signal_slices
        .iter()
        .find(|s| s.offset == offset)
        .map(|s| s.samples.as_slice())
}

fn range(x: &[u8]) -> u8 {
    match (x.iter().max(), x.iter().min()) {
        (Some(a), Some(b)) => a - b,
        _ => 0,
    }
}

/// ECG state byte 127 was seen with the leads removed (60 while reading). A flat
/// block alone is not lead off: pig 6's asystole was flat with the lead still on.
fn lead_off(record: &Record, ecg: &[u8]) -> bool {
    record.channel_status.ecg == 127 || ecg.is_empty()
}

fn heart_rate(record: &Record) -> Option<f64> {
    record
        .fields
        .iter()
        .find(|f| f.offset == HR_OFFSET)
        .and_then(|f| f.value)
        .filter(|v| (0.0..400.0).contains(v))
}

/// Durations a condition must hold before it is reported.
const NO_BEAT_S: f64 = 5.0;
const LEAD_OFF_S: f64 = 5.0;
const LEAD_SETTLE_S: f64 = 15.0;
const FAST_BPM: f64 = 180.0;
const FAST_S: f64 = 10.0;
/// Arterial pulsatility in raw P1 counts per block.
const PULSE_PRESENT: u8 = 15;
const PULSE_ABSENT: u8 = 5;
/// The line counts as connected after this much pulsatile signal.
const PULSE_CONNECTED_S: f64 = 30.0;
/// A blood draw or flush also flattens the line; only a longer loss escalates.
const PULSE_LOST_S: f64 = 10.0;
const PULSE_LOST_ALARM_S: f64 = 45.0;
const PULSE_BACK_S: f64 = 3.0;

#[derive(Default)]
struct Rules {
    no_beat_since: Option<f64>,
    lead_on_since: Option<f64>,
    rate_seen: bool,
    lead_off_since: Option<f64>,
    had_ecg: bool,
    fast_since: Option<f64>,
    pulsatile_s: f64,
    p1_connected: bool,
    p1_absent_since: Option<f64>,
    p1_present_since: Option<f64>,
    p1_lost: bool,
    last_at: Option<f64>,
}

impl Rules {
    fn evaluate(
        &mut self,
        record: &Record,
        _ecg: &[u8],
        lead_off: bool,
        at: f64,
        model: Option<(bool, bool, f64, f64)>,
    ) -> Vec<(Condition, Level, String)> {
        let dt = self.last_at.map_or(0.0, |l| (at - l).clamp(0.0, 1.5));
        self.last_at = Some(at);
        let mut out = Vec::new();
        let hr = heart_rate(record);
        let held = |since: &mut Option<f64>, cond: bool| -> f64 {
            if cond {
                at - *since.get_or_insert(at)
            } else {
                *since = None;
                0.0
            }
        };

        // ECG lead.
        if !lead_off {
            self.had_ecg = true;
            if hr.is_some_and(|h| h > 1.0) {
                self.rate_seen = true;
            }
        } else {
            self.rate_seen = false;
        }
        let lead_on_for = held(&mut self.lead_on_since, !lead_off);
        if held(&mut self.lead_off_since, lead_off && self.had_ecg) >= LEAD_OFF_S {
            out.push((
                Condition::LeadOff,
                Level::Watch,
                "The monitor reports the ECG lead off. Rhythm checks are paused until it is back."
                    .into(),
            ));
        }

        // Arterial pulse (P1 waveform pulsatility), once the line has been seen working.
        let p1 = slice(record, P1_OFFSET).map(range).unwrap_or(0);
        if p1 >= PULSE_PRESENT {
            self.pulsatile_s += dt;
            if self.pulsatile_s >= PULSE_CONNECTED_S {
                self.p1_connected = true;
            }
        }
        let absent_for = held(
            &mut self.p1_absent_since,
            self.p1_connected && p1 < PULSE_ABSENT,
        );
        let present_for = held(&mut self.p1_present_since, p1 >= PULSE_PRESENT);
        if absent_for >= PULSE_LOST_S {
            self.p1_lost = true;
        }
        if self.p1_lost && present_for >= PULSE_BACK_S {
            self.p1_lost = false;
        }
        if self.p1_lost {
            let lost_for = self.p1_absent_since.map_or(0.0, |s| at - s);
            let ecg_active = !lead_off && hr.is_some_and(|h| h > 1.0);
            let detail = if ecg_active {
                "Arterial waveform is flat while the ECG still shows a rhythm. Check for a pulseless rhythm, or a flushed or clamped line."
            } else {
                "Arterial waveform is flat. Check the patient, then the line and transducer."
            };
            let level = if lost_for >= PULSE_LOST_ALARM_S {
                Level::Alarm
            } else {
                Level::Watch
            };
            out.push((Condition::PulseLost, level, detail.into()));
        }

        // No heartbeat: the monitor's own rate reads 0/1 while the lead is on, after
        // it had counted beats on this lead. A freshly attached lead also reads 0
        // until the monitor locks on.
        let no_beat =
            lead_on_for >= LEAD_SETTLE_S && self.rate_seen && hr.is_some_and(|h| h <= 1.0);
        if held(&mut self.no_beat_since, no_beat) >= NO_BEAT_S {
            let detail = if self.p1_lost {
                "Monitor heart rate is 0 and the arterial pulse is gone."
            } else {
                "Monitor heart rate is 0 with the ECG lead connected."
            };
            out.push((Condition::NoHeartbeat, Level::Alarm, detail.into()));
        }

        // Very fast rate from the monitor.
        if !lead_off {
            if let Some(h) = hr {
                if held(&mut self.fast_since, h >= FAST_BPM) >= FAST_S {
                    out.push((
                        Condition::FastRate,
                        Level::Watch,
                        format!("Monitor heart rate {h:.0} bpm for at least {FAST_S:.0} s."),
                    ));
                }
            }
        } else {
            self.fast_since = None;
        }

        // VT/VF model, smoothed over 30 s.
        if let Some((now, soon, p_now, p_soon)) = model {
            if lead_off {
                // No signal to score.
            } else if now {
                out.push((
                    Condition::VtVf,
                    Level::Alarm,
                    format!(
                        "Model score {:.0}% over the last 30 s. Check the ECG trace now.",
                        p_now * 100.0
                    ),
                ));
            } else if soon {
                out.push((
                    Condition::VtVfRisk,
                    Level::Watch,
                    format!(
                        "Model score for onset within 2 min: {:.0}%.",
                        p_soon * 100.0
                    ),
                ));
            }
        }
        out
    }
}

/// Streaming band-limited interpolation (Lanczos, a = 3) from the monitor's rate
/// up to 250 Hz. Any missing sample under the kernel makes the output missing.
struct Resampler {
    buf: Vec<f32>,
    /// Absolute index of buf[0].
    base: usize,
    /// Next output position, in absolute input samples.
    pos: f64,
}

const LANCZOS_A: isize = 3;

impl Resampler {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            base: 0,
            pos: 0.0,
        }
    }
    /// `step` = input samples per output sample.
    fn push(&mut self, input: &[f32], step: f64, out: &mut Vec<f32>) {
        self.buf.extend_from_slice(input);
        let end = self.base + self.buf.len();
        while (self.pos.floor() as isize + LANCZOS_A) < end as isize {
            let i0 = self.pos.floor() as isize;
            let frac = self.pos - i0 as f64;
            let mut acc = 0.0f64;
            let mut wsum = 0.0f64;
            let mut missing = false;
            for k in (1 - LANCZOS_A)..=LANCZOS_A {
                let idx = i0 + k;
                if idx < self.base as isize {
                    continue;
                }
                let x = self.buf[(idx - self.base as isize) as usize];
                let w = lanczos(k as f64 - frac);
                if w.abs() < 1e-12 {
                    continue;
                }
                if !x.is_finite() {
                    missing = true;
                    break;
                }
                acc += w * x as f64;
                wsum += w;
            }
            out.push(if missing || wsum.abs() < 1e-9 {
                f32::NAN
            } else {
                (acc / wsum) as f32
            });
            self.pos += step;
        }
        let keep_from = (self.pos.floor() as isize - LANCZOS_A).max(self.base as isize) as usize;
        let drop = keep_from - self.base;
        if drop > 0 {
            self.buf.drain(..drop);
            self.base = keep_from;
        }
    }
}

fn lanczos(x: f64) -> f64 {
    let a = LANCZOS_A as f64;
    if x.abs() < 1e-12 {
        1.0
    } else if x.abs() >= a {
        0.0
    } else {
        let px = std::f64::consts::PI * x;
        a * px.sin() * (px / a).sin() / (px * px)
    }
}

/// Offline check of a saved session: every finding the watch would have raised.
#[derive(Debug, Serialize)]
pub struct ReplayReport {
    pub records: usize,
    pub hours: f64,
    pub windows: usize,
    pub findings: Vec<ReplayFinding>,
    /// Started findings per hour, by condition.
    pub per_hour: BTreeMap<&'static str, f64>,
    pub max_window: Option<WindowScore>,
    /// Every scored window, oldest first.
    pub scores: Vec<WindowScore>,
}

#[derive(Debug, Serialize)]
pub struct ReplayFinding {
    pub condition: Condition,
    pub level: Level,
    pub started_utc: chrono::DateTime<chrono::Utc>,
    pub duration_s: f64,
    pub detail: String,
}

/// Replay a capture through a fresh watch, using receipt times.
pub fn replay(capture: &crate::replay::Capture) -> Result<ReplayReport> {
    let mut watch = RhythmWatch::new()?;
    let start = capture.start;
    let mut open: BTreeMap<Condition, usize> = BTreeMap::new();
    let mut findings: Vec<ReplayFinding> = Vec::new();
    let mut windows = 0;
    let mut max_window: Option<WindowScore> = None;
    let mut scores = Vec::new();
    let mut last_s = 0.0;
    for frame in &capture.frames {
        let at = (frame.utc - start).num_microseconds().unwrap_or(0) as f64 / 1e6;
        last_s = at;
        let update = watch.push(&frame.record, at);
        windows += update.windows.len();
        for w in update.windows {
            if max_window
                .as_ref()
                .is_none_or(|m| w.smoothed_now > m.smoothed_now)
            {
                max_window = Some(w.clone());
            }
            scores.push(w);
        }
        for change in update.changes {
            match change {
                Change::Started(f) => {
                    open.insert(f.condition, findings.len());
                    findings.push(ReplayFinding {
                        condition: f.condition,
                        level: f.level,
                        started_utc: frame.utc,
                        duration_s: 0.0,
                        detail: f.detail,
                    });
                }
                Change::Escalated(f) => {
                    if let Some(&i) = open.get(&f.condition) {
                        findings[i].level = f.level;
                    }
                }
                Change::Cleared { condition, since_s } => {
                    if let Some(i) = open.remove(&condition) {
                        findings[i].duration_s = at - since_s;
                    }
                }
            }
        }
    }
    for (_, i) in open {
        let since = (findings[i].started_utc - start).num_milliseconds() as f64 / 1e3;
        findings[i].duration_s = last_s - since;
    }
    let hours = (capture.end - start).num_milliseconds() as f64 / 3.6e6;
    let mut per_hour = BTreeMap::new();
    for f in &findings {
        *per_hour.entry(f.condition.key()).or_insert(0.0) += 1.0 / hours.max(1e-9);
    }
    Ok(ReplayReport {
        records: capture.frames.len(),
        hours,
        windows,
        findings,
        per_hour,
        max_window,
        scores,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ecg` gets the sample index across records, so consecutive blocks differ.
    fn record(
        k: usize,
        hr: u16,
        ecg: impl Fn(usize) -> u8,
        p1: impl Fn(usize) -> u8,
        ecg_state: u8,
    ) -> Record {
        let mut b = vec![0u8; crate::waveline::RECORD_LEN];
        b[..4].copy_from_slice(&crate::waveline::MAGIC);
        b[4..8].copy_from_slice(&(crate::waveline::RECORD_LEN as u32).to_le_bytes());
        b[14..16].copy_from_slice(&hr.to_le_bytes());
        b[89] = ecg_state;
        for i in 0..72 {
            b[180 + i] = ecg(k * 72 + i);
        }
        for i in 0..128 {
            b[668 + i] = p1(i);
        }
        Record::decode(&b, 0).unwrap()
    }
    fn beat(i: usize) -> u8 {
        // About 90 bpm at 72 samples per 0.96 s.
        if i % 50 < 3 {
            210
        } else {
            128 + (i % 7) as u8
        }
    }
    fn pulse(i: usize) -> u8 {
        100 + ((i as f64 / 128.0 * std::f64::consts::TAU).sin() * 40.0) as u8
    }
    fn run(w: &mut RhythmWatch, from: usize, n: usize, r: impl Fn(usize) -> Record) -> Vec<Change> {
        (from..from + n)
            .flat_map(|k| w.push(&r(k), k as f64 * 0.96).changes)
            .collect()
    }

    #[test]
    fn steady_sinus_stays_quiet_and_scores_windows() {
        let mut w = RhythmWatch::new().unwrap();
        let mut windows = 0;
        for k in 0..120 {
            let u = w.push(&record(k, 90, beat, pulse, 60), k as f64 * 0.96);
            windows += u.windows.len();
            assert!(u.changes.is_empty(), "{:?}", u.changes);
        }
        assert!(windows >= 10, "{windows}");
        let s = w.status();
        assert_eq!(s.level, Level::Ok);
        assert!(s.smoothed_now.is_some() && s.warmup_left_s.is_none());
    }

    #[test]
    fn monitor_rate_zero_with_lead_on_raises_no_heartbeat_then_clears() {
        let mut w = RhythmWatch::new().unwrap();
        run(&mut w, 0, 40, |k| record(k, 90, beat, pulse, 60));
        let changes = run(&mut w, 40, 8, |k| {
            record(k, 0, |i| 120 + (i % 9) as u8, pulse, 60)
        });
        assert!(changes.iter().any(|c| matches!(c, Change::Started(f) if f.condition == Condition::NoHeartbeat && f.level == Level::Alarm)));
        assert_eq!(w.status().level, Level::Alarm);
        let changes = run(&mut w, 48, 20, |k| record(k, 90, beat, pulse, 60));
        assert!(changes.iter().any(|c| matches!(
            c,
            Change::Cleared {
                condition: Condition::NoHeartbeat,
                ..
            }
        )));
    }

    #[test]
    fn lead_off_is_a_watch_not_an_asystole_alarm() {
        let mut w = RhythmWatch::new().unwrap();
        run(&mut w, 0, 20, |k| record(k, 90, beat, pulse, 60));
        run(&mut w, 20, 10, |k| record(k, 0, |_| 128, pulse, 127));
        let s = w.status();
        assert_eq!(s.level, Level::Watch);
        assert!(s.findings.iter().all(|f| f.condition == Condition::LeadOff));
    }

    #[test]
    fn freshly_attached_lead_reading_zero_is_not_asystole() {
        let mut w = RhythmWatch::new().unwrap();
        run(&mut w, 0, 10, |k| record(k, 0, |_| 128, pulse, 127));
        run(&mut w, 10, 30, |k| {
            record(k, 0, |i| 120 + (i % 9) as u8, pulse, 60)
        });
        assert!(w
            .status()
            .findings
            .iter()
            .all(|f| f.condition != Condition::NoHeartbeat));
    }

    #[test]
    fn repeated_blocks_are_treated_as_resends() {
        let mut w = RhythmWatch::new().unwrap();
        let same = record(0, 90, beat, pulse, 60);
        let scores: Vec<_> = (0..60)
            .flat_map(|k| w.push(&same, k as f64 * 0.96).windows)
            .collect();
        assert!(scores.iter().skip(1).all(|s| s.missing_fraction > 0.9));
    }

    #[test]
    fn arterial_pulse_loss_needs_a_working_line_and_escalates() {
        let mut w = RhythmWatch::new().unwrap();
        // Never-connected line: flat P1 is not a finding.
        run(&mut w, 0, 60, |k| record(k, 90, beat, |_| 0, 60));
        assert_eq!(w.status().level, Level::Ok);
        run(&mut w, 60, 40, |k| record(k, 90, beat, pulse, 60));
        run(&mut w, 100, 15, |k| record(k, 90, beat, |_| 3, 60));
        let f = &w.status().findings[0];
        assert_eq!((f.condition, f.level), (Condition::PulseLost, Level::Watch));
        assert!(f.detail.contains("pulseless"));
        let changes = run(&mut w, 115, 40, |k| record(k, 90, beat, |_| 3, 60));
        assert!(changes
            .iter()
            .any(|c| matches!(c, Change::Escalated(f) if f.level == Level::Alarm)));
        run(&mut w, 155, 25, |k| record(k, 90, beat, pulse, 60));
        assert_eq!(w.status().level, Level::Ok);
    }

    #[test]
    fn receipt_gaps_become_missing_samples_not_shifted_signal() {
        let mut w = RhythmWatch::new().unwrap();
        let mut scores = Vec::new();
        for k in (0..30).chain(60..120) {
            scores.extend(
                w.push(&record(k, 90, beat, pulse, 60), k as f64 * 0.96)
                    .windows,
            );
        }
        assert!(
            scores.iter().any(|s| s.missing_fraction > 0.5),
            "the 29-s gap is filled"
        );
    }

    #[test]
    fn resampler_reproduces_a_slow_sine() {
        let mut r = Resampler::new();
        let fs_in = 75.0;
        let input: Vec<f32> = (0..750)
            .map(|n| (n as f64 / fs_in * 5.0 * std::f64::consts::TAU).sin() as f32)
            .collect();
        let mut out = Vec::new();
        for chunk in input.chunks(72) {
            r.push(chunk, fs_in / FS_OUT, &mut out);
        }
        assert!(out.len() > 2400);
        for (m, &y) in out.iter().enumerate().skip(10) {
            let t = m as f64 / FS_OUT;
            let want = (t * 5.0 * std::f64::consts::TAU).sin() as f32;
            assert!((y - want).abs() < 0.02, "sample {m}: {y} vs {want}");
        }
    }
}
