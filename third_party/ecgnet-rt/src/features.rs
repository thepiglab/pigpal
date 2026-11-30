//! Port of `ecgnet.features.window_features` (all 49 columns) for one 10-second window at 250 Hz: signal quality,
//! a Pan-Tompkins-style QRS detector, rhythm statistics, median-beat morphology and spectral / VF-type measures.
//!
//! The port follows the Python line by line, in float64, with the same zero-phase Butterworth filters (scipy
//! `sosfiltfilt` with even padding; coefficients computed by scipy for 250 Hz and written below), scipy's
//! `uniform_filter1d` running sum and numpy's float32 FFT for the spectrum (computed here in float64 from the same
//! float32 input, then rounded to float32 as numpy's result is). Sums inside numba-compiled Python functions are
//! sequential and so are these; sums numpy does pairwise are done pairwise. Windows other than 2500 samples at
//! 250 Hz are not supported (the filter coefficients are for 250 Hz).

use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

pub const F: usize = 49;
pub const FS: f64 = 250.0;
pub const WIN: usize = 2500;

pub const FEATURE_NAMES: [&str; F] = [
    "sq_frac_nan", "sq_frac_flat", "sq_frac_sat", "sq_std", "sq_range_p99_p1", "sq_bw_power_rel", "sq_hf_power_rel",
    "sq_qrs_snr", "rr_n_beats", "rr_hr_mean", "rr_median_s", "rr_sdnn_s", "rr_rmssd_s", "rr_pnn50", "rr_cv",
    "rr_min_s", "rr_max_s", "rr_frac_premature", "rr_frac_long", "rr_irregularity", "rr_longest_gap_s", "qrs_r_amp",
    "qrs_r_amp_abs", "qrs_width_s", "iso_level", "st_j60", "st_j80", "st_level", "st_slope", "st_level_norm", "t_amp",
    "t_r_ratio", "beat_corr_mean", "beat_frac_lowcorr", "r_amp_cv", "st_level_sd", "bp_rel_0p5_3", "bp_rel_3_8",
    "bp_rel_8_15", "bp_rel_15_40", "spec_dom_freq", "spec_entropy", "spec_conc_dom", "wave_zcr", "wave_kurtosis",
    "wave_line_length", "wave_line_length_norm", "wave_tcsc", "wave_vf_leakage",
];
pub const O_RR: usize = 8;
pub const O_MO: usize = 21;
pub const O_SP: usize = 36;

const FLAT_EPS: f64 = 1e-4;
const FLAT_RUN_S: f64 = 0.3;
const MIN_QRS_MV: f64 = 0.03;
const C_THR: f64 = 0.3;
const STANDOUT: f64 = 3.0;
const MAX_TEMPLATE_BEATS: usize = 48;

// scipy.signal.butter(2, ..., btype="band", output="sos") at 250 Hz and sosfilt_zi of each
const SOS_CLEAN: [[f64; 6]; 2] = [
    [0.1424442454075173, 0.2848884908150346, 0.1424442454075173, 1.0, -0.6856000535320614, 0.26069603227349614],
    [1.0, -2.0, 1.0, 1.0, -1.9822347503854438, 0.9823948462782603],
];
const ZI_CLEAN: [[f64; 2]; 2] = [[0.848306868653468, -0.11584063899872762], [-0.9907511140609854, 0.9907511140609854]];
const SOS_QRS: [[f64; 6]; 2] = [
    [0.02785976611713604, 0.05571953223427208, 0.02785976611713604, 1.0, -1.507124580857335, 0.669275232053083],
    [1.0, -2.0, 1.0, 1.0, -1.8578568140280542, 0.8769478981924123],
];
const ZI_QRS: [[f64; 2]; 2] = [[0.6593965825114927, -0.432103886091244], [-0.6872563486286287, 0.6872563486286287]];

#[inline]
fn ifs(c: f64) -> i64 {
    (c * FS) as i64 // int(c * fs)
}
#[inline]
fn ifs5(c: f64) -> i64 {
    (c * FS + 0.5) as i64 // int(c * fs + 0.5)
}

/// a * b + c with one rounding. Hardware FMA where the target has it; on wasm32 (no f64 FMA instruction, and the
/// library fallback is slow) the exact product by Dekker's splitting plus a two-sum, which agrees with a true FMA
/// except in rare double-rounding ties.
#[inline(always)]
fn fmadd(a: f64, b: f64, c: f64) -> f64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        a.mul_add(b, c)
    }
    #[cfg(target_arch = "wasm32")]
    {
        const SPLIT: f64 = 134_217_729.0; // 2^27 + 1
        let p = a * b;
        let (ah, al) = { let t = SPLIT * a; let h = t - (t - a); (h, a - h) };
        let (bh, bl) = { let t = SPLIT * b; let h = t - (t - b); (h, b - h) };
        let e = ((ah * bh - p) + ah * bl + al * bh) + al * bl; // p + e = a * b exactly
        let s = p + c;
        let bb = s - p;
        let t = (p - (s - bb)) + (c - bb); // s + t = p + c exactly
        s + (t + e)
    }
}

/// numpy's pairwise summation (float64, contiguous).
pub fn np_sum(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        let mut r = 0.0;
        for &v in a {
            r += v;
        }
        r
    } else if n <= 128 {
        let mut r = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]];
        let mut i = 8;
        while i < n - (n % 8) {
            for j in 0..8 {
                r[j] += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        res
    } else {
        let mut n2 = n / 2;
        n2 -= n2 % 8;
        np_sum(&a[..n2]) + np_sum(&a[n2..])
    }
}

