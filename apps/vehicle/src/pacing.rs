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
    spread_short: bool,
}

impl Pending {
    /// Leave headroom for the deltas after a large primary refresh. Never
    /// increase the negotiated rate or stretch an IDR beyond an 85 ms
    /// serialization budget if it would fit at the original rate.
    pub fn rate(&self, lane_kbps: u32, smooth_primary: bool) -> u32 {
        if !smooth_primary || !self.header.key {
            return lane_kbps;
        }
        // Use the original charged size throughout, even after most of the
        // shards have gone out. Using bytes left would slow the tail.
        let required = (self.bytes as u64 * 8).div_ceil(85);
        u64::from(lane_kbps).min(required.max(4400)) as u32
    }

    pub fn new(header: Header, mut packets: Vec<Bytes>, interleave: bool) -> Self {
        let stride = GROUP + usize::from(header.parity);
        let protect = interleave && header.parity > 0;
        let spread_short =
            protect && packets.len() <= stride && packets.first().is_some_and(|p| p.len() <= 600);
        // A very short final group and all its parity can otherwise share
        // a single QUIC packet. Transpose groups before allocating serials.
        if protect && packets.len() > stride {
            let mut ordered = Vec::with_capacity(packets.len());
            for i in 0..stride {
                ordered.extend(packets[i..].iter_mut().step_by(stride).map(std::mem::take));
            }
            packets = ordered;
        }
        let bytes = packets.iter().map(|p| p.len() + 48).sum();
        Self {
            header,
            spread_short,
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
            let rate = p.rate(lane.kbps, lane.smooth_idr && index == lane.main);
            self.charge(now, n + 48, rate);
            if p.spread_short && !p.packets.is_empty() {
                // A single small group has no other groups to interleave.
                // Give Quinn a scheduling opportunity between redundant shards.
                self.due_us = self.due_us.max(now + 1000);
            }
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
    pub smooth_idr: bool,
    pub serial: &'a mut u64,
    pub last_refresh: &'a mut u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_idr_tail_survives_any_three_consecutive_missing_datagrams() {
        // Four full groups + a 140 byte group from the loss1-505 capture.
        let data: Vec<u8> = (0..33420).map(|i| (i % 251) as u8).collect();
        let h = Header {
            frame: 1,
            key: true,
            parity: 2,
            ..Default::default()
        };
        let parts = media::split(h, &data, &mut 0).unwrap();
        let before = Pending::new(h, parts.clone(), false);
        let after = Pending::new(h, parts, true);
        assert_eq!((before.count, after.count), (43, 43));
        assert_eq!(before.bytes, after.bytes);
        let receive = |p: &Pending, lost: usize| {
            let mut q = media::Reorder::default();
            for (idx, b) in p.packets.iter().enumerate() {
                if !(lost..lost + 3).contains(&idx) {
                    q.push(Header::read(b).unwrap(), b, 0);
                }
            }
            q.next(60, 25).map(|x| x.1)
        };
        assert!(receive(&before, 40).is_none());
        for i in 0..=40 {
            assert_eq!(receive(&after, i).as_deref(), Some(data.as_slice()));
        }
    }
    #[test]
    fn recover_two_losses_in_the_same_group_before_feedback() {
        // Reproduce loss1-808, frame 124. Its serials started at 954.
        let data: Vec<u8> = (0..33180).map(|i| (i % 251) as u8).collect();
        let mode = Protection::Reference;
        let plan = mode.allocate(network::plan(6000, 0));
        let recover = |protect| {
            let h = Header {
                frame: 124,
                key: true,
                parity: mode.frame_parity(&plan, true, protect),
                ..Default::default()
            };
            let p = Pending::new(h, media::split(h, &data, &mut 0).unwrap(), true);
            let mut q = media::Reorder::default();
            for (idx, b) in p.packets.iter().enumerate() {
                let head = Header::read(b).unwrap();
                if matches!(idx + 954, 968 | 976) {
                    assert_eq!(head.group, 2);
                } else {
                    q.push(head, b, 0);
                }
            }
            q.next(60, 25).map(|a| a.1)
        };
        assert!(recover(false).is_none());
        assert_eq!(recover(true), Some(data));
    }
    #[test]
    fn space_short_single_groups_only_when_enabled() {
        let h = Header {
            frame: 1,
            parity: 1,
            ..Default::default()
        };
        let parts = media::split(h, &[8; 60], &mut 0).unwrap();
        assert!(Pending::new(h, parts.clone(), true).spread_short);
        assert!(!Pending::new(h, parts, false).spread_short);
    }
    #[test]
    fn spread_refresh_before_the_first_congestion_report() {
        // cap3-606: the 33,962-byte IDR cost 47,602 bytes with protection.
        let h = Header {
            key: true,
            parity: 2,
            ..Default::default()
        };
        let mut p = Pending::new(h, media::split(h, &[0; 33962], &mut 0).unwrap(), true);
        assert_eq!(p.bytes, 47602);
        let nominal = p.rate(5900, false);
        let paced = p.rate(5900, true);
        assert_eq!(nominal, 5900);
        assert!(Pacer::delay_us(p.bytes, paced) <= 85_000);
        // A half-rate link needs at least 20 ms less queue space for
        // this refresh, before considering credit and transport timing.
        let excess = |rate| Pacer::delay_us(p.bytes, 3000) - Pacer::delay_us(p.bytes, rate);
        assert!(excess(nominal) >= excess(paced) + 20_000);
        p.left = 1000;
        assert_eq!(p.rate(5900, true), paced);
        assert_eq!(p.rate(2900, true), 2900);
        p.header.key = false;
        assert_eq!(p.rate(5900, true), 5900);
    }
    #[test]
    fn refresh_pacing_respects_large_frame_and_lower_rate_limits() {
        let h = Header {
            key: true,
            ..Default::default()
        };
        let p = Pending::new(h, media::split(h, &[0; 55_000], &mut 0).unwrap(), true);
        assert!(p.rate(5900, true) > 4400);
        assert!(Pacer::delay_us(p.bytes, p.rate(5900, true)) <= 85_000);
        assert_eq!(p.rate(4900, true), 4900);
    }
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
