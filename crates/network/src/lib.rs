//! Conservative two-hop AIMD and profiles. Rates include protocol and parity overhead.
use protocol::Feedback;
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    pub kbps: u32,
}
impl Profile {
    fn new(width: usize, height: usize, fps: u32, kbps: u32) -> Self {
        Self {
            width,
            height,
            fps,
            kbps,
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub budget: u32,
    pub tier: u8,
    pub parity: u8,
    pub main: Profile,
    pub aux: Profile,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Protection {
    #[default]
    Adaptive,
    Key,
    Reference,
}
impl Protection {
    pub fn parity(self, adaptive: u8, key: bool) -> u8 {
        adaptive.max(u8::from(
            self == Self::Reference || self == Self::Key && key,
        ))
    }
    pub fn allocate(self, mut plan: Plan) -> Plan {
        // Reserve one full-group parity share up front, before the first loss.
        // Do not toggle auxiliary encoders on each noisy report.
        if self != Self::Adaptive && plan.aux.fps > 0 {
            let reserve = plan.main.kbps.div_ceil(8);
            let take = reserve.div_ceil(3).min(plan.aux.kbps.saturating_sub(40));
            plan.aux.kbps -= take;
            plan.main.kbps = plan
                .main
                .kbps
                .saturating_sub(reserve.saturating_sub(3 * take))
                .max(48);
        }
        plan.parity = self.parity(plan.parity, false);
        plan
    }
}
pub fn plan(budget: u32, loss: u16) -> Plan {
    let parity = match loss {
        0..=9 => 0,
        10..=50 => 1,
        _ => 2,
    };
    let (tier, mut main, mut aux) = match budget {
        5000..=u32::MAX => (
            4,
            Profile::new(1280, 720, 30, 2400),
            Profile::new(640, 360, 15, 300),
        ),
        3000..=4999 => (
            3,
            Profile::new(1280, 720, 25, 1500),
            Profile::new(480, 270, 10, 180),
        ),
        1500..=2999 => (
            2,
            Profile::new(854, 480, 20, 800),
            Profile::new(320, 180, 8, 80),
        ),
        500..=1499 => (
            1,
            Profile::new(426, 240, 10, (budget * 2 / 5).min(400)),
            Profile::default(),
        ),
        _ => (0, Profile::new(320, 180, 5, 80), Profile::default()),
    };
    let available = budget.saturating_sub(100) * 85 / 100;
    let demand = main.kbps * (8 + parity as u32) / 8 + aux.kbps * 3;
    if demand > available {
        main.kbps = (main.kbps * available / demand).max(48);
        aux.kbps = aux.kbps * available / demand;
    }
    Plan {
        budget,
        tier,
        parity,
        main,
        aux,
    }
}
pub struct Controller {
    limit: u32,
    pub budget: u32,
    pub loss: u16,
    pub rtt: u16,
    stable: u8,
    last_cut: u64,
    delay_count: u8,
}
impl Controller {
    pub fn new(kbps: u32) -> Self {
        let limit = kbps.clamp(200, 6000);
        Self {
            limit,
            budget: limit,
            loss: 0,
            rtt: 0,
            stable: 0,
            last_cut: 0,
            delay_count: 0,
        }
    }
    pub fn update(&mut self, now: u64, report: Feedback, hop_loss: u16, hop_ms: u16) {
        let loss = report.loss_permille.max(hop_loss).min(1000);
        self.loss = loss.max(self.loss * 3 / 4);
        // A single large keyframe can raise queue delay for one sample even on a
        // healthy link. Require corroboration; sustained loss still acts immediately.
        self.rtt = if report.rtt_ms > 0 {
            report.rtt_ms
        } else {
            hop_ms
        };
        self.delay_count = if report.queue_ms > 55 || self.rtt >= 200 {
            self.delay_count.saturating_add(1)
        } else {
            0
        };
        let congested = self.delay_count >= 2 || loss > 50;
        if congested {
            self.stable = 0;
            if self.last_cut == 0 || now.saturating_sub(self.last_cut) >= 380 {
                self.budget = (self.budget * 7 / 10).max(200);
                if self.rtt >= 230 {
                    self.budget = self.budget.min(1000)
                }
                if self.limit >= 500 {
                    self.budget = self.budget.max(500)
                }
                self.last_cut = now;
            }
        } else if loss <= 20 && self.delay_count == 0 {
            self.stable += 1;
            if self.stable >= 10 {
                self.budget = (self.budget * 11 / 10).min(self.limit);
                self.stable = 0;
            }
        } else {
            self.stable = 0;
        }
    }
    pub fn current(&self) -> Plan {
        plan(self.budget, self.loss)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proactive_protection_spends_auxiliary_budget() {
        let p = plan(6000, 0);
        let q = Protection::Reference.allocate(p);
        assert_eq!(q.parity, 1);
        assert_eq!(q.main, p.main);
        assert_eq!(q.aux.kbps, 200);
        assert_eq!(Protection::Key.parity(0, false), 0);
        assert_eq!(Protection::Key.parity(0, true), 1);
        assert_eq!(Protection::Reference.parity(2, true), 2);
        assert_eq!(Protection::Reference.allocate(plan(500, 0)).aux.fps, 0);
    }
    #[test]
    fn budgets_and_parity() {
        assert_eq!(plan(6000, 0).main.fps, 30);
        assert_eq!(plan(1500, 30).parity, 1);
        assert_eq!(plan(500, 100).aux.fps, 0);
        assert_eq!(plan(3000, 51).parity, 2);
    }
    #[test]
    fn single_keyframe_burst_does_not_lower_tier() {
        let mut c = Controller::new(6000);
        let congested = Feedback {
            queue_ms: 80,
            ..Default::default()
        };
        c.update(200, congested, 0, 65);
        assert_eq!(c.current().tier, 4);
        c.update(400, Feedback::default(), 0, 50);
        c.update(600, congested, 0, 65);
        c.update(800, congested, 0, 65);
        assert_eq!(c.current().tier, 3);
    }
    #[test]
    fn down_fast_then_recover() {
        let mut c = Controller::new(6000);
        c.update(200, Feedback::default(), 80, 80);
        assert_eq!(c.budget, 4200);
        for i in 1..=10 {
            c.update(200 + i * 200, Feedback::default(), 0, 70)
        }
        assert_eq!(c.budget, 4620)
    }
}
