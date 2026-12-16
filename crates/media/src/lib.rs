//! H.264 access units, bounded packet reorder and per-frame Reed-Solomon protection.
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
pub use openh264::formats::YUVBuffer;
use openh264::{OpenH264API, Timestamp, decoder::Decoder, encoder::*, formats::YUVSource};
use protocol::*;
use reed_solomon_erasure::galois_8::ReedSolomon;
use std::collections::BTreeMap;

pub trait CameraSource {
    fn capture(&self, camera: u8, width: usize, height: usize) -> YUVBuffer;
}
pub trait VideoEncoder {
    fn compress(
        &mut self,
        image: &YUVBuffer,
        capture_ms: u64,
        force_key: bool,
    ) -> Result<(bool, Vec<u8>)>;
}
pub struct H264 {
    inner: Encoder,
    started: bool,
}
impl H264 {
    pub fn new(kbps: u32, fps: u32) -> Result<Self> {
        // Constrain simultaneous IDR bursts, including when all four tracks start.
        let min_qp = match kbps {
            0..=250 => 47,
            251..=400 => 39,
            401..=800 => 36,
            801..=1800 => 35,
            _ => 33,
        };
        let config = EncoderConfig::new()
            .qp(QpRange::new(min_qp, 51))
            .bitrate(BitRate::from_bps(kbps * 1000))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .complexity(Complexity::Low)
            .profile(Profile::Baseline)
            .num_threads(1)
            .skip_frames(true)
            .intra_frame_period(IntraFramePeriod::auto());
        Ok(Self {
            inner: Encoder::with_api_config(OpenH264API::from_source(), config)?,
            started: false,
        })
    }
}
impl VideoEncoder for H264 {
    fn compress(
        &mut self,
        image: &YUVBuffer,
        capture_ms: u64,
        force_key: bool,
    ) -> Result<(bool, Vec<u8>)> {
        if self.started && force_key {
            self.inner.force_intra_frame();
        }
        self.started = true;
        let packet = self
            .inner
            .encode_at(image, Timestamp::from_millis(capture_ms))?;
        Ok((packet.frame_type() == FrameType::IDR, packet.to_vec()))
    }
}
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub yuv: Vec<u8>,
    pub header: Header,
}
pub struct Player(Decoder);
impl Player {
    pub fn new() -> Result<Self> {
        Ok(Self(Decoder::new()?))
    }
    pub fn decode(&mut self, h: Header, data: &[u8]) -> Result<Image> {
        let frame = self.0.decode(data)?.context("decoder needs IDR")?;
        let (w, hgt) = frame.dimensions();
        ensure!(
            w <= 1920 && hgt <= 1080 && w % 2 == 0 && hgt % 2 == 0,
            "unexpected frame size"
        );
        let (ys, us, vs) = frame.strides();
        let mut yuv = Vec::with_capacity(w * hgt * 3 / 2);
        for (buf, stride, width, height) in [
            (frame.y(), ys, w, hgt),
            (frame.u(), us, w / 2, hgt / 2),
            (frame.v(), vs, w / 2, hgt / 2),
        ] {
            for row in buf.chunks_exact(stride).take(height) {
                yuv.extend_from_slice(&row[..width]);
            }
        }
        ensure!(yuv.len() == w * hgt * 3 / 2, "bad plane sizes");
        Ok(Image {
            width: w,
            height: hgt,
            yuv,
            header: h,
        })
    }
}

pub fn split(mut h: Header, data: &[u8], serial: &mut u64) -> Result<Vec<Bytes>> {
    ensure!(
        !data.is_empty() && data.len() <= MAX_FRAME && h.parity <= 2,
        "invalid frame"
    );
    h.length = data.len() as u32;
    let mut result = Vec::new();
    for (idx, part) in data.chunks(CHUNK * GROUP).enumerate() {
        h.group = idx as u16;
        let width = if h.parity == 0 { CHUNK } else { h.fec_width() };
        let mut shards = part.chunks(width).map(|b| b.to_vec()).collect::<Vec<_>>();
        if h.parity > 0 {
            let n = shards.len();
            shards.resize(n + h.parity as usize, vec![]);
            for buf in &mut shards {
                buf.resize(width, 0)
            }
            ReedSolomon::new(n, h.parity as usize)?.encode(&mut shards)?;
        }
        for (j, body) in shards.iter().enumerate() {
            *serial = serial.wrapping_add(1);
            h.serial = *serial;
            h.shard = j as u8;
            let mut bytes = Vec::with_capacity(VIDEO_HEADER + body.len());
            h.write(&mut bytes);
            bytes.extend(body);
            result.push(Bytes::from(bytes));
        }
    }
    Ok(result)
}

