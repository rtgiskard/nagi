use std::time::{Duration, Instant};

use crate::config::layout::AnimationCurve;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Motion {
    pub(crate) start: Instant,
    duration: Duration,
    curve: AnimationCurve,
    from: f64,
    to: f64,
    velocity: f64,
}

impl Motion {
    pub(crate) fn new(
        start: Instant,
        duration: Duration,
        curve: AnimationCurve,
        from: f64,
        to: f64,
        velocity: f64,
    ) -> Self {
        Self {
            start,
            duration,
            curve,
            from,
            to,
            velocity,
        }
    }

    pub(crate) fn workspace(
        options: &crate::config::layout::LayoutConfig,
        offset: f64,
        velocity: f64,
    ) -> Self {
        let mut duration = Duration::from_millis(options.animation_duration_ms.into());
        if options.animation_curve == AnimationCurve::Spring {
            duration = duration.mul_f64(0.8_f64.sqrt());
        }
        Self::new(
            Instant::now(),
            duration,
            options.animation_curve,
            offset,
            0.,
            velocity,
        )
    }

    // None means the owner must install the exact destination and stop ticking.
    pub(crate) fn sample(self, at: Instant) -> Option<(f64, f64)> {
        let elapsed = at.saturating_duration_since(self.start);
        if elapsed >= self.duration {
            return None;
        }
        let t = elapsed.div_duration_f64(self.duration);
        let delta = self.to - self.from;
        let progress = match self.curve {
            AnimationCurve::Linear => Some(t),
            AnimationCurve::EaseOut => Some(1. - (1. - t).powi(3)),
            AnimationCurve::EaseInOut => Some(t * t * (3. - 2. * t)),
            AnimationCurve::Spring => None,
        };
        if let Some(p) = progress {
            return Some((self.from + delta * p, 0.));
        }
        // A critically damped step stays monotone if the incoming velocity
        // points at the destination and is at most omega * distance.
        let seconds = self.duration.as_secs_f64();
        let omega = 11.76 / seconds;
        let limit = delta * omega;
        let v = self.velocity.clamp(limit.min(0.), limit.max(0.));
        let x = elapsed.as_secs_f64();
        let decay = (-omega * x).exp();
        let drift = (v - limit) * x;
        Some((
            self.to + (drift - delta) * decay,
            (v - omega * drift) * decay,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retarget_keeps_forward_speed_but_never_runs_past_a_nearer_goal() {
        let now = Instant::now();
        let d = Duration::from_millis(416);
        let step = |from, to, v| Motion::new(now, d, AnimationCurve::Spring, from, to, v);
        let (x, v) = step(0., 500., 0.).sample(now + d / 5).unwrap();
        assert!(v > 0.);
        assert_eq!(step(x, 1000., v).sample(now).unwrap().1, v);
        assert_eq!(step(x, 0., v).sample(now).unwrap().1, 0.);
        let near = step(x, x + 1., v);
        assert!(near.sample(now + d / 4).unwrap().0 < x + 1.);
        assert!(near.sample(now + d).is_none());
    }
}
