//! Video feedback uses the vehicle's packet serial, never the frame number.
use std::collections::{BTreeSet, VecDeque};

#[derive(Default)]
pub struct Window {
    serials: BTreeSet<u64>,
    finalized: Option<u64>,
    seal: Option<u64>,
    bytes: u64,
    loss: transport::loss::LossWindow,
    // Monotonic minimum of recent transit times, independent of fixed propagation.
    floor: VecDeque<(u64, u16)>,
    transit: Vec<u16>,
}
impl Window {
    pub fn packet(&mut self, serial: u64, bytes: usize) {
        if self.finalized.is_some_and(|s| serial <= s) {
            return;
        }
        if self.serials.len() >= 4096 && !self.serials.contains(&serial) {
            // Discard an ambiguous sample, never allocate based on a wire value.
            self.serials.clear();
            self.seal = None;
            self.finalized = None;
        }
        if self.serials.insert(serial) {
            self.bytes = self.bytes.saturating_add(bytes as u64);
        }
    }
    pub fn frame(&mut self, now: u64, age: u16) {
        while self
            .floor
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) > 5000)
        {
            self.floor.pop_front();
        }
        while self.floor.back().is_some_and(|&(_, a)| a >= age) {
            self.floor.pop_back();
        }
        self.floor.push_back((now, age));
        if self.transit.len() < 128 {
            self.transit.push(age);
        }
    }
    /// Seal at the highest observed serial, then allow another report interval
    /// for packets reordered across the boundary. Media delivery never waits.
    pub fn report(&mut self, elapsed: u64) -> (u16, u32, u16) {
        let mut loss = 0;
        if let Some(end) = self.seal.take() {
            let low = self
                .finalized
                .map(|s| s.saturating_add(1))
                .or_else(|| self.serials.first().copied())
                .unwrap_or(end);
            let n = end.saturating_sub(low).saturating_add(1);
            let mut received = 0;
            while self.serials.first().is_some_and(|&s| s <= end) {
                self.serials.pop_first();
                received += 1;
            }
            if (8..=4096).contains(&n) {
                loss = self.loss.sample(n, n - received);
            }
            self.finalized = Some(end);
        }
        self.seal = self.serials.last().copied();
        let rate = (std::mem::take(&mut self.bytes).saturating_mul(8) / elapsed.max(1))
            .min(u32::MAX as u64) as u32;
        self.transit.sort_unstable();
        let queue = self
            .transit
            .get(self.transit.len() * 4 / 5)
            .map_or(0, |a| a.saturating_sub(self.floor.front().unwrap().1));
        self.transit.clear();
        (loss, rate, queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_packets_close_a_gap_and_duplicates_do_not_mask_future_loss() {
        let mut w = Window::default();
        for n in (1..=10).filter(|n| *n != 5) {
            w.packet(n, 100)
        }
        w.packet(9, 100);
        assert_eq!(w.report(200), (0, 36, 0));
        w.packet(5, 100);
        for n in 12..=20 {
            w.packet(n, 100);
        }
        assert_eq!(w.report(200), (0, 40, 0));
        w.packet(1, 100);
        assert_eq!(w.report(200), (100, 0, 0));
        assert_eq!(w.report(200), (0, 0, 0));
    }
    #[test]
    fn long_idle_gaps_and_fixed_propagation_are_not_congestion() {
        let mut w = Window::default();
        w.packet(1, 100);
        w.packet(u64::MAX, 100);
        w.frame(0, 140);
        assert_eq!(w.report(200), (0, 8, 0));
        w.frame(1000, 180);
        assert_eq!(w.report(200), (0, 0, 40));
        w.frame(7000, 180);
        assert_eq!(w.report(200), (0, 0, 0));
    }
}
