//! A short feedback outage can destroy the reference chain before the
//! receiver has time to request a key frame. Use only vehicle-local clocks.
use network::Plan;

#[derive(Default)]
pub struct Recovery {
    until: u64,
}

impl Recovery {
    pub fn start(&mut self, now: u64, progress_ms: u64, view_ms: u64) -> bool {
        if now < self.until || progress_ms < 100 || view_ms < 200 {
            return false;
        }
        self.until = now + 800;
        true
    }

    pub fn plan(&self, now: u64, mut source: Plan) -> Plan {
        if now < self.until && source.tier > 2 {
            // Preserve the current pacer ceiling. Use the tier-2 encoder
            // and speed cap so the next independent frame fits sooner.
            source.tier = 2;
            source.main = network::plan(2000, 0).main;
        }
        source
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_refresh_is_bounded_and_requires_both_signals() {
        let mut window = Recovery::default();
        let full = network::plan(6000, 0);
        assert!(!window.start(4900, 99, 240));
        assert!(!window.start(4910, 130, 199));
        assert!(window.start(4940, 100, 250));
        assert!(!window.start(5100, 180, 300));
        let limited = window.plan(5100, full);
        assert_eq!(
            (limited.tier, limited.main.height, limited.budget),
            (2, 480, 6000)
        );
        assert_eq!(window.plan(5740, full).tier, 4);
    }

    #[test]
    fn recovery_never_upgrades_a_constrained_link() {
        let mut window = Recovery::default();
        assert!(window.start(4000, 125, 250));
        for rate in [250, 1200, 1500, 2200, 2900] {
            let p = network::plan(rate, 80);
            let compact = window.plan(4100, p);
            assert_eq!(
                (compact.tier, compact.main, compact.parity),
                (p.tier, p.main, p.parity)
            );
        }
    }
}
