//! Shared wire types. Integers represent physical units explicitly, even on lossy paths.
use anyhow::{Result, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const VERSION: u16 = 2;
pub const MAX_RECORD: usize = 4096;
pub const CAMERAS: usize = 4;
pub const TICK_MS: u64 = 20;
pub const COMMAND_TTL: u64 = 200;
pub const WATCHDOG_MS: u64 = 250;
pub const FRAME_MAX_MS: u64 = 350;
pub const FRAME_SLOW_MS: u64 = 250;
pub const VIDEO_HEADER: usize = 44;
pub const CHUNK: usize = 1040;
pub const GROUP: usize = 8;
pub const MAX_FRAME: usize = 512 * 1024;

pub fn encode<T: Serialize>(msg: &T) -> Result<Bytes> {
    let data = postcard::to_stdvec(msg)?;
    ensure!(data.len() <= MAX_RECORD, "oversize record");
    Ok(data.into())
}
pub fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    ensure!(data.len() <= MAX_RECORD, "oversize record");
    let (value, remaining) = postcard::take_from_bytes(data)?;
    ensure!(remaining.is_empty(), "trailing bytes");
    Ok(value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Vehicle,
    Console,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Lane {
    Control,
    Video,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub car: String,
    pub name: String,
    pub role: Role,
    pub lane: Lane,
    pub link: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Ready(u64),
    Offline,
    Acquire(u64),
    Grant(u64, u64),
    Busy,
    Release(u64),
    Revoked(u64),
    Stop(u64),
    Stopped(u64),
    Reset(u64),
    Key(u64, u8),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Monitor,
    Armed,
    Driving,
    Limited,
    Stopping,
    Emergency,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct Input {
    pub steer: i16, // -1000 .. +1000
    pub throttle: u16,
    pub brake: u16, // 0 .. 1000
    pub reverse: bool,
    pub enabled: bool,
}
impl Input {
    pub fn valid(&self) -> bool {
        (-1000..=1000).contains(&self.steer) && self.throttle <= 1000 && self.brake <= 1000
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Command {
    pub lease: u64,
    pub seq: u64,
    pub echo_ms: u64,
    pub camera: u8,
    pub frame: u64,
    pub input: Input,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Telemetry {
    pub tick_ms: u64,
    pub mode: Mode,
    pub speed_cms: u16,
    pub reverse: bool,
    pub limit_cms: u16,
    pub view_ms: u16,
    pub command_ms: u16,
    pub accepted_seq: u64,
    pub accepted_frame: u64,
    pub accepted_camera: u8,
    pub stop_flags: u16,
    pub tier: u8,
    pub loss_permille: u16,
    pub budget_kbps: u32,
    pub rtt_ms: u16,
    pub distance_cm: u32,
}
/// Latched at the first stop transition. Conditions may coincide.
pub mod stop {
    pub const COMMAND: u16 = 1;
    pub const VIEW: u16 = 2;
    pub const TIER: u16 = 4;
    pub const RELEASE: u16 = 8;
    pub const DISCONNECT: u16 = 16;
    pub const EMERGENCY: u16 = 32;
    pub const SHIFT: u16 = 64;
    pub const CLEARANCE: u16 = 128;
    pub const TELEMETRY: u16 = 256;
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct Hop {
    pub rtt_ms: u16,
    pub queue_ms: u16,
    pub loss_permille: u16,
    pub backlog_bytes: u32,
    pub shed: u32,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct Feedback {
    pub downlink: Hop,
    pub received_kbps: u32,
    pub loss_permille: u16,
    pub rtt_ms: u16,
    pub queue_ms: u16,
    pub missing: u8,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Data {
    Input(Command),
    Status(Telemetry),
    Report(Feedback),
    Stop,
    Stopped,
    Ping(u64),
    Pong(u64, u64),
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Packet {
    pub epoch: u64,
    pub data: Data,
}

/// Fixed network-endian header. Group and shard indices are zero-based.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub epoch: u64,
    pub frame: u64,
    pub capture_ms: u64,
    pub length: u32,
    pub group: u16,
    pub shard: u8,
    pub parity: u8,
    pub camera: u8,
    pub key: bool,
    pub preview: bool,
    pub serial: u64,
}
/// Number the wire order after the pacer has interleaved camera queues.
/// Locally discarded unsent shards never create artificial network loss.
pub fn with_serial(packet: Bytes, serial: u64) -> Bytes {
    let mut packet = bytes::BytesMut::from(packet);
    packet[28..36].copy_from_slice(&serial.to_be_bytes());
    packet.freeze()
}
impl Header {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend([
            b'V',
            VERSION as u8,
            self.camera,
            u8::from(self.key) | (u8::from(self.preview) << 1),
        ]);
        for value in [self.epoch, self.frame, self.capture_ms, self.serial] {
            out.extend(value.to_be_bytes());
        }
        out.extend(self.length.to_be_bytes());
        out.extend(self.group.to_be_bytes());
        out.extend([self.shard, self.parity]);
    }
    pub fn read(b: &[u8]) -> Option<Self> {
        if b.len() <= VIDEO_HEADER
            || b.len() > VIDEO_HEADER + CHUNK
            || b[..2] != [b'V', VERSION as u8]
            || b[2] >= 4
            || !matches!(b[3], 0 | 1 | 3)
        {
            return None;
        }
        let word = |pos: usize| u64::from_be_bytes(b[pos..pos + 8].try_into().unwrap());
        let h = Self {
            epoch: word(4),
            frame: word(12),
            capture_ms: word(20),
            serial: word(28),
            length: u32::from_be_bytes(b[36..40].try_into().ok()?),
            group: u16::from_be_bytes([b[40], b[41]]),
            shard: b[42],
            parity: b[43],
            camera: b[2],
            key: b[3] != 0,
            preview: b[3] == 3,
        };
        if h.length == 0
            || h.length as usize > MAX_FRAME
            || h.parity > 2
            || h.frame == 0
            || h.count() == 0
            || usize::from(h.shard) >= h.count() + usize::from(h.parity)
        {
            return None;
        }
        let len = if h.parity != 0 {
            h.fec_width()
        } else {
            (h.length as usize - (h.group as usize * GROUP + h.shard as usize) * CHUNK).min(CHUNK)
        };
        (b.len() == VIDEO_HEADER + len).then_some(h)
    }
    /// Shorten every shard of the last group equally, including parity.
    /// A 60-byte delta frame should not require three MTU-sized datagrams.
    pub fn fec_width(&self) -> usize {
        let remaining = (self.length as usize).saturating_sub(self.group as usize * GROUP * CHUNK);
        remaining.min(GROUP * CHUNK).div_ceil(self.count().max(1))
    }
    pub fn count(&self) -> usize {
        (self.length as usize)
            .div_ceil(CHUNK)
            .saturating_sub(self.group as usize * GROUP)
            .min(GROUP)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn monitor_frames_must_be_marked_as_independent() {
        let h = Header {
            epoch: 1,
            frame: 2,
            camera: 0,
            preview: true,
            key: true,
            length: 1,
            ..Default::default()
        };
        let mut packet = Vec::new();
        h.write(&mut packet);
        packet.push(1);
        assert_eq!(Header::read(&packet), Some(h));
        for invalid in [2, 4, 128] {
            packet[3] = invalid;
            assert!(Header::read(&packet).is_none());
        }
        packet[3] = 1;
        packet[1] = 1;
        assert!(Header::read(&packet).is_none());
    }
    #[test]
    fn rejects_invalid() {
        let mut data = encode(&Event::Stop(1)).unwrap().to_vec();
        data.push(0);
        assert!(decode::<Event>(&data).is_err());
        assert!(Header::read(&[0; 55]).is_none());
        assert!(
            !Input {
                steer: i16::MIN,
                ..Default::default()
            }
            .valid()
        );
    }
}