fn seq_sum(a: &[f64]) -> f64 {
    let mut s = 0.0;
    for &v in a {
        s += v;
    }
    s
}
fn seq_mean(a: &[f64]) -> f64 {
    seq_sum(a) / a.len() as f64
}
/// numba's array.std(): sequential mean, sequential sum of squared deviations, population.
fn seq_std(a: &[f64]) -> f64 {
    let m = seq_mean(a);
    let mut s = 0.0;
    for &v in a {
        s += (v - m) * (v - m);
    }
    (s / a.len() as f64).sqrt()
}
fn median_of(buf: &mut [f64]) -> f64 {
    let n = buf.len();
    buf.sort_by(|a, b| a.total_cmp(b));
    if n % 2 == 1 {
        buf[n / 2]
    } else {
        0.5 * (buf[n / 2 - 1] + buf[n / 2])
    }
}

/// scipy.signal.sosfiltfilt(sos, x, padtype="even", padlen=padlen) for 2 sections, into y (ext: scratch).
fn sosfiltfilt(sos: &[[f64; 6]; 2], zi: &[[f64; 2]; 2], x: &[f64], padlen: usize, ext: &mut Vec<f64>, y: &mut [f64]) {
    let t = x.len();
    ext.clear();
    for i in (1..=padlen).rev() {
        ext.push(x[i]);
    }
    ext.extend_from_slice(x);
    for i in 0..padlen {
        ext.push(x[t - 2 - i]);
    }
    let run = |e: &mut [f64], x0: f64| {
        let mut z = [[zi[0][0] * x0, zi[0][1] * x0], [zi[1][0] * x0, zi[1][1] * x0]];
        for v in e.iter_mut() {
            let mut xc = *v;
            for s in 0..2 {
                // fused multiply-adds as clang compiles scipy's sosfilt loop: with these, both the macOS and the
                // Linux references are reproduced on every fixture window (plain arithmetic misses one window
                // whose detection function sits at rounding-noise level)
                let xn = fmadd(sos[s][0], xc, z[s][0]);
                z[s][0] = fmadd(sos[s][1], xc, -(sos[s][4] * xn)) + z[s][1];
                z[s][1] = fmadd(sos[s][2], xc, -(sos[s][5] * xn));
                xc = xn;
            }
            *v = xc;
        }
    };
    let x0 = ext[0];
    run(ext, x0);
    ext.reverse();
    let y0 = ext[0];
    run(ext, y0);
    ext.reverse();
    y.copy_from_slice(&ext[padlen..padlen + t]);
}

/// scipy.ndimage.uniform_filter1d(d, size, mode="constant") (cval 0), its running-sum algorithm.
fn uniform_filter(d: &[f64], size: usize, out: &mut [f64]) {
    let n = d.len();
    let s1 = size / 2;
    let s2 = size - s1 - 1;
    let at = |i: isize| -> f64 { if i < 0 || i as usize >= n { 0.0 } else { d[i as usize] } };
    let mut tmp = 0.0;
    for k in -(s1 as isize)..=(s2 as isize) {
        tmp += at(k);
    }
    out[0] = tmp / size as f64;
    for ll in 1..n {
        let l2 = ll as isize + s2 as isize;
        let l1 = ll as isize - s1 as isize - 1;
        tmp += at(l2) - at(l1);
        out[ll] = tmp / size as f64;
    }
}

fn low_quartile(feat: &[f64], pk: &[i64], i0: usize, i1: usize, buf: &mut Vec<f64>) -> f64 {
    if i1 < i0 + 4 {
        return f64::NAN;
    }
    buf.clear();
    for &p in &pk[i0..i1] {
        buf.push(feat[p as usize]);
    }
    buf.sort_by(|a, b| a.total_cmp(b));
    buf[(i1 - i0) / 4]
}

