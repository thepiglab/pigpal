//! IEEE half precision: rounding a sample to float16 exactly as numpy's `astype(np.float16)` does (round to nearest,
//! ties to even, overflow to infinity), which is what the ECG store holds and what the model was trained on.

/// Round to the nearest float16 value, returned as f32 (exact). NaN stays NaN; |x| >= 65520 becomes infinity.
#[inline]
pub fn round_f16(x: f64) -> f32 {
    if !x.is_finite() {
        return x as f32;
    }
    let a = x.abs();
    if a >= 65520.0 {
        return if x > 0.0 { f32::INFINITY } else { f32::NEG_INFINITY };
    }
    // spacing of float16 values at |x|: 2^(e - 10) for normals (e >= -14), 2^-24 for subnormals
    let e = if a < 6.103515625e-05 { -14 } else { ((a.to_bits() >> 52) as i32 & 0x7ff) - 1023 };
    let ulp = f64::from_bits(((e - 10 + 1023) as u64) << 52);
    ((x / ulp).round_ties_even() * ulp) as f32
}

/// Round an f32 sample to float16 (same as `round_f16(x as f64)`: the conversion to f64 is exact).
#[inline]
pub fn round_f16_f32(x: f32) -> f32 {
    round_f16(x as f64)
}

/// Decode float16 bits.
pub fn f16_bits_to_f32(h: u16) -> f32 {
    let s = if h & 0x8000 != 0 { -1.0f32 } else { 1.0 };
    let e = ((h >> 10) & 0x1f) as i32;
    let m = (h & 0x3ff) as f32;
    match e {
        0 => s * m * (2.0f32).powi(-24),
        31 => {
            if m == 0.0 {
                s * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => s * (1.0 + m / 1024.0) * (2.0f32).powi(e - 15),
    }
}

/// Encode an f32 that is already a float16 value (e.g. from `round_f16`) to its bits.
pub fn f32_to_f16_bits(x: f32) -> u16 {
    if x.is_nan() {
        return 0x7e00;
    }
    let s: u16 = if x.is_sign_negative() { 0x8000 } else { 0 };
    let a = x.abs();
    if a.is_infinite() || a >= 65520.0 {
        return s | 0x7c00;
    }
    let r = round_f16(a as f64) as f64;
    if r < 6.103515625e-05 {
        return s | (r / 5.960464477539063e-08).round() as u16;
    }
    let e = ((r.to_bits() >> 52) as i32 & 0x7ff) - 1023;
    let m = ((r / 2f64.powi(e) - 1.0) * 1024.0).round() as u16;
    s | (((e + 15) as u16) << 10) | m
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rounding() {
        assert_eq!(round_f16(1.0), 1.0);
        assert_eq!(round_f16(1.0 + 1.0 / 2048.0), 1.0); // tie -> even
        assert_eq!(round_f16(1.0 + 3.0 / 2048.0), 1.0 + 2.0 / 1024.0);
        assert_eq!(round_f16(65504.0), 65504.0);
        assert_eq!(round_f16(65519.0), 65504.0);
        assert!(round_f16(65520.0).is_infinite());
        assert_eq!(round_f16(1e-8), 0.0);
        assert_eq!(round_f16(3e-8), 5.960464477539063e-08);
        assert!(round_f16(f64::NAN).is_nan());
        for b in [0u16, 1, 0x3c00, 0x7bff, 0x0400, 0x03ff, 0xbc00, 0x7c00] {
            assert_eq!(f32_to_f16_bits(f16_bits_to_f32(b)), b);
        }
    }
}
