//! Per-direction serializer and loss process. Both QUIC lanes use one FIFO.
use anyhow::{Result, ensure};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::Deserialize;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub at_ms: u64,
    up_kbps: u32,
    #[serde(default = "down_rate")]
    down_kbps: u32,
    rtt_ms: u64,
    up_delay_ms: Option<u64>,
    down_delay_ms: Option<u64>,
    loss_percent: f64,
    up_loss_percent: Option<f64>,
    down_loss_percent: Option<f64>,
    #[serde(default)]
    jitter_ms: u64,
    #[serde(default = "queue_limit")]
    queue_ms: u64,
    #[serde(default)]
    blackout: bool,
    #[serde(default)]
    up_blackout: bool,
    #[serde(default)]
    down_blackout: bool,
    #[serde(default)]
    reorder: bool,
    #[serde(default)]
    reorder_percent: f64,
    #[serde(default = "hold")]
    hold_ms: u64,
    #[serde(default)]
    duplicate_percent: f64,
    #[serde(default)]
    up_cross_kbps: u32,
    #[serde(default)]
    down_cross_kbps: u32,
    #[serde(default)]
    grant_ms: u64,
    #[serde(default)]
    up_retry_percent: f64,
    #[serde(default)]
    down_retry_percent: f64,
    #[serde(default = "retry_delay")]
    retry_ms: u64,
    // None = independent losses. Otherwise mean bad run length in packets.
    burst_packets: Option<u32>,
}
fn retry_delay() -> u64 {
    8
}
fn down_rate() -> u32 {
    50_000
}
fn queue_limit() -> u64 {
    85
}
fn hold() -> u64 {
    35
}

