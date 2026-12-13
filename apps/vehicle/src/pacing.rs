//! One encoded frame per camera. A frame that has not been captured yet
//! consumes no queue space and cannot break an H.264 reference chain.
use super::*;
use bytes::Bytes;
use std::collections::VecDeque;

pub struct Pending {
    pub header: Header,
    pub packets: VecDeque<Bytes>,
    pub bytes: usize,
    pub left: usize,
    pub count: usize,
}

impl Pending {
    pub fn new(header: Header, packets: Vec<Bytes>) -> Self {
        let bytes = packets.iter().map(|p| p.len() + 48).sum();
        Self {
            header,
            count: packets.len(),
            packets: packets.into(),
            bytes,
            left: bytes,
        }
    }
}

/// Virtual finish time. A stalled scheduler never earns more than 6 ms of credit.
#[derive(Default)]
pub struct Pacer {
    due_us: u64,
    restore_at: u64,
    allowed: usize,
}
impl Pacer {
    pub fn reset(&mut self) {
        *self = Self {
            allowed: 3,
            ..Default::default()
        };
    }

    pub fn delay_us(bytes: usize, kbps: u32) -> u64 {
        (bytes as u64 * 8000).div_ceil(u64::from(kbps.max(1)))
    }
    fn charge(&mut self, now: u64, bytes: usize, kbps: u32) {
        self.due_us = self.due_us.max(now.saturating_sub(6000)) + Self::delay_us(bytes, kbps);
    }

    /// Brief keyframe bursts defer auxiliary work, sustained queue pressure
    /// suspends cameras. Ramp them back one at a time only after stability.
    pub fn auxiliaries(&mut self, now: u64, queue_us: u64, primary_us: u64) -> usize {
        if queue_us > 20_000 {
            self.allowed = 0;
            self.restore_at = now + 2_000_000;
        } else if now >= self.restore_at && self.allowed < 3 {
            self.allowed += 1;
            self.restore_at = now + 700_000;
        }
        if primary_us > 20_000 { 0 } else { self.allowed }
    }

    pub fn pump(&mut self, tracks: &mut [Track; 4], lane: &mut Lane<'_>) {
        let mut now = lane.origin.elapsed().as_micros() as u64;
        while !lane.paced || now >= self.due_us {
            let Some(index) = [lane.main, 1 - lane.main, 2, 3]
                .into_iter()
                .find(|&i| tracks[i].pending.is_some())
            else {
                break;
            };
            let t = &mut tracks[index];
            let p = t.pending.as_mut().unwrap();
            let h = p.header;
            if now / 1000 > h.capture_ms + 145 {
                event("expired", h, p.bytes, p.left as u64);
                t.invalidate();
                continue;
            }
            let n = p.packets.front().unwrap().len();
            // Quinn's nonblocking send otherwise evicts older datagrams silently.
            if lane.conn.datagram_send_buffer_space() < n {
                break;
            }
            let packet = p.packets.pop_front().unwrap();
            *lane.serial += 1;
            let packet = protocol::with_serial(packet, *lane.serial);
            if lane.conn.send_datagram(packet).is_err() {
                event("send_error", h, p.bytes, p.left as u64);
                t.invalidate();
                continue;
            }
            p.left -= n + 48;
            self.charge(now, n + 48, lane.kbps);
            if p.packets.is_empty() {
                if h.key {
                    t.last_key = h.capture_ms;
                    *lane.last_refresh = now / 1000;
                }
                event("submitted", h, p.bytes, p.count as u64);
                let mut s = lane.state.lock().unwrap();
                if s.epoch == h.epoch {
                    s.guard.frame(h.camera, h.frame, h.capture_ms);
                    s.tx_bytes += p.bytes as u64;
                    s.frames += 1;
                }
                t.pending = None;
            }
            now = lane.origin.elapsed().as_micros() as u64;
        }
    }
}

pub struct Lane<'a> {
    pub state: &'a Shared,
    pub conn: &'a Connection,
    pub origin: Instant,
    pub main: usize,
    pub kbps: u32,
    pub paced: bool,
    pub serial: &'a mut u64,
    pub last_refresh: &'a mut u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_credit_and_rate() {
        let mut p = Pacer::default();
        for _ in 0..4 {
            p.charge(1_000_000, 1000, 4000);
        }
        assert_eq!(p.due_us, 1_002_000);
        p.charge(10_000_000, 1000, 500);
        assert_eq!(p.due_us, 10_010_000);
        assert_eq!(Pacer::delay_us(32000, 3000), 85334);
    }
    #[test]
    fn suspend_and_stagger() {
        let mut p = Pacer::default();
        p.reset();
        assert_eq!(p.auxiliaries(0, 0, 40000), 0);
        assert_eq!(p.auxiliaries(1, 0, 0), 3);
        assert_eq!(p.auxiliaries(10, 21000, 0), 0);
        assert_eq!(p.auxiliaries(2_000_009, 0, 0), 0);
        assert_eq!(p.auxiliaries(2_000_010, 0, 0), 1);
        assert_eq!(p.auxiliaries(2_700_010, 0, 0), 2);
    }
}