#[allow(clippy::too_many_arguments)]
fn pt_pass(
    feat: &[f64], pk: &[i64], m: usize, nsamp: i64, mut spk: f64, mut npk: f64, mut rr_ref: f64, q: &mut [i64],
    qv: &mut [f64], buf: &mut Vec<f64>,
) -> (usize, f64, f64, f64) {
    let refr = ifs(0.2);
    let twin = ifs(0.36);
    let pwin = ifs(0.28);
    let relearn = ifs(8.0);
    let mut hbuf = [spk; 8];
    let mut rrbuf = [0f64; 8];
    let (mut nh, mut nrr, mut nq) = (0usize, 0usize, 0usize);
    let mut last: i64 = (if m > 0 { pk[0] } else { 0 }) - refr;
    let mut vlast = 0.0;
    let mut sbi: i64 = -1;
    let mut js = 0usize;
    let mut i = 0usize;
    loop {
        let thr = npk + C_THR * (spk - npk);
        let end = i >= m;
        let p = if end { nsamp } else { pk[i] };
        let gap = p - last;
        let mut take: i64 = -1;
        if sbi >= 0 && ((rr_ref > 0.0 && gap as f64 > 1.66 * rr_ref) || gap > relearn) {
            let v = feat[pk[sbi as usize] as usize];
            if v > 0.5 * thr {
                take = sbi;
            } else if gap > relearn {
                while js < i && pk[js] < (last + twin).max(p - relearn) {
                    js += 1;
                }
                let lowq = low_quartile(feat, pk, js, i, buf);
                let mut big = 0;
                if !lowq.is_nan() {
                    for j in js..i {
                        let f = feat[pk[j] as usize];
                        if f >= STANDOUT * lowq && f >= 0.5 * v {
                            big += 1;
                        }
                    }
                }
                if big >= 3 {
                    take = sbi;
                    hbuf = [v; 8];
                    npk = npk.min(0.25 * v);
                }
            }
        }
        let back = take >= 0;
        if !back {
            if end {
                break;
            }
            let v = feat[p as usize];
            if nq > 0 && gap < pwin && v > thr && v > 1.5 * vlast {
                q[nq - 1] = p;
                qv[nq - 1] = v;
                last = p;
                vlast = v;
                if nh > 0 {
                    hbuf[(nh - 1) % 8] = v;
                }
                if nrr > 0 {
                    rrbuf[(nrr - 1) % 8] += gap as f64;
                }
                i += 1;
                continue;
            }
            let twave = gap < twin && v < 0.5 * vlast;
            if gap < refr || twave || !(v > thr) {
                if gap >= refr {
                    npk = 0.125 * v + 0.875 * npk;
                    if !twave && (sbi < 0 || v > feat[pk[sbi as usize] as usize]) {
                        sbi = i as i64;
                    }
                }
                i += 1;
                continue;
            }
            take = i as i64;
        }
        let tk = take as usize;
        let s = pk[tk];
        let v = feat[s as usize];
        hbuf[nh % 8] = v;
        nh += 1;
        let mut srt = hbuf;
        srt.sort_by(|a, b| a.total_cmp(b));
        spk = 0.5 * (srt[3] + srt[4]);
        if nq > 0 {
            rrbuf[nrr % 8] = (s - last) as f64;
            nrr += 1;
            let k = nrr.min(8);
            let mut r = [0f64; 8];
            r[..k].copy_from_slice(&rrbuf[..k]);
            r[..k].sort_by(|a, b| a.total_cmp(b));
            rr_ref = r[k / 2];
        }
        q[nq] = s;
        qv[nq] = v;
        nq += 1;
        last = s;
        vlast = v;
        sbi = -1;
        js = js.max(tk + 1);
        if back {
            for j in tk + 1..i {
                let d = pk[j] - s;
                let vj = feat[pk[j] as usize];
                if d >= refr && !(d < twin && vj < 0.5 * v) && (sbi < 0 || vj > feat[pk[sbi as usize] as usize]) {
                    sbi = j as i64;
                }
            }
        } else {
            i += 1;
        }
    }
    (nq, spk, npk, rr_ref)
}

fn localize(feat: &[f64], bp: &[f64], xm: &[f64], q: &[i64], nq: usize, out: &mut Vec<i64>) {
    let n = bp.len() as i64;
    let reach = ifs(0.2);
    let margin = ifs(0.04);
    let edge = ifs(0.04);
    let sep = ifs(0.15);
    let mut ipos = vec![0i64; nq];
    let mut ineg = vec![0i64; nq];
    let mut vpos = vec![0f64; nq];
    let mut vneg = vec![0f64; nq];
    for j in 0..nq {
        let p = q[j];
        let lo = (p - reach).max(if j == 0 { 0 } else { (q[j - 1] + p).div_euclid(2) });
        let hi = (p + reach + 1).min(if j == nq - 1 { n } else { (p + q[j + 1]).div_euclid(2) + 1 });
        let level = 0.5 * feat[p as usize];
        let mut a = p;
        while a > lo && feat[(a - 1) as usize] >= level {
            a -= 1;
        }
        let mut b = p + 1;
        while b < hi && feat[b as usize] >= level {
            b += 1;
        }
        let a = lo.max(a - margin) as usize;
        let b = hi.min(b + margin) as usize;
        vpos[j] = -1.0;
        let mut sharp = f64::NEG_INFINITY;
        let mut c = 0usize;
        for (k, &v) in bp[a..b].iter().enumerate() {
            let v = v.abs();
            if v > sharp {
                sharp = v;
                c = k;
            }
        }
        if !(sharp >= MIN_QRS_MV) {
            continue;
        }
        let seg = &xm[a..b];
        let (mut ip, mut im) = (0usize, 0usize);
        for k in 1..seg.len() {
            if seg[k] > seg[ip] {
                ip = k;
            }
            if seg[k] < seg[im] {
                im = k;
            }
        }
        let mn = |s: &[f64]| s.iter().cloned().fold(f64::INFINITY, f64::min);
        let mx = |s: &[f64]| s.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let vp = seg[ip] - mn(&seg[..ip + 1]).max(mn(&seg[ip..]));
        let vn = mx(&seg[..im + 1]).min(mx(&seg[im..])) - seg[im];
        if vp.max(vn) < 0.5 * sharp {
            ip = c;
            im = c;
        }
        ipos[j] = (a + ip) as i64;
        ineg[j] = (a + im) as i64;
        vpos[j] = vp.max(0.0);
        vneg[j] = vn;
    }
    let mut bal = 0.0;
    let mut cnt = 0;
    for j in 0..nq {
        if vpos[j] >= 0.0 && cnt < 16 {
            bal += if vpos[j] >= vneg[j] { 1.0 } else { -1.0 };
            cnt += 1;
        }
    }
    bal /= cnt.max(1) as f64;
    let mut dom = if bal >= 0.0 { 1 } else { -1 };
    let mut seen = 0;
    out.clear();
    for j in 0..nq {
        if vpos[j] < 0.0 {
            continue;
        }
        seen += 1;
        if seen > 16 {
            bal += 0.0625 * ((if vpos[j] >= vneg[j] { 1.0 } else { -1.0 }) - bal);
            if dom as f64 * bal < -0.3 {
                dom = -dom;
            }
        }
        let pos = if dom > 0 { vpos[j] >= 0.7 * vneg[j] } else { vpos[j] > vneg[j] / 0.7 };
        let r = if pos { ipos[j] } else { ineg[j] };
        if r < edge || r >= n - edge {
            continue;
        }
        if let Some(&l) = out.last() {
            if r - l < sep {
                continue;
            }
        }
        out.push(r);
    }
}

