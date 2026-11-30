//! Label-free baseline (ecgnet.export_baseline.labelfree_scores): the drop of a beat-variability feature (pNN50 or
//! SDNN of the window) against the stream's own past. z_t = (x_t - mean) / max(sd, floor) over the stream's finite
//! values at least `guard` windows old; NaN until `warm` such values exist or when x_t is NaN; score = -z, filled
//! forward (0 before the first value). Constant memory: running sums plus a ring of the last `guard` values.

#[derive(Clone, Debug)]
pub struct LabelFree {
    pub guard: usize,
    pub warm: usize,
    pub floor: f64,
    ring: Vec<f64>,
    n: usize,
    s1: f64,
    s2: f64,
    cnt: usize,
    last: f64,
    have_last: bool,
}

impl LabelFree {
    pub fn new(guard: usize, warm: usize, floor: f64) -> LabelFree {
        let guard = guard.max(1);
        LabelFree { guard, warm, floor, ring: vec![f64::NAN; guard], n: 0, s1: 0.0, s2: 0.0, cnt: 0, last: 0.0, have_last: false }
    }
    pub fn reset(&mut self) {
        *self = LabelFree::new(self.guard, self.warm, self.floor);
    }
    /// Raw -z of this window (NaN in the warm-up or when x is NaN) and the filled score.
    pub fn push(&mut self, x: f64) -> (f64, f64) {
        let g = self.guard;
        // the memory for window t holds windows <= t - g; before scoring t, move window t - g in
        if self.n >= g {
            let v = self.ring[self.n % g];
            if v.is_finite() {
                self.s1 += v;
                self.s2 += v * v;
                self.cnt += 1;
            }
        }
        let z = if self.cnt >= self.warm && x.is_finite() && self.cnt > 0 {
            let mu = self.s1 / self.cnt as f64;
            let sd = (self.s2 / self.cnt as f64 - mu * mu).max(0.0).sqrt();
            -((x - mu) / sd.max(self.floor))
        } else {
            f64::NAN
        };
        self.ring[self.n % g] = x;
        self.n += 1;
        if z.is_finite() {
            self.last = z;
            self.have_last = true;
        }
        (z, if self.have_last { self.last } else { 0.0 })
    }
}
