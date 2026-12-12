//! A local UDP impairment proxy. One upstream socket per source preserves QUIC flows.
//! Both QUIC lanes share the same simulated uplink and queue.
use anyhow::{Result, ensure};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::Deserialize;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::mpsc,
    time::{Instant, sleep_until},
};
use tracing::info;

#[derive(Deserialize)]
struct Config {
    listen: SocketAddr,
    upstream: SocketAddr,
    seed: u64,
    stages: Vec<Stage>,
}
#[derive(Debug, Deserialize)]
struct Stage {
    at_ms: u64,
    up_kbps: u32,
    rtt_ms: u64,
    loss_percent: f64,
    #[serde(default)]
    jitter_ms: u64,
    #[serde(default)]
    blackout: bool,
    #[serde(default)]
    reorder: bool,
}
#[derive(Clone, Copy)]
struct Path {
    free: Instant,
    last: Instant,
}
impl Path {
    fn empty(now: Instant) -> Self {
        Self {
            free: now,
            last: now,
        }
    }
    fn schedule(
        &mut self,
        now: Instant,
        up: bool,
        len: usize,
        s: &Stage,
        rng: &mut StdRng,
    ) -> Option<Instant> {
        if s.blackout {
            return None;
        }
        let start = self.free.max(now);
        if start.duration_since(now) > Duration::from_millis(85) {
            return None;
        }
        let rate = if up { s.up_kbps } else { 50_000 };
        let us = ((len as u64 + 28) * 8000).div_ceil(rate as u64);
        self.free = start + Duration::from_micros(us);
        if rng.gen_bool(s.loss_percent / 100.) {
            return None;
        }
        let jitter = rng.gen_range(0..=s.jitter_ms * 2);
        let delay = (s.rtt_ms * 500 + jitter * 1000).saturating_sub(s.jitter_ms * 1000);
        let at = self.free + Duration::from_micros(delay);
        self.last = if s.reorder { at } else { at.max(self.last) };
        Some(self.last)
    }
}
type Pending = Reverse<(Instant, u64, bool, SocketAddr, Vec<u8>)>;
#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_ansi(false).init();
    let filename = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "configs/netem.toml".to_owned());
    let cfg: Config = toml::from_str(&std::fs::read_to_string(filename)?)?;
    ensure!(
        cfg.listen.ip().is_loopback() && cfg.listen != cfg.upstream,
        "use distinct local addresses"
    );
    ensure!(
        cfg.stages.first().is_some_and(|s| s.at_ms == 0)
            && cfg.stages.windows(2).all(|w| w[0].at_ms < w[1].at_ms),
        "stages must start at zero and increase"
    );
    for s in &cfg.stages {
        ensure!(
            s.up_kbps > 0
                && (0.0..=100.0).contains(&s.loss_percent)
                && s.rtt_ms <= 5000
                && s.jitter_ms <= 1000,
            "invalid stage"
        );
    }
    let front = UdpSocket::bind(cfg.listen).await?;
    let mut map: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut rng = StdRng::seed_from_u64(cfg.seed);
    let (send, mut returns) = mpsc::channel(1024);
    let mut queue = BinaryHeap::<Pending>::new();
    let mut clocks = [Path::empty(Instant::now()); 2];
    let (mut start, mut stage, mut sequence, mut discarded) = (None, 0, 0, 0);
    let mut buf = [0; 65536];
    info!(listen=%cfg.listen,upstream=%cfg.upstream,"proxy ready");
    loop {
        let due = queue
            .peek()
            .map(|x| x.0.0)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        let received = tokio::select! {
            biased;
            _=sleep_until(due)=>None,
            Ok((n,src))=front.recv_from(&mut buf)=>Some((true,src,buf[..n].to_vec())),
            Some((src,raw))=returns.recv()=>Some((false,src,raw)),
        };
        let now = Instant::now();
        if start.is_none() && received.is_none() {
            continue;
        }
        let elapsed = (now - *start.get_or_insert(now)).as_millis() as u64;
        let next = cfg.stages.partition_point(|s| s.at_ms <= elapsed) - 1;
        if next != stage || sequence == 0 {
            info!(elapsed,stage=?cfg.stages[next],discarded,"path profile");
            stage = next;
            if cfg.stages[next].blackout {
                queue.clear();
                clocks = [Path::empty(now); 2];
            }
        }
        if let Some((up, src, body)) = received {
            if up && !map.contains_key(&src) {
                if map.len() >= 128 {
                    continue;
                }
                let bind = if cfg.upstream.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                };
                let socket = Arc::new(UdpSocket::bind(bind).await?);
                socket.connect(cfg.upstream).await?;
                map.insert(src, socket.clone());
                let output = send.clone();
                tokio::spawn(async move {
                    let mut data = [0; 65536];
                    loop {
                        match socket.recv(&mut data).await {
                            Ok(n) => {
                                if output.send((src, data[..n].to_vec())).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                        }
                    }
                });
            }
            sequence += 1;
            if let Some(at) =
                clocks[usize::from(up)].schedule(now, up, body.len(), &cfg.stages[stage], &mut rng)
            {
                queue.push(Reverse((at, sequence, up, src, body)));
            } else {
                discarded += 1
            }
        }
        while queue.peek().is_some_and(|p| p.0.0 <= now) {
            let Reverse((_, _, up, src, body)) = queue.pop().unwrap();
            if up {
                let _ = map[&src].send(&body).await;
            } else {
                let _ = front.send_to(&body, src).await;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_rate_and_delay() {
        let mut rng = StdRng::seed_from_u64(0);
        let now = Instant::now();
        let mut path = Path::empty(now);
        let mut s = Stage {
            at_ms: 0,
            up_kbps: 1000,
            rtt_ms: 50,
            loss_percent: 0.,
            jitter_ms: 0,
            blackout: false,
            reorder: false,
        };
        for i in 1..4 {
            let at = path.schedule(now, true, 972, &s, &mut rng).unwrap();
            assert_eq!((at - now).as_millis(), 25 + 8 * i);
        }
        s.blackout = true;
        assert!(path.schedule(now, true, 100, &s, &mut rng).is_none());
    }
}