/// Reusable feature extractor (all buffers allocated once).
pub struct Features {
    fft: Arc<dyn Fft<f64>>,
    spec: Vec<Complex<f64>>,
    fft_scratch: Vec<Complex<f64>>,
    hann: Vec<f32>,
    taper: Vec<f64>,
    freqs: Vec<f64>,
    xi: Vec<f64>,
    xm: Vec<f64>,
    bp: Vec<f64>,
    d: Vec<f64>,
    feat: Vec<f64>,
    ext: Vec<f64>,
    cm: Vec<i32>,
    fin: Vec<bool>,
    pk: Vec<i64>,
    q: Vec<i64>,
    qv: Vec<f64>,
    peaks: Vec<i64>,
    tmp: Vec<f64>,
    tmp2: Vec<f64>,
    beats: Vec<f64>,
    tmpl: Vec<f64>,
    c: Vec<f64>,
}

impl Default for Features {
    fn default() -> Self {
        Self::new()
    }
}

impl Features {
    pub fn new() -> Features {
        let t = WIN;
        let mut planner = FftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(t);
        let sl = fft.get_inplace_scratch_len();
        let hann = (0..t)
            .map(|i| {
                let n = (1 - t as i64 + 2 * i as i64) as f64;
                (0.5 + 0.5 * (std::f64::consts::PI * n / (t - 1) as f64).cos()) as f32
            })
            .collect();
        let seg = (3.0 * FS) as usize;
        let mut taper = vec![1.0; seg];
        let nt = (seg / 2).min((0.25 * FS) as usize);
        for i in 0..nt {
            let r = 0.5 * (1.0 - (std::f64::consts::PI * i as f64 / nt as f64).cos());
            taper[i] = r;
            taper[seg - 1 - i] = r;
        }
        let val = 1.0 / (t as f64 * (1.0 / FS));
        let freqs = (0..t / 2 + 1).map(|i| i as f64 * val).collect();
        Features {
            fft,
            spec: vec![Complex::new(0.0, 0.0); t],
            fft_scratch: vec![Complex::new(0.0, 0.0); sl],
            hann,
            taper,
            freqs,
            xi: vec![0.0; t],
            xm: vec![0.0; t],
            bp: vec![0.0; t],
            d: vec![0.0; t],
            feat: vec![0.0; t],
            ext: Vec::with_capacity(t + 2 * FS as usize),
            cm: vec![0; t + 1],
            fin: vec![false; t],
            pk: vec![0; t],
            q: vec![0; t],
            qv: vec![0.0; t],
            peaks: Vec::with_capacity(t / 50 + 2),
            tmp: Vec::with_capacity(t),
            tmp2: Vec::with_capacity(t),
            beats: vec![0.0; MAX_TEMPLATE_BEATS * 202],
            tmpl: vec![0.0; 202],
            c: vec![0.0; t / 2 + 2],
        }
    }

    /// The 49 features of one window (2500 samples in mV, NaN allowed), as float32 with NaN for what cannot be
    /// computed (window_features of a [1, 2500] array).
    pub fn compute(&mut self, x: &[f32], out: &mut [f32; F]) {
        let t = WIN;
        assert_eq!(x.len(), t, "window_features port: 2500 samples at 250 Hz");
        let mut o = [f64::NAN; F];
        for i in 0..t {
            self.xi[i] = x[i] as f64;
            self.fin[i] = self.xi[i].is_finite();
        }
        self.quality(&mut o);
        let nfin = self.fin.iter().filter(|&&f| f).count();
        let use_ = nfin * 2 >= t;
        // fill non-finite samples by linear interpolation
        let has_miss = nfin < t;
        if has_miss {
            if nfin >= 2 {
                let mut prev: Option<usize> = None;
                let first = self.fin.iter().position(|&f| f).unwrap();
                let last = t - 1 - self.fin.iter().rev().position(|&f| f).unwrap();
                let mut i = 0;
                while i < t {
                    if self.fin[i] {
                        prev = Some(i);
                        i += 1;
                        continue;
                    }
                    if i < first {
                        self.xi[i] = self.xi[first];
                    } else if i > last {
                        self.xi[i] = self.xi[last];
                    } else {
                        let a = prev.unwrap();
                        let mut b = i + 1;
                        while !self.fin[b] {
                            b += 1;
                        }
                        let (fa, fb) = (self.xi[a], self.xi[b]);
                        let slope = (fb - fa) / (b - a) as f64;
                        for k in i..b {
                            let mut v = fmadd(slope, (k - a) as f64, fa);
                            if v.is_nan() {
                                v = slope * (k as f64 - b as f64) + fb;
                                if v.is_nan() && fa == fb {
                                    v = fa;
                                }
                            }
                            self.xi[k] = v;
                        }
                        i = b;
                        continue;
                    }
                    i += 1;
                }
            } else {
                self.xi.fill(0.0);
            }
            self.cm[0] = 0;
            for i in 0..t {
                self.cm[i + 1] = self.cm[i] + (!self.fin[i]) as i32;
            }
        }
        let mean = np_sum(&self.xi) / t as f64;
        for v in self.xi.iter_mut() {
            *v -= mean;
        }
        {
            let m2 = np_sum(&self.xi) / t as f64;
            self.tmp.clear();
            self.tmp.extend(self.xi.iter().map(|v| (v - m2) * (v - m2)));
            o[3] = (np_sum(&self.tmp) / t as f64).sqrt();
            let k1 = (0.01 * (t - 1) as f64) as usize;
            let k99 = (0.99 * (t - 1) as f64 + 0.5) as usize;
            self.tmp.clear();
            self.tmp.extend_from_slice(&self.xi);
            self.tmp.sort_by(|a, b| a.total_cmp(b));
            o[4] = self.tmp[k99] - self.tmp[k1];
        }
        // _qrs_signals
        sosfiltfilt(&SOS_CLEAN, &ZI_CLEAN, &self.xi, (FS as usize).min(t - 1), &mut self.ext, &mut self.xm);
        sosfiltfilt(&SOS_QRS, &ZI_QRS, &self.xi, ((0.25 * FS) as usize).min(t - 1), &mut self.ext, &mut self.bp);
        self.d[0] = 0.0;
        self.d[t - 1] = 0.0;
        for i in 1..t - 1 {
            let v = (self.bp[i + 1] - self.bp[i - 1]) * (FS / 2.0);
            self.d[i] = v * v;
        }
        uniform_filter(&self.d, ((0.12 * FS) as usize | 1).max(3), &mut self.feat);
        for v in self.feat.iter_mut() {
            *v = v.sqrt();
        }
        let snr = self.detect();
        o[7] = if snr.is_nan() { f64::NAN } else { snr.min(1e3) };
        if use_ {
            let mut orr = [f64::NAN; 13];
            self.rhythm(&mut orr, has_miss);
            o[O_RR..O_MO].copy_from_slice(&orr);
            let mut omo = [f64::NAN; 15];
            self.morph(orr[2], orr[1], &mut omo, has_miss);
            o[O_MO..O_SP].copy_from_slice(&omo);
        }
        self.spectral(&mut o);
        if !use_ {
            for v in o[3..].iter_mut() {
                *v = f64::NAN;
            }
        }
        for (d, &v) in out.iter_mut().zip(o.iter()) {
            let f = v as f32;
            *d = if f.is_finite() { f } else { f32::NAN };
        }
    }

