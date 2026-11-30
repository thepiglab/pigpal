//! Hot loops: a packed matrix multiply for `nn.Linear` (NEON with fused multiply-add on aarch64, SIMD128 on
//! wasm32 when built with `+simd128`, plain loops elsewhere), attention, GELU, layer norm, softmax.
//!
//! Weights are packed once at load time into panels of `NR` = 16 output columns: `panel[jp][k][c] = W[jp*16 + c][k]`
//! (`W` is torch's [out, in]), zero-padded to a multiple of 16 columns. The multiply walks one panel (K x 16 floats,
//! contiguous, L1-resident for K <= 512) for a block of `MR` input rows, keeping MR x 16 sums in registers.

pub const NR: usize = 16;

/// `nn.Linear` with packed weights.
#[derive(Clone, Debug)]
pub struct Linear {
    pub k: usize,
    pub n: usize,
    /// ceil(n / 16) panels of k x 16
    pub w: Vec<f32>,
    /// bias padded to a multiple of 16
    pub b: Vec<f32>,
    /// torch layout [n, k] (Accelerate builds only; the panels are then not kept)
    #[cfg(all(feature = "accelerate", target_os = "macos"))]
    pub wt: Vec<f32>,
}

#[cfg(all(feature = "accelerate", target_os = "macos"))]
mod accel {
    #[link(name = "Accelerate", kind = "framework")]
    extern "C" {
        pub fn cblas_sgemm(order: i32, ta: i32, tb: i32, m: i32, n: i32, k: i32, alpha: f32, a: *const f32, lda: i32,
                           b: *const f32, ldb: i32, beta: f32, c: *mut f32, ldc: i32);
    }
}

impl Linear {
    /// From torch layout: weight [n, k] row-major, bias [n] (or none).
    #[allow(unreachable_code)]
    pub fn new(weight: &[f32], bias: Option<&[f32]>, n: usize, k: usize) -> Linear {
        assert_eq!(weight.len(), n * k, "weight shape");
        let np = n.div_ceil(NR);
        #[cfg(all(feature = "accelerate", target_os = "macos"))]
        {
            let mut b = vec![0f32; np * NR];
            if let Some(bias) = bias {
                b[..n].copy_from_slice(bias);
            }
            return Linear { k, n, w: Vec::new(), b, wt: weight.to_vec() };
        }
        let mut w = vec![0f32; np * k * NR];
        for j in 0..n {
            let (jp, c) = (j / NR, j % NR);
            for kk in 0..k {
                w[(jp * k + kk) * NR + c] = weight[j * k + kk];
            }
        }
        let mut b = vec![0f32; np * NR];
        if let Some(bias) = bias {
            assert_eq!(bias.len(), n, "bias shape");
            b[..n].copy_from_slice(bias);
        }
        Linear {
            k,
            n,
            w,
            b,
            #[cfg(all(feature = "accelerate", target_os = "macos"))]
            wt: Vec::new(),
        }
    }

    pub fn n_params(&self) -> usize {
        self.k * self.n + self.n
    }

    /// y[m x n] (row stride ys) = x[m x k] (row stride xs) W^T + b; `acc`: add to y instead of overwriting it.
    #[inline]
    #[allow(unreachable_code)]
    pub fn forward(&self, x: &[f32], xs: usize, m: usize, y: &mut [f32], ys: usize, acc: bool) {
        #[cfg(all(feature = "accelerate", target_os = "macos"))]
        {
            assert!(m == 0 || (x.len() >= (m - 1) * xs + self.k && y.len() >= (m - 1) * ys + self.n));
            for r in 0..m {
                let row = &mut y[r * ys..r * ys + self.n];
                if acc {
                    for c in 0..self.n {
                        row[c] += self.b[c];
                    }
                } else {
                    row.copy_from_slice(&self.b[..self.n]);
                }
            }
            // SAFETY: shapes checked above; RowMajor = 101, NoTrans = 111, Trans = 112
            unsafe {
                accel::cblas_sgemm(101, 111, 112, m as i32, self.n as i32, self.k as i32, 1.0, x.as_ptr(), xs as i32,
                                   self.wt.as_ptr(), self.k as i32, 1.0, y.as_mut_ptr(), ys as i32);
            }
            return;
        }
        gemm_panels(x, xs, m, self.k, self.n, &self.w, &self.b, y, ys, acc);
    }
}

