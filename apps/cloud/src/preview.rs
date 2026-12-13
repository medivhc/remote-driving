//! Optional, monitor-only transcoding on a bounded worker outside the room lock.
use bytes::Bytes;
use media::{H264, Image, Player, Reorder, VideoEncoder, YUVBuffer};
use protocol::{CHUNK, Header};
use quinn::Connection;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    time::Instant,
};

pub struct Worker {
    queue: SyncSender<(Header, Bytes)>,
    alive: Arc<AtomicBool>,
    pub camera: u8,
    pub epoch: u64,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}
impl Worker {
    pub fn start(conn: Connection, h: Header) -> std::io::Result<Self> {
        let (tx, rx) = sync_channel::<(Header, Bytes)>(128);
        let alive = Arc::new(AtomicBool::new(true));
        let running = alive.clone();
        std::thread::Builder::new()
            .name("observer-preview".into())
            .spawn(move || {
                let (Ok(mut player), Ok(mut enc)) = (Player::new(), H264::new(140, 5)) else {
                    tracing::warn!("preview codec initialization failed");
                    return;
                };
                let mut frames = Reorder::default();
                frames.need_key = true;
                let start = Instant::now();
                let mut next = 0;
                let mut serial = h.serial.saturating_sub(1);
                for (header, packet) in rx {
                    if !running.load(Ordering::Acquire) {
                        return;
                    }
                    let now = start.elapsed().as_millis() as u64;
                    frames.push(header, &packet, now);
                    while let Some((source, data)) = frames.next(now, 30) {
                        let Ok(img) = player.decode(source, &data) else {
                            frames.need_key = true;
                            continue;
                        };
                        if source.capture_ms < next {
                            continue;
                        }
                        next = source.capture_ms.saturating_add(200);
                        let small = thumbnail(img);
                        let Ok((true, bytes)) = enc.compress(&small, source.capture_ms, true)
                        else {
                            continue;
                        };
                        let key = Header {
                            preview: true,
                            key: true,
                            parity: 1,
                            ..source
                        };
                        let Ok(parts) = media::split(key, &bytes, &mut serial) else {
                            continue;
                        };
                        let cost: usize = parts.iter().map(Bytes::len).sum();
                        if cost > 8 * CHUNK || cost > conn.datagram_send_buffer_space() {
                            continue;
                        }
                        for part in parts {
                            if !running.load(Ordering::Acquire) || conn.send_datagram(part).is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            })?;
        Ok(Self {
            queue: tx,
            alive,
            camera: h.camera,
            epoch: h.epoch,
        })
    }
    pub fn push(&self, h: Header, b: Bytes) {
        if h.camera == self.camera && h.epoch == self.epoch {
            let _ = self.queue.try_send((h, b));
        }
    }
}
fn thumbnail(img: Image) -> YUVBuffer {
    let (w, h) = (256, 144);
    let mut out = Vec::with_capacity(w * h * 3 / 2);
    let mut offset = 0;
    for scale in [1, 2, 2] {
        let (width, height) = (img.width / scale, img.height / scale);
        for y in 0..h / scale {
            let start = offset + y * height / (h / scale) * width;
            for x in 0..w / scale {
                out.push(img.yuv[start + x * width / (w / scale)]);
            }
        }
        offset += width * height;
    }
    YUVBuffer::from_vec(out, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_is_an_independent_decodable_256x144_frame() {
        let mut data = vec![95; 854 * 480];
        data.extend(vec![128; 854 * 480 / 2]);
        let image = thumbnail(Image {
            header: Header::default(),
            width: 854,
            height: 480,
            yuv: data,
        });
        let mut enc = H264::new(140, 5).unwrap();
        let (key, raw) = enc.compress(&image, 50, true).unwrap();
        assert!(key);
        let decoded = Player::new()
            .unwrap()
            .decode(Header::default(), &raw)
            .unwrap();
        assert_eq!((decoded.width, decoded.height), (256, 144));
    }
}