    /// Debugging aid: (demeaned filled signal, 0.5-40 Hz, 5-20 Hz, detection function) of the last window.
    pub fn signals(&self) -> (&[f64], &[f64], &[f64], &[f64]) {
        (&self.xi, &self.xm, &self.bp, &self.feat)
    }

    fn quality(&mut self, o: &mut [f64; F]) {
        let t = WIN;
        let x = &self.xi;
        let nfin = self.fin.iter().filter(|&&f| f).count();
        o[0] = 1.0 - nfin as f64 / t as f64;
        let k = (t - 1).min(((FLAT_RUN_S * FS) as usize).max(2));
        // c[i] = number of "unchanged" steps among the first i
        let c = &mut self.tmp;
        c.clear();
        c.push(0.0);
        let mut acc = 0usize;
        for i in 0..t - 1 {
            if (x[i + 1] - x[i]).abs() < FLAT_EPS {
                acc += 1;
            }
            c.push(acc as f64);
        }
        let mut nfull = 0usize;
        let mut starts = 0usize;
        let mut prevf = false;
        for i in 0..t - k {
            let f = c[i + k] - c[i] == k as f64;
            if f {
                nfull += 1;
                if i == 0 || !prevf {
                    starts += 1;
                }
            }
            prevf = f;
        }
        o[1] = (nfull + k * starts) as f64 / t as f64;
        let mut hi = f64::NEG_INFINITY;
        let mut lo = f64::INFINITY;
        for i in 0..t {
            if self.fin[i] {
                hi = hi.max(x[i]);
                lo = lo.min(x[i]);
            }
        }
        let at = |i: usize| x[i] >= hi - FLAT_EPS || x[i] <= lo + FLAT_EPS;
        // pair[i] = at[i] & at[i+1], i < t-1
        let pair = |i: usize| at(i) && at(i + 1);
        let np = t - 1;
        let mut s = pair(0) as usize + pair(np - 1) as usize;
        for i in 0..np - 1 {
            if pair(i + 1) || pair(i) {
                s += 1;
            }
        }
        o[2] = s as f64 / t as f64;
    }

