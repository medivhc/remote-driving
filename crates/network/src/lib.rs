//! Conservative two-hop AIMD and profiles. Rates include protocol and parity overhead.
use protocol::{Feedback, Hop};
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
    /// Protect the first IDR of a loss episode, before the first report arrives.
    /// The existing byte pacer still charges every extra shard.
    pub fn frame_parity(self, plan: &Plan, key: bool, protect_idr: bool) -> u8 {
        if protect_idr && self == Self::Reference && plan.tier == 4 && key {
            2
        } else {
            self.parity(plan.parity, key)
        }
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
/// QUIC's minimum RTT may predate a route change. A fixed increase that
/// persists after the first cut is not evidence of continuing queue growth.
#[derive(Default)]
struct DelayFloor {
    position: [u16; 2],
    count: u8,
    last: u64,
}
impl DelayFloor {
    fn sample(&mut self, now: u64, path: [u16; 2], clean: bool) -> [u16; 2] {
        if !clean || path[0].max(path[1]) <= 40 {
            *self = Self::default();
            return [0; 2];
        }
        let changed = (0..2).any(|i| path[i].abs_diff(self.position[i]) > 12);
        if self.count == 0 || changed || now.saturating_sub(self.last) > 500 {
            self.position = path;
            self.count = 0;
        }
        self.last = now;
        self.count = self.count.saturating_add(1);
        if self.count < 3 {
            [0; 2]
        } else {
            self.position
        }
    }
}

/// At the first 480p -> 720p probe the pacer has less than 3.3 Mbps.
/// Budget a 40 kB charged refresh (including parity and packet headers),
/// one 20 fps capture period, encode/display scheduling and a command tick.
/// This is a probe heuristic only. It never changes the vehicle watchdog.
fn refresh_fits(current: u32, next: u32, rtt_ms: u16) -> bool {
    if plan(current, 0).main.height != 480 || plan(next, 0).main.height != 720 {
        return true;
    }
    let serialization_ms = (40_000_u64 * 8).div_ceil(u64::from(next - 100));
    let overhead_ms = 50 + 80 + protocol::TICK_MS;
    serialization_ms + overhead_ms + u64::from(rtt_ms) < protocol::FRAME_MAX_MS
}

pub struct Controller {
    limit: u32,
    pub budget: u32,
    pub loss: u16,
    pub rtt: u16,
    stable: u8,
    deferred_at: Option<u64>,
    last_cut: u64,
    delay_count: u8,
    floor: DelayFloor,
    mobile: bool,
    last_burst: Option<u64>,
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
            deferred_at: None,
            last_cut: 0,
            delay_count: 0,
            floor: Default::default(),
            mobile: true,
            last_burst: None,
        }
    }
    pub fn with_mobile(mut self, enabled: bool) -> Self {
        self.mobile = enabled;
        self
    }

    /// Feedback has two independent QUIC paths plus the end-to-end control RTT.
    /// The delivery rate can also be source limited (e.g. a stationary camera).
    pub fn update(
        &mut self,
        now: u64,
        report: Feedback,
        up: Hop,
        sent_kbps: u32,
        two_hops: bool,
    ) -> &'static str {
        let down = if two_hops {
            report.downlink
        } else {
            Hop::default()
        };
        let loss = report
            .loss_permille
            .max(up.loss_permille)
            .max(down.loss_permille)
            .min(1000);
        self.loss = loss.max(self.loss * 3 / 4);
        self.rtt = if report.rtt_ms > 0 {
            report.rtt_ms
        } else {
            up.rtt_ms
        };
        let backlog = up.backlog_bytes.max(down.backlog_bytes);
        let busy = backlog > 12288 || down.shed > 0;
        let late = self.rtt >= 200;
        let base = up
            .rtt_ms
            .saturating_sub(up.queue_ms)
            .saturating_add(down.rtt_ms.saturating_sub(down.queue_ms));
        // Compare independent control RTT to the sum of both video paths.
        // A stable propagation step can coexist with sparse radio losses.
        // The floor still needs three consistent samples and is invalidated
        // immediately by backlog, large gaps, late control or a growing path.
        let mobile = two_hops && self.mobile;
        let path_rtt = up.rtt_ms.saturating_add(down.rtt_ms);
        let corroborated =
            up.rtt_ms > 0 && down.rtt_ms > 0 && report.rtt_ms.abs_diff(path_rtt) <= 24;
        let floor = self.floor.sample(
            now,
            [up.queue_ms, down.queue_ms],
            two_hops
                && (loss == 0 || (mobile && loss <= 30 && corroborated))
                && !busy
                && !late
                && report.rtt_ms > 0,
        );
        let queue = up
            .queue_ms
            .saturating_sub(floor[0])
            .max(down.queue_ms.saturating_sub(floor[1]));
        let transit = report
            .queue_ms
            .saturating_sub(floor[0].saturating_add(floor[1]));
        let control_rise = report
            .rtt_ms
            .saturating_sub(base)
            .saturating_sub(floor[0].saturating_add(floor[1]));
        // A full-rate IDR can fill a deep access queue before a second
        // feedback window arrives. Require all three independent signals.
        let early =
            mobile && self.budget >= 5000 && queue > 18 && control_rise > 22 && transit > 25;
        let delayed = if two_hops {
            busy || queue > 40 || transit > 44
        } else {
            report.queue_ms > 55
        };
        self.delay_count = if late || delayed {
            self.delay_count.saturating_add(1)
        } else {
            0
        };
        // A light encoder may offer far less than the budget, especially
        // just after a tier cut. A serial gap alone does not measure capacity.
        let rx = report.received_kbps;
        let demand = sent_kbps >= self.budget / 2 || sent_kbps > rx.saturating_add(rx / 4);
        let capacity_sample = !mobile || busy || late || demand;
        let overflow = loss > 50
            && (!two_hops
                || busy
                || late
                || (capacity_sample && (queue > 20 || transit > 25))
                || queue > 40
                || transit > 44);
        // A growing transport queue corroborated by high frame transit can
        // exhaust a short access queue within one reporting interval.
        // CPU stalls can inflate the local video RTT and the frame sample at
        // once. For an immediate cut require loss or an independent control RTT rise.
        let pressure = two_hops
            && queue > 35
            && transit > 55
            && (loss > 0 || report.rtt_ms.saturating_sub(base) > 25);
        // One interval straddling a handover includes time with no service.
        // Cut immediately, but don't extrapolate that interval's near-zero
        // throughput to the next cell unless the burst persists.
        let burst = loss >= 200;
        let transient = mobile
            && burst
            && !late
            && !busy
            && self.last_burst.is_none_or(|t| now.saturating_sub(t) > 500);
        self.last_burst = burst.then_some(now);
        let congested = self.delay_count >= 2 || overflow || pressure || early;
        let mut reason = if floor == [0; 2] {
            "hold"
        } else {
            "stable_path"
        };
        if congested {
            self.deferred_at = None;
            self.stable = 0;
            if self.last_cut == 0 || now.saturating_sub(self.last_cut) >= 380 {
                self.budget = (self.budget * 7 / 10).max(200);
                reason = if transient {
                    "burst_backoff"
                } else if overflow {
                    "overflow"
                } else if late {
                    "control_rtt"
                } else if busy {
                    "backlog"
                } else if early && !pressure {
                    "rising_queue"
                } else if pressure {
                    "path_and_frame_delay"
                } else {
                    "delay"
                };
                // Only use throughput as a capacity bound with unsatisfied demand.
                // A full queue or a simultaneous loss/delay spike justifies a faster cut.
                if two_hops
                    && capacity_sample
                    && !transient
                    && (overflow || busy)
                    && rx >= 100
                    && sent_kbps >= rx
                {
                    let safe = rx.saturating_mul(95) / 100;
                    self.budget = self.budget.min(safe.max(500));
                }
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
                let next = (self.budget * 11 / 10).min(self.limit);
                self.stable = 0;
                if mobile && !refresh_fits(self.budget, next, self.rtt.max(path_rtt)) {
                    self.deferred_at = Some(now);
                    reason = "refresh_headroom";
                } else {
                    self.deferred_at = None;
                    self.budget = next;
                    reason = "probe";
                }
            }
        } else if mobile
            && self
                .deferred_at
                .is_some_and(|t| now.saturating_sub(t) <= 10_000)
            && self.delay_count == 1
            && transit > 44
            && queue <= 18
            && control_rise <= 22
            && loss == 0
            && !late
            && !busy
        {
            // At 20 fps an IDR can dominate the p80 of a four-frame report.
            // After deferring an HD probe, skip isolated frame-only spikes.
            // Still require ten clean reports and run refresh_fits again.
            // A second delayed report enters the congestion branch above.
            reason = "refresh_wait";
        } else {
            // The first sample after the route changes may still carry
            // the previous RTT. Reset the clean count, not the bounded
            // deferral window, unless actual congestion was observed.
            if let Some(t) = self.deferred_at {
                if now.saturating_sub(t) <= 10_000 {
                    reason = "refresh_restart";
                } else {
                    self.deferred_at = None;
                }
            }
            self.stable = 0;
        }
        reason
    }
    pub fn current(&self) -> Plan {
        plan(self.budget, self.loss)
    }
    pub fn protected(&self, protection: Protection) -> Plan {
        let mut p = protection.allocate(self.current());
        // At full budget two parity shards still fit without reconfiguring
        // encoders. Keep the same pacer limit for short groups and keyframes.
        if protection == Protection::Reference && p.tier == 4 && self.loss >= 5 {
            p.parity = 2;
        }
        p
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defer_hd_refresh_until_the_path_recovers() {
        // metro-1709: a 2940 -> 3234 probe forced an extra IDR. Frame 143
        // was still the last confirmed one 354 ms after capture.
        let mut c = Controller::new(6000);
        c.budget = 2940;
        let mut report = Feedback {
            rtt_ms: 137,
            ..Default::default()
        };
        let mut reason = "";
        for i in 1..=10 {
            reason = c.update(i * 200, report, Hop::default(), 1200, true);
        }
        assert_eq!(reason, "refresh_headroom");
        assert_eq!((c.budget, c.current().tier), (2940, 2));
        report.rtt_ms = 65;
        for i in 11..=20 {
            reason = c.update(i * 200, report, Hop::default(), 1200, true);
        }
        assert_eq!(reason, "probe");
        assert_eq!((c.budget, c.current().tier), (3234, 3));
    }
    #[test]
    fn deferred_probe_survives_periodic_frame_delay_but_not_congestion() {
        let mut c = Controller::new(6000);
        c.budget = 2940;
        let mut r = Feedback {
            rtt_ms: 140,
            ..Default::default()
        };
        for i in 1..=10 {
            c.update(i * 200, r, Hop::default(), 1050, true);
        }
        assert_eq!(c.deferred_at, Some(2000));
        // One transitional sample has the old video RTT. It must reset
        // progress but leave room for ten clean post-change reports.
        r.rtt_ms = 100;
        r.queue_ms = 68;
        assert_eq!(
            c.update(
                2100,
                r,
                Hop {
                    rtt_ms: 80,
                    queue_ms: 30,
                    ..Default::default()
                },
                1050,
                true
            ),
            "refresh_restart"
        );
        r.rtt_ms = 58;
        let up = Hop {
            rtt_ms: 58,
            ..Default::default()
        };
        for i in 1..=11 {
            r.queue_ms = if i % 5 == 0 { 65 } else { 8 };
            let decision = c.update(2000 + i * 200, r, up, 1050, true);
            if i % 5 == 0 {
                assert_eq!(decision, "refresh_wait");
            }
            assert_eq!(c.budget, 2940);
        }
        assert_eq!(c.update(4400, r, up, 1050, true), "probe");
        assert_eq!((c.budget, c.deferred_at), (3234, None));
        c.budget = 2940;
        c.deferred_at = Some(4500);
        r.queue_ms = 65;
        assert_eq!(c.update(4600, r, up, 1050, true), "refresh_wait");
        assert_eq!(c.update(4800, r, up, 1050, true), "delay");
        assert_eq!((c.budget, c.deferred_at), (2058, None));
    }
    #[test]
    fn frame_delay_skip_requires_a_recent_deferral_and_clean_paths() {
        let r = Feedback {
            rtt_ms: 58,
            queue_ms: 68,
            ..Default::default()
        };
        for (deferred_at, queue_ms) in [(None, 0), (Some(10), 0), (Some(11000), 28)] {
            let mut c = Controller::new(6000);
            c.budget = 2940;
            c.deferred_at = deferred_at;
            c.stable = 9;
            c.update(
                12000,
                r,
                Hop {
                    rtt_ms: 58,
                    queue_ms,
                    ..Default::default()
                },
                1050,
                true,
            );
            assert_eq!(c.stable, 0);
            assert_eq!(c.deferred_at, deferred_at.filter(|t| 12000 - t <= 10_000));
        }
    }
    #[test]
    fn refresh_guard_only_gates_mobile_hd_transitions() {
        assert!(refresh_fits(2500, 2750, 137));
        assert!(refresh_fits(4900, 5390, 137));
        assert!(!refresh_fits(2940, 3234, 97));
        assert!(refresh_fits(2940, 3234, 96));
        let mut c = Controller::new(6000).with_mobile(false);
        c.budget = 2940;
        for i in 1..=10 {
            c.update(
                i * 200,
                Feedback {
                    rtt_ms: 137,
                    ..Default::default()
                },
                Hop::default(),
                1200,
                true,
            );
        }
        assert_eq!(c.budget, 3234);
    }
    #[test]
    fn a_source_limited_gap_does_not_replace_the_capacity_estimate() {
        // The trees-3907 observation had no overflow on either proxy.
        let mut c = Controller::new(6000);
        c.budget = 2940;
        let r = Feedback {
            rtt_ms: 81,
            received_kbps: 580,
            queue_ms: 18,
            loss_permille: 52,
            ..Default::default()
        };
        let up = Hop {
            rtt_ms: 73,
            queue_ms: 32,
            ..Default::default()
        };
        c.update(6906, r, up, 635, true);
        assert_eq!(c.budget, 2940);
        // Real sender backlog overrides the source-limited heuristic.
        c.update(
            7120,
            r,
            Hop {
                backlog_bytes: 15000,
                ..up
            },
            635,
            true,
        );
        assert_eq!(c.budget, 551);
    }
    #[test]
    fn consistent_dual_hop_delay_survives_sparse_losses_but_not_backlog() {
        let up = Hop {
            queue_ms: 72,
            rtt_ms: 113,
            loss_permille: 12,
            ..Default::default()
        };
        let mut r = Feedback {
            queue_ms: 75,
            rtt_ms: 137,
            received_kbps: 2400,
            downlink: Hop {
                rtt_ms: 21,
                queue_ms: 12,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut c = Controller::new(6000);
        for n in 1..=10 {
            c.update(n * 200, r, up, 2500, true);
        }
        assert_eq!(c.budget, 4200);
        r.downlink.backlog_bytes = 16000;
        c.update(2200, r, up, 2500, true);
        c.update(2400, r, up, 2500, true);
        assert_eq!(c.budget, 2280);
    }
    #[test]
    fn one_blackout_sample_is_not_a_capacity_measurement() {
        let up = Hop {
            queue_ms: 27,
            rtt_ms: 69,
            loss_permille: 524,
            ..Default::default()
        };
        let r = Feedback {
            received_kbps: 1132,
            rtt_ms: 86,
            queue_ms: 25,
            ..Default::default()
        };
        let mut c = Controller::new(6000);
        assert_eq!(c.update(200, r, up, 2001, true), "burst_backoff");
        assert_eq!(c.budget, 4200);
        c.update(400, r, up, 2001, true);
        c.update(600, r, up, 2001, true);
        assert_eq!(c.budget, 1075);
        let mut old = Controller::new(6000).with_mobile(false);
        old.update(200, r, up, 2001, true);
        assert_eq!(old.budget, 1075);
    }
    #[test]
    fn early_cut_requires_video_and_control_evidence_at_top_tier() {
        let up = Hop {
            queue_ms: 24,
            rtt_ms: 65,
            ..Default::default()
        };
        let r = Feedback {
            queue_ms: 35,
            rtt_ms: 86,
            ..Default::default()
        };
        let mut c = Controller::new(6000);
        c.update(200, Feedback { rtt_ms: 55, ..r }, up, 2500, true);
        c.update(400, Feedback { queue_ms: 20, ..r }, up, 2500, true);
        assert_eq!(c.budget, 6000);
        assert_eq!(c.update(600, r, up, 2500, true), "rising_queue");
        c.update(1000, r, up, 2500, true);
        assert_eq!(c.budget, 4200);
    }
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
    fn extra_idr_redundancy_requires_a_full_budget_and_reference_mode() {
        let high = plan(6000, 0);
        let low = plan(3000, 0);
        assert_eq!(Protection::Reference.frame_parity(&high, true, true), 2);
        assert_eq!(Protection::Reference.frame_parity(&high, false, true), 1);
        assert_eq!(Protection::Reference.frame_parity(&high, true, false), 1);
        assert_eq!(Protection::Reference.frame_parity(&low, true, true), 1);
        assert_eq!(Protection::Key.frame_parity(&high, true, true), 1);
        assert_eq!(Protection::Adaptive.frame_parity(&high, true, true), 0);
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
        c.update(200, congested, Hop::default(), 0, true);
        assert_eq!(c.current().tier, 4);
        c.update(400, Feedback::default(), Hop::default(), 0, true);
        c.update(600, congested, Hop::default(), 0, true);
        c.update(800, congested, Hop::default(), 0, true);
        assert_eq!(c.current().tier, 3);
    }
    #[test]
    fn second_path_only_limits_rate_when_busy_and_offered_load_is_high() {
        let mut c = Controller::new(6000);
        let mut report = Feedback {
            received_kbps: 1250,
            ..Default::default()
        };
        for i in 1..=5 {
            report.downlink.loss_permille = 70;
            c.update(200 * i, report, Hop::default(), 900, true);
        }
        assert_eq!(c.budget, 6000);
        assert_eq!(c.current().parity, 2);
        report.downlink.queue_ms = 60;
        assert_eq!(
            c.update(1200, report, Hop::default(), 2600, true),
            "overflow"
        );
        assert_eq!(c.budget, 1187);
        assert_eq!(c.current().tier, 1);
    }
    #[test]
    fn isolated_loss_increases_protection_inside_the_same_budget() {
        let mut c = Controller::new(6000);
        let before = c.protected(Protection::Reference);
        c.update(
            200,
            Feedback {
                loss_permille: 6,
                ..Default::default()
            },
            Hop::default(),
            2400,
            true,
        );
        let after = c.protected(Protection::Reference);
        assert_eq!(before.budget, after.budget);
        assert_eq!(before.main, after.main);
        assert_eq!(before.aux, after.aux);
        assert_eq!((before.parity, after.parity), (1, 2));
        assert_eq!(c.protected(Protection::Adaptive).parity, 0);
    }
    #[test]
    fn constant_propagation_does_not_cascade_into_monitor_only() {
        for (first, second, delay) in [(93, 1, 110), (92, 1, 4), (1, 94, 112)] {
            let mut c = Controller::new(6000);
            let report = Feedback {
                rtt_ms: 140,
                queue_ms: delay,
                downlink: Hop {
                    queue_ms: second,
                    ..Default::default()
                },
                ..Default::default()
            };
            let up = Hop {
                queue_ms: first,
                ..Default::default()
            };
            for i in 1..=18 {
                c.update(i * 200, report, up, 2800, true);
                assert!(c.current().tier >= 3);
            }
            assert_eq!(
                c.update(
                    3800,
                    Feedback {
                        loss_permille: 80,
                        ..report
                    },
                    up,
                    2800,
                    true
                ),
                "overflow"
            );
            for i in 20..=27 {
                c.update(
                    i * 200,
                    Feedback {
                        rtt_ms: 230,
                        ..report
                    },
                    up,
                    2800,
                    true,
                );
            }
            assert_eq!(c.current().tier, 1);
        }
    }
    #[test]
    fn growing_delays_and_gaps_do_not_create_a_false_floor() {
        let mut floor = DelayFloor::default();
        for i in 0..5 {
            assert_eq!(floor.sample(i * 200, [50 + 15 * i as u16, 0], true), [0, 0]);
        }
        assert_eq!(floor.sample(1000, [111, 0], true), [0, 0]);
        assert_eq!(floor.sample(1200, [109, 0], true), [110, 0]);
        assert_eq!(floor.sample(1800, [110, 0], true), [0, 0]);
        assert_eq!(floor.sample(2000, [110, 0], false), [0, 0]);
    }
    #[test]
    fn respond_before_overflow_only_when_both_delay_signals_agree() {
        let up = Hop {
            queue_ms: 61,
            rtt_ms: 109,
            ..Default::default()
        };
        let f = Feedback {
            rtt_ms: 116,
            queue_ms: 81,
            ..Default::default()
        };
        let mut c = Controller::new(6000);
        assert_eq!(c.update(200, f, up, 2400, true), "path_and_frame_delay");
        assert_eq!(c.budget, 4200);
        let mut isolated = Controller::new(6000);
        isolated.update(200, Feedback { queue_ms: 15, ..f }, up, 2400, true);
        assert_eq!(isolated.budget, 6000);
        let mut transient = Controller::new(6000);
        transient.update(200, Feedback { rtt_ms: 53, ..f }, up, 1800, true);
        assert_eq!(transient.budget, 6000);
        let mut legacy = Controller::new(6000);
        legacy.update(200, f, up, 2400, false);
        assert_eq!(legacy.budget, 6000);
    }
    #[test]
    fn down_fast_then_recover() {
        let mut c = Controller::new(6000);
        c.update(
            200,
            Feedback::default(),
            Hop {
                loss_permille: 80,
                ..Default::default()
            },
            0,
            false,
        );
        assert_eq!(c.budget, 4200);
        for i in 1..=10 {
            c.update(200 + i * 200, Feedback::default(), Hop::default(), 0, false);
        }
        assert_eq!(c.budget, 4620)
    }
}
