//! The benchmark's alarm rule on a per-window score: causal mean over the last `smooth` windows (3 = 30 s),
//! above `threshold` = alarm; while the score stays up an alarm fires again every `refractory` windows (30 = 5 min),
//! as bench._fa_count counts false alarms.

#[derive(Clone, Debug)]
pub struct Alarm {
    pub threshold: f64,
    pub smooth: usize,
    pub refractory: usize,
    hist: Vec<f64>,
    n: usize,
    last_alarm: Option<usize>,
}

impl Alarm {
    pub fn new(threshold: f64, smooth: usize, refractory: usize) -> Alarm {
        Alarm { threshold, smooth: smooth.max(1), refractory: refractory.max(1), hist: vec![0.0; smooth.max(1)], n: 0, last_alarm: None }
    }
    pub fn reset(&mut self) {
        self.n = 0;
        self.last_alarm = None;
    }
    /// Push one window's score; returns (smoothed score, alarm fired at this window). NaN scores count as 0 in
    /// the mean (callers fill them before, as the benchmark does).
    pub fn push(&mut self, s: f64) -> (f64, bool) {
        let k = self.smooth;
        self.hist[self.n % k] = if s.is_nan() { 0.0 } else { s };
        self.n += 1;
        let m = self.n.min(k);
        let mut sum = 0.0;
        for i in 0..m {
            sum += self.hist[(self.n - 1 - i) % k];
        }
        let sm = sum / m as f64;
        let mut fire = false;
        if sm > self.threshold {
            let w = self.n - 1;
            match self.last_alarm {
                Some(l) if w - l < self.refractory => {}
                _ => {
                    fire = true;
                    self.last_alarm = Some(w);
                }
            }
        }
        (sm, fire)
    }
}