    /// R peaks into self.peaks; returns the QRS slope SNR.
    fn detect(&mut self) -> f64 {
        let t = WIN;
        let feat = &self.feat;
        self.peaks.clear();
        let first = self.bp.iter().position(|v| v.abs() >= MIN_QRS_MV).unwrap_or(t) as i64;
        let n = t as i64;
        if first >= n {
            return f64::NAN;
        }
        let refr = ifs(0.2);
        let mut m = 0usize;
        for i in 1..t - 1 {
            if !(feat[i] > feat[i - 1] && feat[i] >= feat[i + 1]) {
                continue;
            }
            let c = i as i64;
            if c < first - refr {
                continue;
            }
            if m > 0 && c - self.pk[m - 1] < refr / 2 {
                if feat[i] > feat[self.pk[m - 1] as usize] {
                    self.pk[m - 1] = c;
                }
            } else {
                self.pk[m] = c;
                m += 1;
            }
        }
        if m == 0 {
            return f64::NAN;
        }
        let blk = ifs(2.0);
        let t0 = if first < 5 * blk { 0 } else { first - refr };
        let nblk = 5.min(1.max((n - t0) / blk)) as usize;
        let mut mx = [0f64; 5];
        for b in 0..nblk {
            let a = (t0 + b as i64 * blk) as usize;
            let e = (n.min(t0 + (b as i64 + 1) * blk)) as usize;
            // numpy's max propagates NaN (the detection function is NaN where its moving average dips below 0)
            mx[b] = feat[a..e].iter().cloned().fold(f64::NEG_INFINITY, |m, v| if m.is_nan() || v.is_nan() { f64::NAN } else { m.max(v) });
        }
        // np.sort: NaN last
        mx[..nblk].sort_by(|a, b| match (a.is_nan(), b.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => a.partial_cmp(b).unwrap(),
        });
        let mut m1 = 0;
        while m1 < m && self.pk[m1] < t0 + 5 * blk {
            m1 += 1;
        }
        let top = mx[nblk - 1];
        let second = mx[nblk.saturating_sub(2)];
        let mid = mx[nblk / 2];
        let lowq = low_quartile(feat, &self.pk, 0, m1, &mut self.tmp2);
        let mut spk = second;
        if nblk >= 3 && mid >= STANDOUT * lowq {
            spk = mid;
        } else if second >= STANDOUT * lowq && second >= C_THR * top {
            spk = second;
        } else if top >= STANDOUT * lowq {
            spk = top;
        }
        let snr = if lowq > 0.0 { mid / lowq } else { f64::NAN };
        if !(spk > 0.0) {
            return snr;
        }
        let (nq, _, npk, rr_ref) =
            pt_pass(feat, &self.pk, m1, n.min(t0 + 5 * blk), spk, 0.0, 0.0, &mut self.q, &mut self.qv, &mut self.tmp2);
        if nq >= 1 {
            self.tmp.clear();
            self.tmp.extend_from_slice(&self.qv[..nq]);
            spk = median_of(&mut self.tmp);
        }
        let (nq, _, _, _) =
            pt_pass(feat, &self.pk, m, n, spk, npk.min(0.5 * spk), rr_ref, &mut self.q, &mut self.qv, &mut self.tmp2);
        let mut peaks = std::mem::take(&mut self.peaks);
        localize(feat, &self.bp, &self.xm, &self.q, nq, &mut peaks);
        self.peaks = peaks;
        snr
    }

    fn rhythm(&mut self, o: &mut [f64; 13], has_miss: bool) {
        let t = WIN as i64;
        let pk = &self.peaks;
        let nb = pk.len();
        let cm = &self.cm;
        let tol = ifs(0.04) as i32;
        o[0] = nb as f64;
        let mut longest = 0i64;
        let mut prev = 0i64;
        for j in 0..=nb {
            let cur = if j < nb { pk[j] } else { t - 1 };
            let mut g = cur - prev;
            if has_miss && cm[cur as usize] - cm[prev as usize] > tol {
                let mut a = prev;
                while a < cur && cm[(a + 1) as usize] == cm[a as usize] {
                    a += 1;
                }
                let mut b = cur;
                while b > prev && cm[b as usize] == cm[(b - 1) as usize] {
                    b -= 1;
                }
                g = (a - prev).max(cur - b);
            }
            longest = longest.max(g);
            prev = cur;
        }
        o[12] = longest as f64 / FS;
        if nb < 2 {
            return;
        }
        let mut rr = Vec::with_capacity(nb - 1);
        let mut ok = Vec::with_capacity(nb - 1);
        for j in 0..nb - 1 {
            rr.push((pk[j + 1] - pk[j]) as f64 / FS);
            ok.push(!has_miss || cm[pk[j + 1] as usize] - cm[pk[j] as usize] <= tol);
        }
        let v: Vec<f64> = rr.iter().zip(&ok).filter(|(_, &k)| k).map(|(&r, _)| r).collect();
        let m = v.len();
        if m == 0 {
            return;
        }
        let mut b = v.clone();
        let med = median_of(&mut b);
        let mean = seq_mean(&v);
        o[1] = 60.0 / mean;
        o[2] = med;
        o[7] = v.iter().cloned().fold(f64::INFINITY, f64::min);
        o[8] = v.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        if m >= 2 {
            o[3] = seq_std(&v);
            o[6] = o[3] / mean;
        }
        let mut d = Vec::with_capacity(nb);
        let mut s2 = 0.0;
        let mut n50 = 0;
        for j in 0..nb.saturating_sub(2) {
            if ok[j] && ok[j + 1] {
                let x = (rr[j + 1] - rr[j]).abs();
                s2 += x * x;
                if x > 0.05 {
                    n50 += 1;
                }
                d.push(x);
            }
        }
        if !d.is_empty() {
            let nd = d.len() as f64;
            o[4] = (s2 / nd).sqrt();
            o[5] = n50 as f64 / nd;
            o[11] = median_of(&mut d) / med;
        }
        let (mut npre, mut nlong) = (0, 0);
        for k in 0..m {
            let rf = if k < 3 {
                med
            } else {
                let mut w = v[k.saturating_sub(5)..k].to_vec();
                median_of(&mut w)
            };
            if v[k] < 0.8 * rf {
                npre += 1;
            }
            if v[k] > 1.3 * med {
                nlong += 1;
            }
        }
        o[9] = npre as f64 / m as f64;
        o[10] = nlong as f64 / m as f64;
    }