/// Pack a row-major B [k x n] (row stride bs), times `scale`, into 16-column panels (dst: ceil(n/16)*16*k floats).
pub fn pack_b(b: &[f32], bs: usize, k: usize, n: usize, scale: f32, dst: &mut [f32]) {
    let np = n.div_ceil(NR);
    for jp in 0..np {
        let nc = (n - jp * NR).min(NR);
        for kk in 0..k {
            let d = &mut dst[(jp * k + kk) * NR..(jp * k + kk + 1) * NR];
            let src = &b[kk * bs + jp * NR..kk * bs + jp * NR + nc];
            for c in 0..nc {
                d[c] = src[c] * scale;
            }
            d[nc..].fill(0.0);
        }
    }
}

/// Pack B = A^T for a row-major A [n x k] (row stride as): panel[jp][kk][c] = A[jp*16 + c][kk] * scale.
pub fn pack_bt(a: &[f32], as_: usize, k: usize, n: usize, scale: f32, dst: &mut [f32]) {
    let np = n.div_ceil(NR);
    for jp in 0..np {
        let nc = (n - jp * NR).min(NR);
        let base = jp * k * NR;
        for c in 0..NR {
            if c < nc {
                let row = &a[(jp * NR + c) * as_..(jp * NR + c) * as_ + k];
                for kk in 0..k {
                    dst[base + kk * NR + c] = row[kk] * scale;
                }
            } else {
                for kk in 0..k {
                    dst[base + kk * NR + c] = 0.0;
                }
            }
        }
    }
}

const ZERO_BIAS: [f32; 1024] = [0.0; 1024];

