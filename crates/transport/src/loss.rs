//! Estimate sparse losses on one flow. Never combine different hops or peers.
use std::time::{Duration, Instant};

pub struct LossWindow {
    enabled: bool,
    previous: Option<(Instant, u64, u64)>,
}

impl Default for LossWindow {
    fn default() -> Self {
        Self {
            enabled: super::enabled("RD_MOBILE_CC"),
            previous: None,
        }
    }
}

impl LossWindow {
    pub fn sample(&mut self, sent: u64, lost: u64) -> u16 {
        self.update(Instant::now(), sent, lost)
    }

    fn update(&mut self, now: Instant, sent: u64, lost: u64) -> u16 {
        let previous = self.previous.replace((now, sent, lost));
        if sent < 8 {
            return 0;
        }
        let ratio = |n: u64, gaps: u64| (gaps.saturating_mul(1000) / n).min(1000) as u16;
        // At a low sending rate a single packet out of 19 crosses the 5%
        // congestion threshold. Pool counts only with enough fresh evidence.
        // A burst or a clear window is reported immediately.
        if self.enabled
            && sent < 40
            && lost == 1
            && let Some((then, n, gaps)) = previous
            && now.saturating_duration_since(then) <= Duration::from_millis(350)
            && gaps <= 1
            && n >= 8
            && n.saturating_add(sent) >= 40
        {
            return ratio(n.saturating_add(sent), gaps + lost);
        }
        ratio(sent, lost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_loss_uses_counts_but_bursts_and_idle_periods_do_not() {
        let t = Instant::now();
        let mut w = LossWindow {
            enabled: true,
            previous: None,
        };
        assert_eq!(w.update(t, 60, 0), 0);
        assert_eq!(w.update(t + Duration::from_millis(200), 19, 1), 12);
        assert_eq!(w.update(t + Duration::from_millis(400), 19, 3), 157);
        assert_eq!(w.update(t + Duration::from_millis(600), 60, 0), 0);
        assert_eq!(w.update(t + Duration::from_millis(1200), 19, 1), 52);
        w.enabled = false;
        w.update(t + Duration::from_millis(1400), 60, 0);
        assert_eq!(w.update(t + Duration::from_millis(1600), 19, 1), 52);
    }
}