    fn morph(&mut self, rr_med: f64, hr: f64, o: &mut [f64; 15], has_miss: bool) {
        let x = &self.xm;
        let t = x.len() as i64;
        let pk = &self.peaks;
        let cm = &self.cm;
        let pre = ifs5(0.2);
        let rr = if rr_med > 0.0 { rr_med } else { 1.0 };
        let s = rr.min(2.0).sqrt();
        let t_lo = 0.10 + 0.04 * s;
        let t_hi = (0.45 * s).min(rr - 0.10).min(0.60).max(t_lo + 0.04);
        let post = (t_hi.max(0.22) * FS + 0.5) as i64;
        let width = (pre + post + 1) as usize;
        let tol = ifs(0.04) as i32;
        const BW: usize = 202;
        let beats = &mut self.beats;
        let mut m = 0usize;
        for &p in pk.iter() {
            let a = p - pre;
            let b = p + post + 1;
            if a < 0 || b > t || (has_miss && cm[b as usize] - cm[a as usize] > tol) {
                continue;
            }
            if m == MAX_TEMPLATE_BEATS {
                break;
            }
            beats[m * BW..m * BW + width].copy_from_slice(&x[a as usize..b as usize]);
            m += 1;
        }
        if m == 0 {
            return;
        }
        let pre = pre as usize;
        let q0 = pre - ifs5(0.11) as usize;
        let q1 = pre - ifs5(0.05) as usize;
        let mut off = 0.0;
        for j in 0..m {
            let row = &mut beats[j * BW..j * BW + width];
            let lvl = seq_mean(&row[q0..q1]);
            for v in row.iter_mut() {
                *v -= lvl;
            }
            off += lvl / m as f64;
        }
        let tmpl = &mut self.tmpl;
        let col = &mut self.tmp;
        for jc in 0..width {
            col.clear();
            for j in 0..m {
                col.push(beats[j * BW + jc]);
            }
            tmpl[jc] = median_of(col);
        }
        let w0 = 1.max(pre as i64 - ifs5(0.15)) as usize;
        let w1 = (width - 1).min(pre + ifs5(0.15) as usize + 1);
        let e: Vec<f64> = (w0..w1).map(|i| (tmpl[i + 1] - tmpl[i - 1]).powi(2)).collect();
        let target = 0.9 * seq_sum(&e);
        let mut bestw = e.len();
        let mut best0 = 0usize;
        if target > 0.0 {
            let mut acc = 0.0;
            let mut lo = 0usize;
            for hi in 0..e.len() {
                acc += e[hi];
                while acc - e[lo] >= target {
                    acc -= e[lo];
                    lo += 1;
                }
                if acc >= target && hi - lo + 1 < bestw {
                    bestw = hi - lo + 1;
                    best0 = lo;
                }
            }
            o[2] = bestw as f64 / FS;
        }
        let near = ifs5(0.015);
        let far = ifs5(0.10);
        let pre_i = pre as i64;
        let onset = ((w0 + best0) as i64).max(pre_i - far).min(pre_i - near);
        let offset = ((w0 + best0 + bestw) as i64 - 1).min(pre_i + far).max(pre_i + near);
        let q1 = onset - ifs5(0.025);
        let q0 = 0.max(q1 - ifs5(0.06));
        let ni = 2.max(ifs5(0.02));
        let mut best = f64::INFINITY;
        let mut iso = 0.0;
        let mut a = q0;
        while a <= q1 - ni {
            let seg = &tmpl[a as usize..(a + ni) as usize];
            let mx = seg.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            let mn = seg.iter().cloned().fold(f64::INFINITY, f64::min);
            if mx - mn < best {
                best = mx - mn;
                iso = seq_mean(seg);
            }
            a += 1;
        }
        let r_amp = tmpl[pre] - iso;
        let hw = 1.max(ifs5(0.01));
        let jp = (pre_i + ifs5(0.04)).max(offset + near).min(width as i64 - 1 - hw - ifs5(0.08));
        let i20 = jp + ifs5(0.02);
        let i60 = jp + ifs5(0.06);
        let i80 = jp + ifs5(0.08);
        let mean_at = |c: i64| seq_mean(&tmpl[(c - hw) as usize..(c + hw + 1) as usize]);
        let st20 = mean_at(i20) - iso;
        let st60 = mean_at(i60) - iso;
        let st80 = mean_at(i80) - iso;
        let fast = hr > 100.0;
        let st = if fast { st60 } else { st80 };
        let isel = if fast { i60 } else { i80 };
        let b = (width as i64).min(pre_i + (t_hi * FS + 0.5) as i64 + 1);
        let a = (pre_i + (t_lo * FS + 0.5) as i64).max(i60).min(b - 1);
        let mut t_amp = f64::NAN;
        let mut best_abs = f64::NEG_INFINITY;
        for i in a..b {
            let v = tmpl[i as usize] - iso;
            if v.abs() > best_abs {
                best_abs = v.abs();
                t_amp = v;
            }
        }
        o[0] = r_amp;
        o[1] = r_amp.abs();
        o[3] = iso + off;
        o[4] = st60;
        o[5] = st80;
        o[6] = st;
        o[7] = (st80 - st20) / 0.06;
        o[9] = t_amp;
        if r_amp.abs() > 0.0 {
            o[8] = st / r_amp.abs();
            o[10] = t_amp / r_amp;
        }
        if m < 2 {
            return;
        }
        let c0 = pre - ifs5(0.10) as usize;
        let c1 = pre + ifs5(0.20) as usize + 1;
        let tm = seq_mean(&tmpl[c0..c1]);
        let tz: Vec<f64> = tmpl[c0..c1].iter().map(|v| v - tm).collect();
        let tn = seq_sum(&tz.iter().map(|v| v * v).collect::<Vec<_>>()).sqrt();
        let mut amp = Vec::with_capacity(m);
        let mut stb = Vec::with_capacity(m);
        let mut csum = 0.0;
        let mut nlow = 0;
        for j in 0..m {
            let row = &beats[j * BW..j * BW + width];
            let bm = seq_mean(&row[c0..c1]);
            let mut bn = 0.0;
            let mut dot = 0.0;
            for (k, &v) in row[c0..c1].iter().enumerate() {
                let z = v - bm;
                bn += z * z;
                dot += z * tz[k];
            }
            let bn = bn.sqrt();
            let c = if bn * tn > 0.0 { dot / (bn * tn) } else { 0.0 };
            csum += c;
            if c < 0.8 {
                nlow += 1;
            }
            amp.push(row[pre] - iso);
            stb.push(seq_mean(&row[(isel - hw) as usize..(isel + hw + 1) as usize]) - iso);
        }
        o[11] = csum / m as f64;
        o[12] = nlow as f64 / m as f64;
        if r_amp.abs() > 0.0 {
            o[13] = seq_std(&amp) / r_amp.abs();
        }
        o[14] = seq_std(&stb);
    }