impl Stage {
    pub fn blocked(&self, up: bool) -> bool {
        self.blackout
            || if up {
                self.up_blackout
            } else {
                self.down_blackout
            }
    }
    fn rate(&self, up: bool) -> u64 {
        u64::from(if up {
            self.up_kbps - self.up_cross_kbps
        } else {
            self.down_kbps - self.down_cross_kbps
        })
    }
    fn loss(&self, up: bool) -> f64 {
        let override_pct = if up {
            self.up_loss_percent
        } else {
            self.down_loss_percent
        };
        override_pct.unwrap_or(self.loss_percent) / 100.
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.at_ms <= 86_400_000
                && self.up_kbps > self.up_cross_kbps
                && self.down_kbps > self.down_cross_kbps
                && self.grant_ms <= 100
                && self.retry_ms <= 500
                && self.rtt_ms <= 5000
                && self.jitter_ms <= 1000
                && self.queue_ms <= 5000
                && self.hold_ms <= 5000
                && self.up_delay_ms.unwrap_or_default() <= 5000
                && self.down_delay_ms.unwrap_or_default() <= 5000,
            "invalid rate, time or queue"
        );
        for value in [
            self.loss_percent,
            self.up_loss_percent.unwrap_or_default(),
            self.down_loss_percent.unwrap_or_default(),
            self.reorder_percent,
            self.duplicate_percent,
            self.up_retry_percent,
            self.down_retry_percent,
        ] {
            ensure!((0.0..=100.0).contains(&value), "invalid percentage");
        }
        if let Some(n) = self.burst_packets {
            ensure!((2..=10000).contains(&n), "invalid burst length");
            for up in [true, false] {
                let p = self.loss(up);
                ensure!(
                    p <= f64::from(n) / (f64::from(n) + 1.),
                    "impossible burst loss probability"
                );
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Stats {
    pub rx: u64,
    pub rx_bytes: u64,
    pub tx: u64,
    pub tx_bytes: u64,
    pub overflow: u64,
    pub loss: u64,
    pub blocked: u64,
    pub flushed: u64,
    pub held: u64,
    pub copies: u64,
    pub errors: u64,
    pub peak_queue_us: u64,
    pub retries: u64,
    pub retry_bytes: u64,
    pub grant_wait_us: u64,
}

pub struct Path {
    up: bool,
    rng: StdRng,
    bad: bool,
    free: Instant,
    last: Instant,
    pub stats: Stats,
}

impl Path {
    pub fn new(up: bool, seed: u64, now: Instant) -> Self {
        Self {
            up,
            rng: StdRng::seed_from_u64(seed ^ if up { 0 } else { 1 << 63 }),
            bad: false,
            free: now,
            last: now,
            stats: Stats::default(),
        }
    }
    pub fn change(&mut self, s: &Stage, now: Instant) {
        self.bad = false;
        if s.blocked(self.up) {
            self.free = now;
            self.last = now;
        }
    }
    fn lost(&mut self, s: &Stage) -> bool {
        let p = s.loss(self.up);
        if let Some(n) = s.burst_packets {
            // Two-state Gilbert model. Good delivers, bad drops. Switch first.
            let exit = 1. / f64::from(n);
            let enter = (p * exit / (1. - p)).min(1.);
            if self.rng.gen_bool(if self.bad { exit } else { enter }) {
                self.bad = !self.bad;
            }
            self.bad
        } else {
            self.rng.gen_bool(p)
        }
    }
    #[cfg(test)]
    fn schedule(&mut self, now: Instant, bytes: u64, s: &Stage) -> Option<(Instant, bool)> {
        self.schedule_route(now, bytes, now, std::slice::from_ref(s))
    }

    /// Earliest FIFO completion. Work is in milli-bits (kbps * microseconds).
    /// A queued packet may start several samples later than its arrival.
    fn finish(&self, zero: Instant, start: Instant, bytes: u64, route: &[Stage]) -> Instant {
        let mut t = start.duration_since(zero).as_micros() as u64;
        let mut work = bytes * 8000;
        let mut i = route
            .partition_point(|s| s.at_ms * 1000 <= t)
            .saturating_sub(1);
        loop {
            let rate = route[i].rate(self.up);
            let duration = work.div_ceil(rate);
            if let Some(next) = route.get(i + 1) {
                let remaining = next.at_ms * 1000 - t;
                if remaining < duration {
                    work -= remaining * rate;
                    t += remaining;
                    i += 1;
                    continue;
                }
            }
            return zero + Duration::from_micros(t + duration);
        }
    }

    pub fn schedule_route(
        &mut self,
        now: Instant,
        bytes: u64,
        zero: Instant,
        route: &[Stage],
    ) -> Option<(Instant, bool)> {
        let s = &route[0];
        self.stats.rx += 1;
        self.stats.rx_bytes += bytes;
        if s.blocked(self.up) {
            self.stats.blocked += 1;
            return None;
        }
        let wait = self.free.saturating_duration_since(now);
        if wait > Duration::from_millis(s.queue_ms) {
            self.stats.overflow += 1;
            return None;
        }
        self.stats.peak_queue_us = self.stats.peak_queue_us.max(wait.as_micros() as u64);
        let pct = if self.up {
            s.up_retry_percent
        } else {
            s.down_retry_percent
        };
        let retry = pct > 0. && self.rng.gen_bool(pct / 100.);
        let extra = if retry { bytes } else { 0 };
        self.stats.retries += u64::from(retry);
        self.stats.retry_bytes += extra;
        let start = now + wait;
        self.free = if route.len() == 1 {
            start + Duration::from_micros(((bytes + extra) * 8000).div_ceil(s.rate(self.up)))
        } else {
            self.finish(zero, start, bytes + extra, route)
        };
        if self.lost(s) {
            self.stats.loss += 1;
            return None;
        }
        let fixed = if self.up {
            s.up_delay_ms
        } else {
            s.down_delay_ms
        };
        let base = fixed.map_or(s.rtt_ms * 500, |ms| ms * 1000);
        let jitter = self.rng.gen_range(0..=s.jitter_ms * 2) * 1000;
        let delay = (base + jitter).saturating_sub(s.jitter_ms * 1000);
        // The scheduler releases completed packets in batches. Grant waiting
        // and the retry feedback delay overlap serialization of later packets.
        let ready = self.free + Duration::from_millis(if retry { s.retry_ms } else { 0 });
        let grant = s.grant_ms * 1000;
        let at = if grant > 0 {
            let elapsed = ready.duration_since(zero).as_micros() as u64;
            let wait = (grant - elapsed % grant) % grant;
            self.stats.grant_wait_us += wait;
            ready + Duration::from_micros(wait)
        } else {
            ready
        } + Duration::from_micros(delay);
        self.last = if s.reorder { at } else { at.max(self.last) };
        // Inject delayed packets and duplicates after the bottleneck, without
        // making following packets wait for the extra delay.
        let held = self.rng.gen_bool(s.reorder_percent / 100.);
        let copy = self.rng.gen_bool(s.duplicate_percent / 100.);
        self.stats.held += u64::from(held);
        self.stats.copies += u64::from(copy);
        Some((
            self.last + Duration::from_millis(if held { s.hold_ms } else { 0 }),
            copy,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stage(extra: &str) -> Stage {
        toml::from_str(&format!(
            "at_ms=0\nup_kbps=1000\nrtt_ms=50\nloss_percent=0.0\n{extra}"
        ))
        .unwrap()
    }
    #[test]
    fn shared_rate_and_delay() {
        let now = Instant::now();
        let mut path = Path::new(true, 0, now);
        let s = stage("queue_ms=16");
        for i in 1..4 {
            let at = path.schedule(now, 1000, &s).unwrap().0;
            assert_eq!((at - now).as_millis(), 25 + 8 * i);
        }
        assert!(path.schedule(now, 1000, &s).is_none());
        assert_eq!(path.stats.overflow, 1);
    }
    #[test]
    fn asymmetric_delay_loss_and_cut() {
        let now = Instant::now();
        let mut down = Path::new(false, 0, now);
        let mut up = Path::new(true, 0, now);
        let s = stage("up_loss_percent=100.0\ndown_kbps=500\ndown_delay_ms=7");
        assert!(up.schedule(now, 1000, &s).is_none());
        assert_eq!(up.stats.loss, 1);
        assert_eq!(
            (down.schedule(now, 1000, &s).unwrap().0 - now).as_millis(),
            23
        );
        let cut = stage("down_blackout=true");
        down.change(&cut, now);
        assert!(down.schedule(now, 1000, &cut).is_none());
        assert!(up.schedule(now, 1000, &cut).is_some());
        assert_eq!(down.stats.blocked, 1);
        assert_eq!(
            (down.schedule(now, 1000, &s).unwrap().0 - now).as_millis(),
            23
        );
    }
    #[test]
    fn extra_delay_does_not_block_next_packet() {
        let now = Instant::now();
        let mut up = Path::new(true, 1, now);
        let (a, copy) = up
            .schedule(
                now,
                1000,
                &stage("reorder_percent=100.0\nduplicate_percent=100.0"),
            )
            .unwrap();
        let (b, _) = up.schedule(now, 1000, &stage("")).unwrap();
        assert!(copy && b < a);
    }
    #[test]
    fn burst_distribution_and_repeatability() {
        let s = stage("up_loss_percent=5.0\nburst_packets=5");
        let now = Instant::now();
        let mut a = Path::new(true, 12, now);
        let mut b = Path::new(true, 12, now);
        let (mut runs, mut prev) = (0, false);
        for i in 0..100_000 {
            let t = now + Duration::from_millis(i);
            let lost = a.schedule(t, 100, &s).is_none();
            assert_eq!(lost, b.schedule(t, 100, &s).is_none());
            if lost && !prev {
                runs += 1
            }
            prev = lost;
        }
        assert!((4400..5600).contains(&a.stats.loss));
        assert!((4.5..5.5).contains(&(a.stats.loss as f64 / f64::from(runs))));
    }
    #[test]
    fn charged_work_crosses_service_boundaries_even_when_queued() {
        let t = Instant::now();
        let mut up = Path::new(true, 0, t);
        let mut route = [stage("up_cross_kbps=500"), stage(""), stage("")];
        route[1].at_ms = 4;
        route[1].up_kbps = 2000;
        route[2].at_ms = 6;
        // First 4ms serve 2kb, next 2ms serve 4kb, final 2ms serve 2kb.
        for ms in [33, 41] {
            assert_eq!(
                up.schedule_route(t, 1000, t, &route).unwrap().0 - t,
                Duration::from_millis(ms)
            );
        }
    }
    #[test]
    fn retry_consumes_capacity_and_aligns_to_grant_only_on_configured_direction() {
        let t = Instant::now();
        let s = stage("up_retry_percent=100.0\nretry_ms=8\ngrant_ms=10\ndown_kbps=1000");
        let mut up = Path::new(true, 2, t);
        let mut down = Path::new(false, 2, t);
        assert_eq!((up.schedule(t, 1000, &s).unwrap().0 - t).as_millis(), 55);
        assert_eq!((down.schedule(t, 1000, &s).unwrap().0 - t).as_millis(), 35);
        assert_eq!((up.free - t).as_millis(), 16);
        assert_eq!(
            (
                up.stats.retries,
                up.stats.retry_bytes,
                up.stats.grant_wait_us
            ),
            (1, 1000, 6000)
        );
        assert_eq!(down.stats.retries, 0);
    }
    #[test]
    fn rejects_bad_profiles() {
        for extra in [
            "down_kbps=0",
            "up_cross_kbps=1000",
            "down_retry_percent=101.0",
            "grant_ms=101",
            "retry_ms=501",
            "down_loss_percent=nan",
            "duplicate_percent=101.0",
            "burst_packets=1",
            "burst_packets=2\nup_loss_percent=90.0",
        ] {
            assert!(stage(extra).validate().is_err());
        }
    }
}
