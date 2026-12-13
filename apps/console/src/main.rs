mod desktop;
mod feedback;
mod link;
use anyhow::{Context, Result};
use media::Image;
use protocol::*;
use std::{
    collections::VecDeque,
    io::{BufWriter, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::info;

#[derive(Default, Clone, Copy)]
struct Shown {
    preview: bool,
    id: u64,
    at: u64,
    capture: u64,
}
#[derive(Clone, Copy)]
enum Action {
    Acquire,
    Release,
    Stop,
    Reset,
}
struct Board {
    start: Instant,
    epoch: u64,
    status: Telemetry,
    rx: u64,
    lease: u64,
    pending: [Option<Image>; 4],
    shown: [Shown; 4],
    view: usize,
    input: Input,
    actions: VecDeque<Action>,
    busy_until: u64,
    stop: bool,
    offset: Option<i64>,
    rtt: u16,
    rate: u32,
    loss: u16,
    frames: [u64; 4],
    repaired: u64,
    dropped: u64,
    latencies: VecDeque<u32>,
    first_main: Option<u64>,
    main_count: u64,
}
impl Board {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            epoch: 0,
            status: Telemetry::default(),
            rx: 0,
            lease: 0,
            pending: Default::default(),
            shown: Default::default(),
            view: 0,
            input: Input::default(),
            actions: VecDeque::new(),
            busy_until: 0,
            stop: false,
            offset: None,
            rtt: 0,
            rate: 0,
            loss: 0,
            repaired: 0,
            dropped: 0,
            frames: [0; 4],
            latencies: VecDeque::new(),
            first_main: None,
            main_count: 0,
        }
    }
    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    fn live(&self) -> bool {
        self.epoch != 0 && self.rx > 0 && self.now().saturating_sub(self.rx) < 350
    }
    fn change(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.lease = 0;
        self.rx = 0;
        self.offset = None;
        self.status = Default::default();
        self.pending = Default::default();
        self.shown = Default::default();
        self.actions.clear();
        self.stop = false;
        self.input = Input::default();
        self.view = 0;
    }
    fn request(&mut self, action: Action) {
        if matches!(action, Action::Stop) {
            self.stop = true;
            self.actions.clear();
        }
        if self.actions.len() < 8 {
            self.actions.push_back(action)
        }
    }
    fn age(&self, cap: u64) -> u32 {
        self.offset.map_or(0, |offset| {
            (self.now() as i64 + offset - cap as i64).clamp(0, 60000) as u32
        })
    }
    fn presented(&mut self, headers: [Option<Header>; 4]) {
        let now = self.now();
        for (i, h) in headers.into_iter().enumerate() {
            if let Some(h) = h.filter(|h| h.epoch == self.epoch) {
                self.shown[i] = Shown {
                    preview: h.preview,
                    id: h.frame,
                    at: now,
                    capture: h.capture_ms,
                };
                transport::lab::event("presented", h, 0, 0);
                self.frames[i] += 1;
                if i == usize::from(self.status.reverse) {
                    self.first_main.get_or_insert(now);
                    self.main_count += 1;
                    if self.offset.is_some() {
                        self.latencies.push_back(self.age(h.capture_ms));
                        if self.latencies.len() > 18_000 {
                            self.latencies.pop_front();
                        }
                    }
                }
            }
        }
    }
    fn p95(&self) -> u32 {
        let mut l: Vec<_> = self.latencies.iter().copied().collect();
        if l.is_empty() {
            return 0;
        }
        l.sort_unstable();
        l[(l.len() * 95).div_ceil(100) - 1]
    }
    fn fps(&self) -> f64 {
        self.main_count.saturating_sub(1) as f64 * 1000.
            / self
                .now()
                .saturating_sub(self.first_main.unwrap_or(0))
                .max(1) as f64
    }
}
type Shared = Arc<Mutex<Board>>;
#[derive(Default)]
struct Options {
    headless: bool,
    demo: bool,
    seconds: u64,
    freeze: Option<u64>,
    stop: Option<u64>,
    reset: Option<u64>,
    release: Option<u64>,
    capture: Option<String>,
}
impl Options {
    fn read() -> Result<Self> {
        let mut opt = Self::default();
        let mut it = std::env::args().skip(2);
        while let Some(k) = it.next() {
            let mut next = || it.next().context("missing argument");
            match k.as_str() {
                "--headless" => opt.headless = true,
                "--demo" => opt.demo = true,
                "--seconds" => opt.seconds = next()?.parse()?,
                "--freeze-after" => opt.freeze = Some(next()?.parse()?),
                "--stop-after" => opt.stop = Some(next()?.parse()?),
                "--reset-after" => opt.reset = Some(next()?.parse()?),
                "--release-after" => opt.release = Some(next()?.parse()?),
                "--screenshot" => opt.capture = Some(next()?),
                _ => anyhow::bail!("unknown option {k}"),
            }
        }
        Ok(opt)
    }
}
#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let cfg = transport::init("configs/console.toml")?;
    let options = Options::read()?;
    let state = Arc::new(Mutex::new(Board::new()));
    let mut trace = transport::lab::trace(
        state.lock().unwrap().start,
        "us,epoch,camera,frame,capture_ms,height,key,repaired,skipped,rtt_ms",
    )?
    .map(BufWriter::new);
    let data = state.clone();
    transport::metrics(cfg.metrics,move||{
        let b=data.lock().unwrap();
        format!("rd_rx_kbps {}\nrd_rtt_ms {}\nrd_loss_permille {}\nrd_shown_total {}\nrd_repaired_shards_total {}\nrd_skipped_frames_total {}\nrd_present_p95_ms {}\nrd_live {}\n",
            b.rate,b.rtt,b.loss,b.frames.iter().sum::<u64>(),b.repaired,b.dropped,b.p95(),u8::from(b.live()))
    }).await?;
    let network = tokio::spawn(link::run(cfg.clone(), state.clone()));
    let mut ui = if options.headless {
        None
    } else {
        Some(desktop::Dashboard::new(&cfg)?)
    };
    let creator = ui.as_ref().map(|u| u.canvas.texture_creator());
    let mut cache = creator.as_ref().map(desktop::Cache::new);
    let mut acquired = false;
    let (mut frozen, mut stopped, mut reset, mut released, mut shot) =
        (false, false, false, false, false);
    let mut next_log = 1000;
    loop {
        let frame_start = Instant::now();
        let mut b = state.lock().unwrap();
        let now = b.now();
        if options.seconds > 0 && now >= options.seconds * 1000 {
            break;
        }
        if let Some(ui) = ui.as_mut()
            && !ui.poll(&mut b, options.demo)
        {
            break;
        }
        if options.demo {
            // Opt-in automation for the simulated test car. Never acquire twice.
            if !acquired
                && b.live()
                && !b.shown[0].preview
                && b.shown[0].id != 0
                && b.age(b.shown[0].capture) < 180
                && b.frames[0] >= 3
                && b.status.tier >= 2
                && b.status.mode != Mode::Emergency
                && now > 650
            {
                b.input = Input {
                    enabled: true,
                    throttle: 780,
                    ..Default::default()
                };
                b.request(Action::Acquire);
                acquired = true;
                info!("scripted acquire");
            }
            if !stopped && options.stop.is_some_and(|s| now >= s * 1000) {
                b.request(Action::Stop);
                stopped = true
            }
            if !released && options.release.is_some_and(|s| now >= s * 1000) {
                b.request(Action::Release);
                released = true
            }
            if !reset && options.reset.is_some_and(|s| now >= s * 1000) {
                b.request(Action::Reset);
                reset = true
            }
        }
        if !frozen && options.freeze.is_some_and(|v| now >= v * 1000) {
            frozen = true;
            info!("freeze display")
        }
        if now >= next_log {
            info!(ms=now,live=b.live(),mode=?b.status.mode,speed_cms=b.status.speed_cms,tier=b.status.tier,
                rtt_ms=b.rtt,rx_kbps=b.rate,loss_permille=b.loss,frames=?b.frames,repair=b.repaired,drop=b.dropped,p95=b.p95(),"sample");
            next_log = now + 1000;
        }
        let pics = if frozen {
            Default::default()
        } else {
            std::mem::take(&mut b.pending)
        };
        let headers = std::array::from_fn(|i| pics[i].as_ref().map(|pic| pic.header));
        let heights = pics
            .each_ref()
            .map(|p| p.as_ref().map_or(0, |pic| pic.height));
        let hud = desktop::Hud::from_board(&b, &headers);
        drop(b);
        if let Some(ui) = ui.as_mut() {
            let capture = options
                .capture
                .as_deref()
                .filter(|_| !shot && now > 1800 && hud.live);
            ui.present(cache.as_mut().unwrap(), &hud, pics, capture)?;
            shot |= capture.is_some();
        }
        if !frozen && hud.live {
            let mut board = state.lock().unwrap();
            board.presented(headers);
            if let Some(out) = &mut trace {
                let us = board.start.elapsed().as_micros();
                let (epoch, repaired, skipped, rtt) =
                    (board.epoch, board.repaired, board.dropped, board.rtt);
                drop(board);
                for h in headers.into_iter().flatten().filter(|h| h.epoch == epoch) {
                    writeln!(
                        out,
                        "{us},{epoch},{},{},{},{},{},{repaired},{skipped},{rtt}",
                        h.camera,
                        h.frame,
                        h.capture_ms,
                        heights[h.camera as usize],
                        u8::from(h.key)
                    )?;
                }
            }
        }
        if network.is_finished() {
            anyhow::bail!("network task ended")
        }
        std::thread::sleep(
            Duration::from_millis(if options.headless { 4 } else { 16 })
                .saturating_sub(frame_start.elapsed()),
        );
    }
    if let Some(out) = &mut trace {
        out.flush()?;
    }
    let mut b = state.lock().unwrap();
    b.input.enabled = false;
    b.request(Action::Release);
    println!(
        "SUMMARY frames={:?} main_fps={:.2} p95_ms={} samples={} repaired={} dropped={} mode={:?} speed_cms={}",
        b.frames,
        b.fps(),
        b.p95(),
        b.latencies.len(),
        b.repaired,
        b.dropped,
        b.status.mode,
        b.status.speed_cms
    );
    drop(b);
    std::thread::sleep(Duration::from_millis(70));
    network.abort();
    Ok(())
}