/// y[m x n] (+)= x[m x k] B + bias, with B packed in 16-column panels (`w`) and bias padded to the panels (or
/// empty for none).
#[allow(clippy::too_many_arguments)]
pub fn gemm_panels(x: &[f32], xs: usize, m: usize, k: usize, n: usize, w: &[f32], bias: &[f32], y: &mut [f32],
                   ys: usize, acc: bool) {
    let np = n.div_ceil(NR);
    assert!(w.len() >= np * k * NR);
    // row block: 6 rows on aarch64 (32 vector registers), 5 when that divides m evenly (50-token windows), 4 else
    let mr = if cfg!(target_arch = "aarch64") { if m % 6 != 0 && m % 5 == 0 { 5 } else { 6 } } else { 4 };
    for jp in 0..np {
        let panel = &w[jp * k * NR..(jp + 1) * k * NR];
        let b = if bias.is_empty() { &ZERO_BIAS[..NR] } else { &bias[jp * NR..(jp + 1) * NR] };
        let j0 = jp * NR;
        let nc = (n - j0).min(NR);
        let mut i = 0;
        while i + mr <= m {
            match mr {
                6 => block::<6>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
                5 => block::<5>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
                _ => block::<4>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
            }
            i += mr;
        }
        match m - i {
            0 => {}
            1 => block::<1>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
            2 => block::<2>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
            3 => block::<3>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
            4 => block::<4>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
            5 => block::<5>(x, xs, i, k, panel, b, y, ys, j0, nc, acc),
            _ => unreachable!(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn block<const R: usize>(
    x: &[f32], xs: usize, i0: usize, k: usize, panel: &[f32], bias: &[f32], y: &mut [f32], ys: usize, j0: usize,
    nc: usize, acc: bool,
) {
    let mut out = [[0f32; NR]; R];
    // the row pointers must stay in bounds: checked once here, then the kernels index unchecked
    assert!(x.len() >= (i0 + R - 1) * xs + k && panel.len() >= k * NR && bias.len() >= NR);
    kernel::<R>(&x[i0 * xs..], xs, k, panel, bias, &mut out);
    for r in 0..R {
        let row = &mut y[(i0 + r) * ys + j0..(i0 + r) * ys + j0 + nc];
        if acc {
            for c in 0..nc {
                row[c] += out[r][c];
            }
        } else {
            row.copy_from_slice(&out[r][..nc]);
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn kernel<const R: usize>(x: &[f32], xs: usize, k: usize, panel: &[f32], bias: &[f32], out: &mut [[f32; NR]; R]) {
    use std::arch::aarch64::*;
    // SAFETY: bounds were checked in `block` (x holds R rows of k, panel holds k x 16, bias 16); NEON is baseline
    // on aarch64.
    unsafe {
        let bp = bias.as_ptr();
        let b = [vld1q_f32(bp), vld1q_f32(bp.add(4)), vld1q_f32(bp.add(8)), vld1q_f32(bp.add(12))];
        let mut a = [b; R];
        let xp = x.as_ptr();
        let mut wp = panel.as_ptr();
        let mut kk = 0;
        while kk + 4 <= k {
            // four k steps: x values loaded 4 at a time and used by lane
            let mut xv = [vdupq_n_f32(0.0); R];
            for r in 0..R {
                xv[r] = vld1q_f32(xp.add(r * xs + kk));
            }
            macro_rules! step {
                ($l:literal) => {{
                    let w0 = vld1q_f32(wp);
                    let w1 = vld1q_f32(wp.add(4));
                    let w2 = vld1q_f32(wp.add(8));
                    let w3 = vld1q_f32(wp.add(12));
                    for r in 0..R {
                        a[r][0] = vfmaq_laneq_f32::<$l>(a[r][0], w0, xv[r]);
                        a[r][1] = vfmaq_laneq_f32::<$l>(a[r][1], w1, xv[r]);
                        a[r][2] = vfmaq_laneq_f32::<$l>(a[r][2], w2, xv[r]);
                        a[r][3] = vfmaq_laneq_f32::<$l>(a[r][3], w3, xv[r]);
                    }
                    wp = wp.add(NR);
                }};
            }
            step!(0);
            step!(1);
            step!(2);
            step!(3);
            kk += 4;
        }
        while kk < k {
            let w0 = vld1q_f32(wp);
            let w1 = vld1q_f32(wp.add(4));
            let w2 = vld1q_f32(wp.add(8));
            let w3 = vld1q_f32(wp.add(12));
            for r in 0..R {
                let s = vdupq_n_f32(*xp.add(r * xs + kk));
                a[r][0] = vfmaq_f32(a[r][0], w0, s);
                a[r][1] = vfmaq_f32(a[r][1], w1, s);
                a[r][2] = vfmaq_f32(a[r][2], w2, s);
                a[r][3] = vfmaq_f32(a[r][3], w3, s);
            }
            wp = wp.add(NR);
            kk += 1;
        }
        for r in 0..R {
            let o = out[r].as_mut_ptr();
            vst1q_f32(o, a[r][0]);
            vst1q_f32(o.add(4), a[r][1]);
            vst1q_f32(o.add(8), a[r][2]);
            vst1q_f32(o.add(12), a[r][3]);
        }
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn kernel<const R: usize>(x: &[f32], xs: usize, k: usize, panel: &[f32], bias: &[f32], out: &mut [[f32; NR]; R]) {
    use std::arch::wasm32::*;
    // SAFETY: bounds were checked in `block`; v128 loads/stores are unaligned-safe.
    unsafe {
        let bp = bias.as_ptr() as *const v128;
        let b = [v128_load(bp), v128_load(bp.add(1)), v128_load(bp.add(2)), v128_load(bp.add(3))];
        let mut a = [b; R];
        let xp = x.as_ptr();
        let mut wp = panel.as_ptr() as *const v128;
        for kk in 0..k {
            let w0 = v128_load(wp);
            let w1 = v128_load(wp.add(1));
            let w2 = v128_load(wp.add(2));
            let w3 = v128_load(wp.add(3));
            for r in 0..R {
                let s = f32x4_splat(*xp.add(r * xs + kk));
                a[r][0] = f32x4_add(a[r][0], f32x4_mul(w0, s));
                a[r][1] = f32x4_add(a[r][1], f32x4_mul(w1, s));
                a[r][2] = f32x4_add(a[r][2], f32x4_mul(w2, s));
                a[r][3] = f32x4_add(a[r][3], f32x4_mul(w3, s));
            }
            wp = wp.add(4);
        }
        for r in 0..R {
            let o = out[r].as_mut_ptr() as *mut v128;
            v128_store(o, a[r][0]);
            v128_store(o.add(1), a[r][1]);
            v128_store(o.add(2), a[r][2]);
            v128_store(o.add(3), a[r][3]);
        }
    }
}

#[cfg(not(any(target_arch = "aarch64", all(target_arch = "wasm32", target_feature = "simd128"))))]
#[inline(always)]
fn kernel<const R: usize>(x: &[f32], xs: usize, k: usize, panel: &[f32], bias: &[f32], out: &mut [[f32; NR]; R]) {
    for r in 0..R {
        out[r].copy_from_slice(&bias[..NR]);
    }
    for kk in 0..k {
        let w: &[f32; NR] = panel[kk * NR..kk * NR + NR].try_into().unwrap();
        for r in 0..R {
            let s = x[r * xs + kk];
            for c in 0..NR {
                out[r][c] += w[c] * s;
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------ elementwise

/// exp for f32, Cephes-style range reduction and degree-6 polynomial (within 2 ulp on the range used), branch-free
/// so loops over it vectorise.
#[inline(always)]
pub fn exp_f32(x: f32) -> f32 {
    let x = x.max(-87.3).min(88.3);
    let fx = (x * std::f32::consts::LOG2_E + 0.5).floor();
    let r = x - fx * 0.693_359_4 - fx * -2.121_944_4e-4;
    let mut y = 1.987_569_1e-4f32;
    y = y * r + 1.398_199_9e-3;
    y = y * r + 8.333_452e-3;
    y = y * r + 4.166_579_6e-2;
    y = y * r + 1.666_666_5e-1;
    y = y * r + 5.000_000_1e-1;
    y = y * r * r + r + 1.0;
    y * f32::from_bits(((fx as i32 + 127) as u32) << 23)
}

/// erf by Abramowitz & Stegun 7.1.26 (|error| < 1.5e-7), the form PyTorch's vectorised CPU erf uses.
#[inline(always)]
pub fn erf_f32(x: f32) -> f32 {
    let a = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * a);
    let p = ((((1.061_405_4 * t - 1.453_152) * t + 1.421_413_7) * t - 0.284_496_74) * t + 0.254_829_6) * t;
    let r = 1.0 - p * exp_f32(-a * a);
    if x < 0.0 { -r } else { r }
}

#[inline(always)]
fn gelu1(u: f32) -> f32 {
    0.5 * u * (1.0 + erf_f32(u * std::f32::consts::FRAC_1_SQRT_2))
}

/// In place exact-form GELU: 0.5 x (1 + erf(x / sqrt 2)).
pub fn gelu(x: &mut [f32]) {
    let mut ch = x.chunks_exact_mut(4);
    for c in &mut ch {
        let c: &mut [f32; 4] = c.try_into().unwrap();
        simd::gelu4(c);
    }
    for v in ch.into_remainder() {
        *v = gelu1(*v);
    }
}

/// exp over a slice (vectorised where SIMD is available).
pub fn exp_slice(x: &mut [f32]) {
    let mut ch = x.chunks_exact_mut(4);
    for c in &mut ch {
        let c: &mut [f32; 4] = c.try_into().unwrap();
        simd::exp4(c);
    }
    for v in ch.into_remainder() {
        *v = exp_f32(*v);
    }
}

/// The same arithmetic as exp_f32 / erf_f32 / gelu1, four lanes at a time.
mod simd {
    #[allow(dead_code)]
    const C1: f32 = 0.693_359_4;
    #[allow(dead_code)]
    const C2: f32 = -2.121_944_4e-4;
    #[allow(dead_code)]
    const P: [f32; 6] = [1.987_569_1e-4, 1.398_199_9e-3, 8.333_452e-3, 4.166_579_6e-2, 1.666_666_5e-1, 5.000_000_1e-1];
    #[allow(dead_code)]
    const A: [f32; 5] = [1.061_405_4, -1.453_152, 1.421_413_7, -0.284_496_74, 0.254_829_6];

    #[cfg(target_arch = "aarch64")]
    mod imp {
        use super::*;
        use std::arch::aarch64::*;
        #[inline(always)]
        pub unsafe fn exp(x: float32x4_t) -> float32x4_t {
            let x = vminq_f32(vmaxq_f32(x, vdupq_n_f32(-87.3)), vdupq_n_f32(88.3));
            let fx = vrndmq_f32(vfmaq_n_f32(vdupq_n_f32(0.5), x, std::f32::consts::LOG2_E));
            let r = vfmsq_n_f32(vfmsq_n_f32(x, fx, C1), fx, C2);
            let mut y = vdupq_n_f32(P[0]);
            for &c in &P[1..] {
                y = vfmaq_f32(vdupq_n_f32(c), y, r);
            }
            y = vaddq_f32(vfmaq_f32(r, vmulq_f32(y, r), r), vdupq_n_f32(1.0));
            let e = vshlq_n_s32::<23>(vaddq_s32(vcvtq_s32_f32(fx), vdupq_n_s32(127)));
            vmulq_f32(y, vreinterpretq_f32_s32(e))
        }
        #[inline(always)]
        pub fn exp4(v: &mut [f32; 4]) {
            unsafe { vst1q_f32(v.as_mut_ptr(), exp(vld1q_f32(v.as_ptr()))) }
        }
        #[inline(always)]
        pub fn gelu4(v: &mut [f32; 4]) {
            unsafe {
                let u = vld1q_f32(v.as_ptr());
                let x = vmulq_n_f32(u, std::f32::consts::FRAC_1_SQRT_2);
                let a = vabsq_f32(x);
                // 1 / (1 + p a): reciprocal estimate refined twice by Newton steps (to about 1 ulp)
                let den = vfmaq_n_f32(vdupq_n_f32(1.0), a, 0.327_591_1);
                let mut t = vrecpeq_f32(den);
                t = vmulq_f32(t, vrecpsq_f32(den, t));
                t = vmulq_f32(t, vrecpsq_f32(den, t));
                let mut p = vdupq_n_f32(A[0]);
                for &c in &A[1..] {
                    p = vfmaq_f32(vdupq_n_f32(c), p, t);
                }
                p = vmulq_f32(p, t);
                let e = exp(vnegq_f32(vmulq_f32(a, a)));
                let r = vfmsq_f32(vdupq_n_f32(1.0), p, e);
                let sign = vandq_u32(vreinterpretq_u32_f32(x), vdupq_n_u32(0x8000_0000));
                let erf = vreinterpretq_f32_u32(vorrq_u32(vreinterpretq_u32_f32(r), sign));
                let g = vmulq_f32(vmulq_n_f32(u, 0.5), vaddq_f32(vdupq_n_f32(1.0), erf));
                vst1q_f32(v.as_mut_ptr(), g);
            }
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    mod imp {
        use super::*;
        use std::arch::wasm32::*;
        #[inline(always)]
        fn exp(x: v128) -> v128 {
            let x = f32x4_min(f32x4_max(x, f32x4_splat(-87.3)), f32x4_splat(88.3));
            let fx = f32x4_floor(f32x4_add(f32x4_mul(x, f32x4_splat(std::f32::consts::LOG2_E)), f32x4_splat(0.5)));
            let r = f32x4_sub(f32x4_sub(x, f32x4_mul(fx, f32x4_splat(C1))), f32x4_mul(fx, f32x4_splat(C2)));
            let mut y = f32x4_splat(P[0]);
            for &c in &P[1..] {
                y = f32x4_add(f32x4_mul(y, r), f32x4_splat(c));
            }
            y = f32x4_add(f32x4_add(f32x4_mul(f32x4_mul(y, r), r), r), f32x4_splat(1.0));
            let e = i32x4_shl(i32x4_add(i32x4_trunc_sat_f32x4(fx), i32x4_splat(127)), 23);
            f32x4_mul(y, e)
        }
        #[inline(always)]
        pub fn exp4(v: &mut [f32; 4]) {
            unsafe {
                let p = v.as_mut_ptr() as *mut v128;
                v128_store(p, exp(v128_load(p)));
            }
        }
        #[inline(always)]
        pub fn gelu4(v: &mut [f32; 4]) {
            unsafe {
                let ptr = v.as_mut_ptr() as *mut v128;
                let u = v128_load(ptr);
                let x = f32x4_mul(u, f32x4_splat(std::f32::consts::FRAC_1_SQRT_2));
                let a = f32x4_abs(x);
                let t = f32x4_div(f32x4_splat(1.0), f32x4_add(f32x4_splat(1.0), f32x4_mul(a, f32x4_splat(0.327_591_1))));
                let mut p = f32x4_splat(A[0]);
                for &c in &A[1..] {
                    p = f32x4_add(f32x4_mul(p, t), f32x4_splat(c));
                }
                p = f32x4_mul(p, t);
                let e = exp(f32x4_neg(f32x4_mul(a, a)));
                let r = f32x4_sub(f32x4_splat(1.0), f32x4_mul(p, e));
                let erf = v128_or(r, v128_and(x, u32x4_splat(0x8000_0000)));
                let g = f32x4_mul(f32x4_mul(u, f32x4_splat(0.5)), f32x4_add(f32x4_splat(1.0), erf));
                v128_store(ptr, g);
            }
        }
    }

    #[cfg(not(any(target_arch = "aarch64", all(target_arch = "wasm32", target_feature = "simd128"))))]
    mod imp {
        #[inline(always)]
        pub fn exp4(v: &mut [f32; 4]) {
            for x in v.iter_mut() {
                *x = super::super::exp_f32(*x);
            }
        }
        #[inline(always)]
        pub fn gelu4(v: &mut [f32; 4]) {
            for x in v.iter_mut() {
                *x = super::super::gelu1(*x);
            }
        }
    }

    pub use imp::{exp4, gelu4};
}

#[inline(always)]
fn sum16(x: &[f32]) -> f32 {
    let mut a = [0f32; 16];
    let mut ch = x.chunks_exact(16);
    for c in &mut ch {
        for i in 0..16 {
            a[i] += c[i];
        }
    }
    let mut s = 0f32;
    for v in ch.remainder() {
        s += v;
    }
    for i in 0..8 {
        a[i] += a[i + 8];
    }
    for i in 0..4 {
        a[i] += a[i + 4];
    }
    s + (a[0] + a[2]) + (a[1] + a[3])
}

/// Layer norm over rows of width d (eps 1e-5, biased variance), x -> y, float32 like torch's CPU kernel.
pub fn layer_norm(x: &[f32], y: &mut [f32], d: usize, g: &[f32], b: &[f32]) {
    let (g, b) = (&g[..d], &b[..d]);
    for (xr, yr) in x.chunks_exact(d).zip(y.chunks_exact_mut(d)) {
        let mean = sum16(xr) / d as f32;
        for c in 0..d {
            yr[c] = xr[c] - mean;
        }
        let mut q = [0f32; 16];
        let mut ch = yr.chunks_exact(16);
        for c in &mut ch {
            for i in 0..16 {
                q[i] += c[i] * c[i];
            }
        }
        let mut var = 0f32;
        for v in ch.remainder() {
            var += v * v;
        }
        var += sum16(&q);
        let inv = 1.0 / (var / d as f32 + 1e-5).sqrt();
        for c in 0..d {
            yr[c] = yr[c] * inv * g[c] + b[c];
        }
    }
}

/// In place softmax of one row.
#[inline]
fn softmax_row(s: &mut [f32]) {
    let mut m8 = [f32::NEG_INFINITY; 8];
    let mut ch = s.chunks_exact(8);
    for c in &mut ch {
        for i in 0..8 {
            m8[i] = m8[i].max(c[i]);
        }
    }
    let mut mx = f32::NEG_INFINITY;
    for &v in ch.remainder().iter().chain(m8.iter()) {
        mx = mx.max(v);
    }
    for v in s.iter_mut() {
        *v -= mx;
    }
    exp_slice(s);
    let inv = 1.0 / sum16(s);
    for v in s.iter_mut() {
        *v *= inv;
    }
}

/// Multi-head self-attention of qkv [n x 3d] (torch layout q | k | v, heads contiguous within each) into out [n x d],
/// as three small matrix multiplies per head. Scratch: kp and vp (n.div_ceil(16) * 16 * dh each), s [n x n].
/// `tkey`: causal mask by time, token i may attend to token j only when tkey[j] <= tkey[i] (None: no mask).
#[allow(clippy::too_many_arguments)]
pub fn attention(qkv: &[f32], n: usize, d: usize, heads: usize, out: &mut [f32], kp: &mut [f32], vp: &mut [f32],
                 s: &mut [f32], tkey: Option<&[u32]>) {
    let dh = d / heads;
    let scale = 1.0 / (dh as f32).sqrt();
    let w3 = 3 * d;
    for h in 0..heads {
        let (qo, ko, vo) = (h * dh, d + h * dh, 2 * d + h * dh);
        // S = (Q K^T) * scale
        pack_bt(&qkv[ko..], w3, dh, n, scale, kp);
        gemm_panels(&qkv[qo..], w3, n, dh, n, kp, &[], s, n, false);
        for (i, row) in s[..n * n].chunks_exact_mut(n).enumerate() {
            if let Some(t) = tkey {
                let ti = t[i];
                for (j, v) in row.iter_mut().enumerate() {
                    if t[j] > ti {
                        *v = f32::NEG_INFINITY;
                    }
                }
            }
            softmax_row(row);
        }
        // O = P V
        pack_b(&qkv[vo..], w3, n, dh, 1.0, vp);
        gemm_panels(s, n, n, n, dh, vp, &[], &mut out[qo..], d, false);
    }
}

#[inline]
pub fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gemm_matches_naive() {
        for &(m, k, n) in &[(1, 7, 6), (50, 50, 128), (13, 129, 37), (7, 512, 128), (100, 128, 384)] {
            let w: Vec<f32> = (0..n * k).map(|i| ((i * 37 % 101) as f32 - 50.0) / 50.0).collect();
            let b: Vec<f32> = (0..n).map(|i| i as f32 * 0.01).collect();
            let x: Vec<f32> = (0..m * k).map(|i| ((i * 13 % 29) as f32 - 14.0) / 7.0).collect();
            let lin = Linear::new(&w, Some(&b), n, k);
            let mut y = vec![0f32; m * n];
            lin.forward(&x, k, m, &mut y, n, false);
            for i in 0..m {
                for j in 0..n {
                    let mut s = b[j] as f64;
                    for kk in 0..k {
                        s += x[i * k + kk] as f64 * w[j * k + kk] as f64;
                    }
                    assert!((s as f32 - y[i * n + j]).abs() < 1e-3 * (1.0 + s.abs() as f32), "{m} {k} {n}");
                }
            }
        }
    }
    #[test]
    fn exp_erf() {
        for i in -400..400 {
            let x = i as f32 * 0.05;
            let e = exp_f32(x);
            assert!(((e as f64 - (x as f64).exp()) / (x as f64).exp()).abs() < 1e-6, "{x}");
            assert!((erf_f32(x) as f64 - libm_erf(x as f64)).abs() < 4e-7, "{x}");
        }
    }
    fn libm_erf(x: f64) -> f64 {
        // series / continued fraction good to 1e-12 for the test
        if x.abs() < 3.0 {
            let mut s = 0f64;
            let mut t = x;
            let mut n = 0;
            while t.abs() > 1e-17 || n < 5 {
                s += t / (2 * n + 1) as f64;
                n += 1;
                t *= -x * x / n as f64;
                if n > 200 {
                    break;
                }
            }
            s * 2.0 / std::f64::consts::PI.sqrt()
        } else {
            x.signum() * (1.0 - (-x * x).exp() / (x.abs() * std::f64::consts::PI.sqrt()) * (1.0 - 0.5 / (x * x)))
        }
    }
}
