//! Per-viewer decisions. Dropping a reference suppresses its dependent deltas
//! until a new IDR. Never evict a packet from another viewer's QUIC queue.
use protocol::{CAMERAS, CHUNK, GROUP, Header, Hop, VIDEO_HEADER};
use quinn::Connection;
use std::{collections::VecDeque, time::Instant};

#[derive(Default)]
struct Gate {
    decisions: VecDeque<(u64, bool)>,
    newest: u64,
    broken: bool,
}
impl Gate {
    fn admit(&mut self, h: Header, congested: bool) -> bool {
        if let Some((_, ok)) = self.decisions.iter().find(|(id, _)| *id == h.frame) {
            return *ok;
        }
        if self.newest.saturating_sub(h.frame) >= 8 {
            return false;
        }
        let ok = !congested && (!self.broken || h.key);
        if h.frame > self.newest {
            self.newest = h.frame;
            self.broken = !ok;
        }
        self.decisions.push_back((h.frame, ok));
        if self.decisions.len() > 8 {
            self.decisions.pop_front();
        }
        ok
    }
}

#[derive(Default)]
pub struct Egress {
    epoch: u64,
    gates: [Gate; CAMERAS],
    last_sample: Option<Instant>,
    sent: u64,
    lost: u64,
    shed: u32,
    loss: transport::loss::LossWindow,
    pub pressure: bool,
    pub peak: usize,
}
impl Egress {
    pub fn require_idr(&mut self) {
        for gate in &mut self.gates {
            gate.decisions.clear();
            gate.broken = true;
        }
    }
    pub fn admit(&mut self, h: Header, space: usize, main: u8, driver: bool) -> bool {
        if h.epoch != self.epoch {
            *self = Self {
                epoch: h.epoch,
                ..Default::default()
            };
        }
        let backlog = 65536usize.saturating_sub(space);
        self.peak = self.peak.max(backlog);
        let n = h.length as usize;
        let shards = n.div_ceil(CHUNK);
        let extra = shards.div_ceil(GROUP) * h.parity as usize;
        let estimate = n + shards * VIDEO_HEADER + extra * (CHUNK + VIDEO_HEADER) + GROUP;
        let congested = estimate > space
            || (h.camera != main && (backlog > 12288 || (!driver && self.pressure)));
        let gate = &mut self.gates[h.camera as usize];
        let new = h.frame > gate.newest;
        let ok = gate.admit(h, congested);
        if new && !ok {
            self.shed = self.shed.saturating_add(1);
        }
        ok
    }
    pub fn feedback(&mut self, conn: &Connection) -> Hop {
        let p = conn.stats().path;
        let sent = p.sent_packets.saturating_sub(self.sent);
        let lost = p.lost_packets.saturating_sub(self.lost);
        let backlog = self
            .peak
            .max(65536usize.saturating_sub(conn.datagram_send_buffer_space()));
        let loss = if self.last_sample.is_some() {
            self.loss.sample(sent, lost)
        } else {
            0
        };
        let queue = p.rtt.saturating_sub(p.min_rtt).as_millis().min(65535) as u16;
        self.pressure = backlog > 12288 || queue > 40 || loss > 50;
        self.sent = p.sent_packets;
        self.lost = p.lost_packets;
        self.last_sample = Some(Instant::now());
        self.peak = 0;
        Hop {
            rtt_ms: p.rtt.as_millis().min(65535) as u16,
            queue_ms: queue,
            loss_permille: loss,
            backlog_bytes: backlog as u32,
            shed: std::mem::take(&mut self.shed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slow_observer_never_changes_driver_gate() {
        let mut slow = Egress::default();
        let mut owner = Egress::default();
        let mut h = Header {
            epoch: 1,
            frame: 1,
            camera: 1,
            key: true,
            length: 2200,
            ..Default::default()
        };
        assert!(!slow.admit(h, 1000, 0, false));
        assert!(!slow.admit(h, 65536, 0, false));
        assert!(owner.admit(h, 65536, 0, true));
        h.frame += 1;
        h.key = false;
        assert!(!slow.admit(h, 65536, 0, false));
        assert!(owner.admit(h, 65536, 0, true));
        h.frame += 1;
        h.key = true;
        assert!(slow.admit(h, 65536, 0, false));
        slow.require_idr();
        h.frame += 1;
        h.key = false;
        assert!(!slow.admit(h, 65536, 0, true));
        h.frame += 1;
        h.key = true;
        assert!(slow.admit(h, 65536, 0, true));
    }
}