struct Group {
    parts: Vec<Option<Vec<u8>>>,
    need: usize,
    ready: bool,
}
struct Frame {
    header: Header,
    first: u64,
    latest: u64,
    groups: BTreeMap<u16, Group>,
    done: usize,
}
impl Frame {
    fn push(&mut self, h: Header, payload: &[u8]) -> usize {
        if self.header.length != h.length
            || self.header.key != h.key
            || self.header.preview != h.preview
            || self.header.parity != h.parity
            || self.header.capture_ms != h.capture_ms
            || self.header.epoch != h.epoch
        {
            return 0;
        }
        let n = h.count();
        let g = self.groups.entry(h.group).or_insert_with(|| Group {
            parts: vec![None; n + h.parity as usize],
            need: n,
            ready: false,
        });
        if g.ready || g.parts[h.shard as usize].is_some() {
            return 0;
        }
        g.parts[h.shard as usize] = Some(payload.to_vec());
        g.need -= 1;
        if g.need != 0 {
            return 0;
        }
        let missing = g.parts[..n].iter().filter(|s| s.is_none()).count();
        if missing > 0 {
            let rs = ReedSolomon::new(n, h.parity as usize).expect("validated shard count");
            rs.reconstruct_data(&mut g.parts)
                .expect("equal padded lengths, sufficient unique shards");
        }
        g.parts.truncate(n);
        g.ready = true;
        self.done += 1;
        missing
    }
    fn complete(&self) -> bool {
        self.done == (self.header.length as usize).div_ceil(GROUP * CHUNK)
    }
    fn assemble(self) -> Vec<u8> {
        let mut data = Vec::with_capacity(self.header.length as usize);
        for group in self.groups.into_values() {
            for part in group.parts.into_iter().flatten() {
                data.extend(part)
            }
        }
        data.truncate(self.header.length as usize);
        data
    }
}
/// One queue per camera per epoch. Release complete frames immediately. Wait only for gaps.
#[derive(Default)]
pub struct Reorder {
    pending: BTreeMap<u64, Frame>,
    last: u64,
    pub need_key: bool,
    pub repaired: u64,
    pub skipped: u64,
}
impl Reorder {
    pub fn push(&mut self, h: Header, packet: &[u8], now: u64) {
        if h.frame <= self.last {
            return;
        }
        if self.pending.len() >= 4 && !self.pending.contains_key(&h.frame) {
            self.pending.pop_first();
            self.need_key = true;
            self.skipped += 1;
        }
        let entry = self.pending.entry(h.frame).or_insert_with(|| Frame {
            header: h,
            first: now,
            latest: now,
            groups: BTreeMap::new(),
            done: 0,
        });
        entry.latest = now;
        self.repaired += entry.push(h, &packet[VIDEO_HEADER..]) as u64;
    }
    pub fn next(&mut self, now: u64, wait_ms: u64) -> Option<(Header, Vec<u8>)> {
        loop {
            let (&id, f) = self.pending.first_key_value()?;
            let age = now.saturating_sub(f.first);
            let gap = id != self.last + 1 && !f.header.key;
            // With no newer frame, a short scheduling pause can look like
            // missing shards. Keep an in-order partial frame for up to 50 ms
            // of silence. A newer frame restores the normal gap timeout.
            let quiet = now.saturating_sub(f.latest);
            let wait = wait_ms.clamp(20, 50);
            let silence = if f.header.key || (!gap && self.pending.len() == 1) {
                50
            } else {
                wait
            };
            if age < 150 && ((!f.complete() && quiet < silence) || (gap && age < wait)) {
                return None;
            }
            let (_, f) = self.pending.pop_first()?;
            self.last = id;
            if gap || !f.complete() || age > 150 || (self.need_key && !f.header.key) {
                self.skipped += 1;
                self.need_key = true;
                continue;
            }
            if f.header.key {
                self.need_key = false
            }
            return Some((f.header, f.assemble()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn serial_is_assigned_in_wire_order() {
        let mut packet = split(
            Header {
                frame: 123,
                camera: 1,
                ..Default::default()
            },
            &[42; 100],
            &mut 0,
        )
        .unwrap()
        .remove(0);
        let mut h = Header::read(&packet).unwrap();
        packet = protocol::with_serial(packet, 99);
        h.serial = 99;
        assert_eq!(Header::read(&packet), Some(h));
        assert_eq!(&packet[VIDEO_HEADER..], &[42; 100]);
    }

    #[test]
    fn shortened_codes_recover_short_tail_without_mtu_padding() {
        for size in [1, 64, CHUNK + 1, CHUNK * GROUP - 13, CHUNK * GROUP + 73] {
            let data = vec![0xcd; size];
            let p = split(
                Header {
                    frame: 1,
                    key: true,
                    parity: 2,
                    ..Default::default()
                },
                &data,
                &mut 0,
            )
            .unwrap();
            if size < CHUNK {
                assert_eq!(p[0].len(), size + VIDEO_HEADER)
            }
            let mut q = Reorder::default();
            for b in p {
                let h = Header::read(&b).unwrap();
                if h.shard != 0 {
                    q.push(h, &b, 0)
                }
            }
            assert_eq!(q.next(5, 20).unwrap().1, data);
        }
    }
    #[test]
    fn recover_two_per_group() {
        let data = (0..CHUNK * 17 + 89)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let mut q = Reorder::default();
        for p in split(
            Header {
                frame: 2,
                key: true,
                parity: 2,
                ..Default::default()
            },
            &data,
            &mut 0,
        )
        .unwrap()
        .iter()
        .rev()
        {
            let h = Header::read(p).unwrap();
            if h.shard >= 2 {
                q.push(h, p, 0);
                q.push(h, p, 1)
            }
        }
        assert_eq!(q.next(5, 30).unwrap().1, data);
        assert_eq!(q.repaired, 6);
    }
    #[test]
    fn loss_requires_idr() {
        let mut q = Reorder::default();
        for i in 1..=3 {
            let p = split(
                Header {
                    frame: i,
                    key: i != 2,
                    ..Default::default()
                },
                &vec![7; 1500],
                &mut 0,
            )
            .unwrap();
            for b in p.iter().skip(usize::from(i == 1)) {
                q.push(Header::read(b).unwrap(), b, 2);
            }
        }
        assert!(q.next(20, 30).is_none());
        assert_eq!(q.next(54, 30).unwrap().0.frame, 3);
        assert_eq!(q.skipped, 2);
    }
    #[test]
    fn partial_delta_survives_a_short_pause_without_a_successor() {
        // cap3-808, frame 234. The last three of six shards arrived
        // together 37 ms after the third shard. No packet was lost.
        let data = vec![8; 4586];
        let h = Header {
            frame: 1,
            parity: 1,
            ..Default::default()
        };
        let pieces = split(h, &data, &mut 0).unwrap();
        let mut q = Reorder::default();
        for p in &pieces[..3] {
            q.push(Header::read(p).unwrap(), p, 0);
        }
        assert!(q.next(36, 29).is_none());
        assert!(!q.need_key);
        for p in &pieces[3..] {
            q.push(Header::read(p).unwrap(), p, 37);
        }
        assert_eq!(q.next(37, 29).unwrap().1, data);
        assert_eq!(q.skipped, 0);
    }

    #[test]
    fn a_late_delta_cannot_hold_a_successor_or_wait_forever() {
        for next in [false, true] {
            let mut q = Reorder::default();
            let h = Header {
                frame: 1,
                ..Default::default()
            };
            let p = split(h, &[0; 1500], &mut 0).unwrap();
            q.push(Header::read(&p[0]).unwrap(), &p[0], 0);
            if next {
                let b = split(
                    Header {
                        frame: 2,
                        key: true,
                        ..h
                    },
                    &[1; 10],
                    &mut 0,
                )
                .unwrap();
                q.push(Header::read(&b[0]).unwrap(), &b[0], 25);
                assert_eq!(q.next(29, 29).unwrap().0.frame, 2);
            } else {
                assert!(q.next(50, 29).is_none());
                assert!(q.need_key);
            }
            assert_eq!(q.skipped, 1);
        }
    }
    #[test]
    fn keyframe_can_span_multiple_reorder_windows() {
        let mut q = Reorder::default();
        let data = vec![3; CHUNK * 10];
        let pieces = split(
            Header {
                frame: 33,
                key: true,
                ..Default::default()
            },
            &data,
            &mut 0,
        )
        .unwrap();
        for (i, p) in pieces.iter().enumerate() {
            let now = i as u64 * 8;
            q.push(Header::read(p).unwrap(), p, now);
            if i != 9 {
                assert!(q.next(now, 20).is_none())
            }
        }
        assert_eq!(q.next(73, 20).unwrap().1, data);
    }
    #[test]
    fn real_roundtrip() {
        let mut enc = H264::new(500, 20).unwrap();
        let mut dec = Player::new().unwrap();
        let (key, data) = enc.compress(&YUVBuffer::new(320, 180), 100, false).unwrap();
        assert!(key);
        assert_eq!(dec.decode(Header::default(), &data).unwrap().width, 320);
    }
}