    fn spectral(&mut self, o: &mut [f64; F]) {
        let t = WIN;
        let fs = FS;
        for i in 0..t {
            let v = (self.xi[i] as f32) * self.hann[i];
            self.spec[i] = Complex::new(v as f64, 0.0);
        }
        self.fft.process_with_scratch(&mut self.spec, &mut self.fft_scratch);
        let nf = t / 2 + 1;
        // P (float32 as numpy's complex64 result), cumulative in float64
        let c = &mut self.c;
        c[0] = 0.0;
        let mut p32 = std::mem::take(&mut self.tmp2);
        p32.clear();
        for i in 0..nf {
            let re = self.spec[i].re as f32;
            let im = self.spec[i].im as f32;
            let p = re * re + im * im;
            p32.push(p as f64);
            c[i + 1] = c[i] + p as f64;
        }
        let f = &self.freqs;
        let ss = |v: f64| f.partition_point(|&x| x < v);
        let (i05, i3, i8, i15, i40) = (ss(0.5), ss(3.0), ss(8.0), ss(15.0), ss(40.0));
        let total = c[nf] - c[1];
        let band = c[i40] - c[i05];
        o[5] = (c[i05] - c[1]) / total;
        if i40 < nf {
            o[6] = (c[nf] - c[i40]) / total;
        }
        let sp = O_SP;
        for (j, (a, b)) in [(i05, i3), (i3, i8), (i8, i15), (i15, i40)].iter().enumerate() {
            o[sp + j] = (c[*b] - c[*a]) / band;
        }
        let pb = &p32[i05..i40];
        if pb.len() > 1 {
            let mut am = 0;
            for k in 1..pb.len() {
                if pb[k] > pb[am] {
                    am = k;
                }
            }
            let dom = f[i05 + am];
            o[sp + 4] = dom;
            self.tmp.clear();
            self.tmp.extend(pb.iter().map(|&x| {
                let p = x / band;
                p * (p + 1e-30).ln()
            }));
            o[sp + 5] = -np_sum(&self.tmp) / (pb.len() as f64).ln();
            let a = ss(0.7 * dom).clamp(i05, i40);
            let b = f.partition_point(|&x| x <= 1.4 * dom).clamp(i05, i40);
            o[sp + 6] = (c[b] - c[a]) / band;
        }
        self.tmp2 = p32;
        let xm = &self.xm;
        let mut zc = 0;
        for i in 0..t - 1 {
            if (xm[i] > 0.0) != (xm[i + 1] > 0.0) {
                zc += 1;
            }
        }
        o[sp + 7] = zc as f64 * (fs / t as f64);
        let mean = np_sum(xm) / t as f64;
        self.tmp.clear();
        self.tmp.extend(xm.iter().map(|v| (v - mean) * (v - mean)));
        let m2 = np_sum(&self.tmp) / t as f64;
        for v in self.tmp.iter_mut() {
            *v = *v * *v;
        }
        o[sp + 8] = (np_sum(&self.tmp) / t as f64) / (m2 * m2) - 3.0;
        self.tmp.clear();
        self.tmp.extend((0..t - 1).map(|i| (xm[i + 1] - xm[i]).abs()));
        o[sp + 9] = np_sum(&self.tmp) / (t - 1) as f64 * fs;
        o[sp + 10] = o[sp + 9] / m2.sqrt();
        // TCSC
        let seg = self.taper.len();
        let step = 1.max(fs as usize);
        let mut above = 0usize;
        let mut nwin = 0usize;
        let mut s0 = 0;
        while s0 + seg <= t {
            let mut mx = f64::NEG_INFINITY;
            for k in 0..seg {
                mx = mx.max((xm[s0 + k] * self.taper[k]).abs());
            }
            for k in 0..seg {
                if (xm[s0 + k] * self.taper[k]).abs() > 0.2 * mx {
                    above += 1;
                }
            }
            nwin += 1;
            s0 += step;
        }
        o[sp + 11] = above as f64 / (nwin * seg) as f64;
        // VF leakage
        let mut sd = 0.0;
        for i in 0..t - 1 {
            sd += (xm[i + 1] - xm[i]).abs();
        }
        let sa = seq_sum(&xm.iter().map(|v| v.abs()).collect::<Vec<_>>());
        let half = if sd > 0.0 { std::f64::consts::PI * sa / sd } else { f64::NAN };
        if half >= 0.5 && half < (t / 2) as f64 {
            let k = (half + 0.5) as usize;
            let mut den = 0.0;
            let mut num = 0.0;
            for i in 0..t - k {
                den += xm[k + i].abs() + xm[i].abs();
            }
            for i in 0..t - k {
                num += (xm[k + i] + xm[i]).abs();
            }
            if den > 0.0 {
                o[sp + 12] = num / den;
            }
        }
        if !(band > 0.0) {
            for v in o[sp..].iter_mut() {
                *v = f64::NAN;
            }
        }
    }
}

/// One-off convenience (allocates an extractor): features of one float16-rounded window.
pub fn window_features(x: &[f32]) -> [f32; F] {
    let mut f = Features::new();
    let mut out = [0f32; F];
    f.compute(x, &mut out);
    out
}
