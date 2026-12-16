//! A local UDP impairment proxy. One upstream socket per source preserves QUIC flows.
//! Both QUIC lanes share the same simulated uplink and queue.
use anyhow::{Result, ensure};
mod model;
use model::{Path, Stage};
use serde::Deserialize;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    fs::File,
    io::Write,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    net::UdpSocket,
    sync::mpsc,
    time::{Instant, sleep_until},
};
use tracing::info;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddr,
    upstream: SocketAddr,
    seed: u64,
    origin_us: Option<u64>,
    stages: Vec<Stage>,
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
        s.validate()?;
    }
    let mut trace = std::env::var_os("RD_LAB_TRACE")
        .map(File::create_new)
        .transpose()?;
    if let Some(out) = &mut trace {
        writeln!(
            out,
            "origin_us,begin_ms,end_ms,stage_ms,direction,rx,rx_bytes,tx,tx_bytes,overflow,loss,blocked,flushed,held,copies,errors,peak_queue_us,pending,late_us,retries,retry_bytes,grant_wait_us"
        )?;
    }
    let front = UdpSocket::bind(cfg.listen).await?;
    let mut map: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let (send, mut returns) = mpsc::channel(1024);
    let mut queue = BinaryHeap::<Pending>::new();
    let mut paths = [false, true].map(|up| Path::new(up, cfg.seed, Instant::now()));
    let mut pending = [0usize; 2];
    let (mut start, mut origin_us, mut stage, mut sequence) = (None, 0, 0, 0u64);
    let (mut begin, mut boundary) = (0, 1000u64);
    // The runner sets one origin for both proxies before spawning them.
    // Convert it once, then depend only on the local monotonic clock.
    if let Some(origin) = cfg.origin_us {
        let now = Instant::now();
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_micros() as u64;
        ensure!(
            origin <= wall && wall - origin < 5_000_000,
            "stale lab origin"
        );
        start = Some(now - Duration::from_micros(wall - origin));
        origin_us = u128::from(origin);
        if let Some(next) = cfg.stages.get(1) {
            boundary = boundary.min(next.at_ms);
        }
    }
    let mut buf = [0; 65536];
    info!(listen=%cfg.listen,upstream=%cfg.upstream,seed=cfg.seed,"proxy ready");
    loop {
        let mut due = queue
            .peek()
            .map(|x| x.0.0)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        if let Some(zero) = start {
            due = due.min(zero + Duration::from_millis(boundary));
        }
        let received = tokio::select! {
            biased;
            _=sleep_until(due)=>None,
            Ok((n,src))=front.recv_from(&mut buf)=>Some((true,src,buf[..n].to_vec())),
            Some((src,raw))=returns.recv()=>Some((false,src,raw)),
        };
        let now = Instant::now();
        if start.is_none() {
            if received.is_none() {
                continue;
            }
            origin_us = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_micros();
            start = Some(now);
            if let Some(next) = cfg.stages.get(1) {
                boundary = boundary.min(next.at_ms);
            }
            info!(elapsed=0,stage=?cfg.stages[0],"path profile");
        }
        let elapsed = now.duration_since(start.unwrap());
        // Account even for silent periods. Switch before draining due packets.
        while elapsed >= Duration::from_millis(boundary) {
            let late = elapsed.as_micros() - boundary as u128 * 1000;
            for (i, path) in paths.iter_mut().enumerate() {
                let s = std::mem::take(&mut path.stats);
                if let Some(out) = &mut trace {
                    let direction = ["down", "up"][i];
                    writeln!(
                        out,
                        "{origin_us},{begin},{boundary},{},{direction},{},{},{},{},{},{},{},{},{},{},{},{},{},{late},{},{},{}",
                        cfg.stages[stage].at_ms,
                        s.rx,
                        s.rx_bytes,
                        s.tx,
                        s.tx_bytes,
                        s.overflow,
                        s.loss,
                        s.blocked,
                        s.flushed,
                        s.held,
                        s.copies,
                        s.errors,
                        s.peak_queue_us,
                        pending[i],
                        s.retries,
                        s.retry_bytes,
                        s.grant_wait_us
                    )?;
                }
            }
            if cfg
                .stages
                .get(stage + 1)
                .is_some_and(|s| s.at_ms == boundary)
            {
                stage += 1;
                let next = &cfg.stages[stage];
                info!(elapsed=elapsed.as_millis() as u64,stage=?next,"path profile");
                for (i, path) in paths.iter_mut().enumerate() {
                    path.change(next, now);
                    if next.blocked(i == 1) {
                        path.stats.flushed += std::mem::take(&mut pending[i]) as u64;
                    }
                }
                queue.retain(|packet| !next.blocked(packet.0.2));
            }
            begin = boundary;
            boundary = (begin / 1000 + 1) * 1000;
            if let Some(next) = cfg.stages.get(stage + 1) {
                boundary = boundary.min(next.at_ms);
            }
        }
        if let Some((up, src, body)) = received {
            if up && !map.contains_key(&src) {
                ensure!(map.len() < 128, "proxy flow limit exceeded");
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
            let i = usize::from(up);
            if let Some((at, copy)) = paths[i].schedule_route(
                now,
                body.len() as u64 + 28,
                start.unwrap(),
                if cfg.origin_us.is_some() {
                    &cfg.stages[stage..]
                } else {
                    &cfg.stages[stage..=stage]
                },
            ) {
                ensure!(queue.len() + 2 <= 16384, "proxy in-flight limit exceeded");
                if copy {
                    sequence += 1;
                    queue.push(Reverse((
                        at + Duration::from_millis(1),
                        sequence,
                        up,
                        src,
                        body.clone(),
                    )));
                    pending[i] += 1;
                }
                sequence += 1;
                queue.push(Reverse((at, sequence, up, src, body)));
                pending[i] += 1;
            }
        }
        while queue.peek().is_some_and(|p| p.0.0 <= now) {
            let Reverse((_, _, up, src, body)) = queue.pop().unwrap();
            let i = usize::from(up);
            pending[i] -= 1;
            let result = if up {
                map[&src].send(&body).await
            } else {
                front.send_to(&body, src).await
            };
            let stats = &mut paths[i].stats;
            if let Ok(n) = result {
                stats.tx += 1;
                stats.tx_bytes += n as u64 + 28;
            } else {
                stats.errors += 1;
            }
        }
    }
}
