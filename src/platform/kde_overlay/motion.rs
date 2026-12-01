use std::time::{Duration, Instant};

/// A CSS `cubic-bezier` timing function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Curve {
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
}

pub(super) const EASE: Curve = Curve::new(0.25, 0.1, 0.25, 1.0);
pub(super) const EASE_OUT: Curve = Curve::new(0.0, 0.0, 0.58, 1.0);
/// Overshoots a little before it settles.
pub(super) const OVERSHOOT: Curve = Curve::new(0.3, 1.25, 0.5, 1.0);
pub(super) const SPRING: Curve = Curve::new(0.3, 1.3, 0.5, 1.0);

impl Curve {
    const fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
        Self { x1, y1, x2, y2 }
    }

    /// The eased progress at `time`, the share of the duration gone, from 0 to 1.
    pub(super) fn at(self, time: f64) -> f64 {
        if time <= 0.0 {
            return 0.0;
        }
        if time >= 1.0 {
            return 1.0;
        }
        let (mut low, mut high) = (0.0_f64, 1.0_f64);
        let mut t = time;
        for _ in 0..32 {
            let x = bezier(self.x1, self.x2, t);
            if (x - time).abs() < 1e-5 {
                break;
            }
            if x < time {
                low = t;
            } else {
                high = t;
            }
            t = f64::midpoint(low, high);
        }
        bezier(self.y1, self.y2, t)
    }
}

fn bezier(p1: f64, p2: f64, t: f64) -> f64 {
    let u = 1.0 - t;
    3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Timing {
    pub(super) duration: Duration,
    pub(super) delay: Duration,
    pub(super) curve: Curve,
}

impl Timing {
    pub(super) const fn new(milliseconds: u64, curve: Curve) -> Self {
        Self {
            duration: Duration::from_millis(milliseconds),
            delay: Duration::ZERO,
            curve,
        }
    }

    pub(super) fn delayed(self, delay: Duration) -> Self {
        Self { delay, ..self }
    }
}

/// A value that moves to each new target from where it stands, as a CSS transition does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Tween<T> {
    from: T,
    to: T,
    start: Instant,
    timing: Timing,
}

pub(super) trait Blend: Copy + PartialEq {
    fn blend(self, other: Self, share: f64) -> Self;
}

impl Blend for f64 {
    fn blend(self, other: Self, share: f64) -> Self {
        self + (other - self) * share
    }
}

impl<T: Blend> Tween<T> {
    pub(super) fn still(value: T, timing: Timing, now: Instant) -> Self {
        Self {
            from: value,
            to: value,
            start: now,
            timing,
        }
    }

    pub(super) fn value(&self, now: Instant) -> T {
        if self.settled(now) {
            return self.to;
        }
        self.from.blend(self.to, self.progress(now))
    }

    pub(super) fn target(&self) -> T {
        self.to
    }

    pub(super) fn to(&mut self, target: T, now: Instant) {
        if target != self.to {
            self.from = self.value(now);
            self.to = target;
            self.start = now;
        }
    }

    pub(super) fn jump(&mut self, value: T, now: Instant) {
        *self = Self::still(value, self.timing, now);
    }

    pub(super) fn settled(&self, now: Instant) -> bool {
        self.from == self.to || now >= self.start + self.timing.delay + self.timing.duration
    }

    fn progress(&self, now: Instant) -> f64 {
        let begun = now.saturating_duration_since(self.start + self.timing.delay);
        if self.timing.duration.is_zero() {
            return 1.0;
        }
        let time = begun.as_secs_f64() / self.timing.duration.as_secs_f64();
        self.timing.curve.at(time)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{EASE, EASE_OUT, OVERSHOOT, Timing, Tween};

    #[test]
    fn a_curve_runs_from_0_to_1() {
        for curve in [EASE, EASE_OUT, OVERSHOOT] {
            assert_eq!(curve.at(-0.5), 0.0);
            assert_eq!(curve.at(0.0), 0.0);
            assert_eq!(curve.at(1.0), 1.0);
            assert_eq!(curve.at(2.0), 1.0);
        }
    }

    #[test]
    fn ease_is_css_ease() {
        assert!((EASE.at(0.5) - 0.8024).abs() < 1e-3, "{}", EASE.at(0.5));
    }

    #[test]
    fn the_overshoot_curve_goes_past_1_before_the_end() {
        assert!(
            (1..100)
                .map(|step| OVERSHOOT.at(f64::from(step) / 100.0))
                .any(|value| value > 1.0)
        );
    }

    #[test]
    fn a_tween_moves_on_from_where_it_stands_when_its_target_changes() {
        let start = Instant::now();
        let mut tween = Tween::still(0.0, Timing::new(100, EASE_OUT), start);
        tween.to(10.0, start);
        let halfway = tween.value(start + Duration::from_millis(50));

        tween.to(0.0, start + Duration::from_millis(50));

        assert!((tween.value(start + Duration::from_millis(50)) - halfway).abs() < 1e-9);
        assert_eq!(tween.value(start + Duration::from_millis(150)), 0.0);
        assert!(tween.settled(start + Duration::from_millis(150)));
    }

    #[test]
    fn a_delayed_tween_holds_still_until_its_delay_has_passed() {
        let start = Instant::now();
        let timing = Timing::new(100, EASE).delayed(Duration::from_millis(50));
        let mut tween = Tween::still(0.0, timing, start);

        tween.to(1.0, start);

        assert_eq!(tween.value(start + Duration::from_millis(40)), 0.0);
        assert!(tween.value(start + Duration::from_millis(100)) > 0.0);
        assert!(!tween.settled(start + Duration::from_millis(140)));
        assert_eq!(tween.value(start + Duration::from_millis(150)), 1.0);
    }
}
