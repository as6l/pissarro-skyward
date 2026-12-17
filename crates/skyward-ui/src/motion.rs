/// A critically damped spring coming to rest at zero: the motion a page
/// makes springing back from past its end, and the easing of bars and
/// titles appearing. `period` is its response, the time one swing would
/// take without damping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring {
    start: u64,
    from: f32,
    velocity: f32,
    omega: f32,
}

impl Spring {
    /// A spring released at `start` from `from` moving at `velocity` units
    /// per second.
    pub fn new(start: u64, from: f32, velocity: f32, period: f32) -> Spring {
        Spring { start, from, velocity, omega: std::f32::consts::TAU / period }
    }

    /// Where the spring is at `now`, and whether it has settled: back
    /// within half a unit of rest after any swing out.
    pub fn at(&self, now: u64) -> (f32, bool) {
        let t = now.saturating_sub(self.start) as f32 / 1000.0;
        let (x0, v0, w) = (self.from, self.velocity, self.omega);
        let x = (x0 + (v0 + w * x0) * t) * (-w * t).exp();
        // A spring set moving away from rest turns once, when its velocity
        // (v0 − w (v0 + w x0) t) e^(−w t) reaches zero.
        let turn = if v0 + w * x0 != 0.0 { v0 / (w * (v0 + w * x0)) } else { 0.0 };
        (x, t >= turn && x.abs() < 0.5)
    }
}

/// A spring that swings past its rest before settling, for the travel of a
/// switch's knob and the rise of a popup. `period` is the time one swing
/// would take without damping and `damping` the ratio below one that lets
/// it overshoot; at rest the spring reads `to`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Swing {
    start: u64,
    from: f32,
    velocity: f32,
    to: f32,
    omega: f32,
    damping: f32,
}

impl Swing {
    /// A spring released at `start` from `from`, moving at `velocity` units
    /// per second, settling at `to`.
    pub fn new(start: u64, from: f32, velocity: f32, to: f32, period: f32, damping: f32) -> Swing {
        Swing { start, from, velocity, to, omega: std::f32::consts::TAU / period, damping }
    }

    /// Where the spring is at `now`, and whether it has come to rest within
    /// half a thousandth of `to` after its last swing.
    pub fn at(&self, now: u64) -> (f32, bool) {
        let t = now.saturating_sub(self.start) as f32 / 1000.0;
        let (d, w, z) = (self.from - self.to, self.omega, self.damping);
        let wd = w * (1.0 - z * z).sqrt();
        let e = (-z * w * t).exp();
        let x = self.to + e * (d * (wd * t).cos() + (self.velocity + z * w * d) / wd * (wd * t).sin());
        // The turn after which the swing dies: the last time its envelope
        // could still be more than half a thousandth from rest.
        let settled_at = if wd > 0.0 { (8.0f32 / (z * w)).max(0.0) } else { 8.0 / w };
        (x, t >= settled_at)
    }
}

/// How far 0 → 1 a spring of `period` released from rest has come after
/// `ms` milliseconds.
pub fn settle(ms: u64, period: f32) -> f32 {
    let (x, done) = Spring::new(0, 1.0, 0.0, period).at(ms);
    if done && x < 0.002 {
        1.0
    } else {
        1.0 - x
    }
}

/// How far a page shows past its end while a finger drags it `pull`
/// pixels past that end, on a screen `range` pixels tall: the page follows
/// less and less, and never more than a third of the screen.
pub fn rubber(pull: f32, range: f32) -> f32 {
    let x = (pull.abs() / range).min(1.0);
    (x - x * x + x * x * x / 3.0) * range * pull.signum()
}

/// The drag past the end that shows a page `offset` pixels past it: the
/// inverse of [`rubber`].
pub fn unrubber(offset: f32, range: f32) -> f32 {
    let d = offset.abs().min(range / 3.0);
    (range - range.powf(2.0 / 3.0) * (range - 3.0 * d).cbrt()) * offset.signum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_spring_comes_back_without_overshooting() {
        let s = Spring::new(0, 120.0, 0.0, 0.4);
        let mut last = 120.0;
        for ms in (0..1200).step_by(8) {
            let (x, _) = s.at(ms);
            assert!(x <= last && x >= 0.0, "{ms}: {x}");
            last = x;
        }
        assert!(s.at(1200).1, "settled");
        assert!(!s.at(100).1);
    }

    #[test]
    fn a_spring_thrown_out_swings_once_and_returns() {
        // A page hitting its end at 3000 px/s.
        let s = Spring::new(0, 0.0, 3000.0, 0.4);
        let w = std::f32::consts::TAU / 0.4;
        let peak_ms = (1000.0 / w) as u64;
        let (peak, _) = s.at(peak_ms);
        assert!((peak - 3000.0 / (w * std::f32::consts::E)).abs() < 1.0, "{peak}");
        assert!(!s.at(2).1, "it has only just left");
        assert!(s.at(1500).1);
        assert!(s.at(1500).0 >= 0.0, "it never crosses back");
    }

    #[test]
    fn a_swing_overshoots_then_comes_to_rest_at_its_target() {
        let s = Swing::new(0, 0.0, 0.0, 1.0, 0.346, 0.6);
        assert_eq!(s.at(0).0, 0.0, "starts at from");
        let mut peak = 0.0f32;
        for ms in (0..1200).step_by(4) {
            let (x, _) = s.at(ms);
            peak = peak.max(x);
        }
        assert!(peak > 1.05 && peak < 1.2, "it swings past its target: {peak}");
        assert!(!s.at(50).1, "still moving early on");
        let (rest, done) = s.at(4000);
        assert!(done && (rest - 1.0).abs() < 0.002, "settles at to: {rest}");
    }

    #[test]
    fn settling_runs_from_zero_to_one() {
        assert_eq!(settle(0, 0.3), 0.0);
        assert!(settle(150, 0.3) > 0.7);
        assert_eq!(settle(2000, 0.3), 1.0);
    }

    #[test]
    fn rubber_banding_resists_more_the_further_it_goes() {
        let range = 3200.0;
        assert!((rubber(10.0, range) - 10.0).abs() < 0.1, "it starts at the finger's pace");
        assert!(rubber(1600.0, range) < 1600.0 * 0.7);
        assert!((rubber(10_000.0, range) - range / 3.0).abs() < 0.5, "a third of the screen at most");
        assert!(rubber(-400.0, range) < 0.0, "pulling down goes the other way");
        for pull in [0.0, 50.0, 400.0, -900.0, 2500.0] {
            assert!((unrubber(rubber(pull, range), range) - pull).abs() < 0.5, "{pull}");
        }
    }
}
