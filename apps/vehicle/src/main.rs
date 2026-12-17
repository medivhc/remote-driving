mod lab;
mod pacing;
mod recovery;
use anyhow::{Result, bail};
use media::{CameraSource, H264, VideoEncoder};
use network::{Controller, Plan, Profile, Protection};
use pacing::{Lane as VideoLane, Pacer, Pending};
use protocol::*;
use quinn::Connection;
use safety::Guard;
use simulator::{Car, VehicleAdapter};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tracing::{info, warn};
use transport::{Config, Link, lab::event};

struct State {
    origin: Instant,
    car: Car,
    replay: bool,
    protection: Protection,
    guard: Guard,
    plan: Plan,
    recovery: recovery::Recovery,
    epoch: u64,
    video: Option<Connection>,
    keys: u8,
    accepted: u64,
    echo_age: u64,
    tx_bytes: u64,
    frames: u64,
}
impl State {
    fn active_plan(&self, now: u64) -> Plan {
        self.recovery.plan(now, self.plan)
    }
    fn now(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }
}
type Shared = Arc<Mutex<State>>;

fn physics(state: Shared, mut trace: Option<std::sync::mpsc::SyncSender<lab::Sample>>) {
    let mut last = Instant::now();
    let mut previous = Mode::Monitor;
    loop {
        let start = Instant::now();
        let dt = (start - last).as_secs_f32().min(0.05);
        last = start;
        {
            let mut s = state.lock().unwrap();
            let locked = Instant::now();
            let now = s.now();
            let (tier, car) = (s.active_plan(now).tier, s.car);
            let input = s.guard.step(now, tier, car.clearance(), car.reverse);
            let limit = s.guard.limit;
            s.car.advance(input, limit, dt);
            let mode = s.guard.mode;
            let sample = trace
                .as_ref()
                .map(|_| lab::Sample::snapshot(&s, now, start, locked));
            let age = s.guard.age(now);
            let command_age_ms = s.guard.command_age(now);
            let flags = s.guard.stop_flags;
            let v = s.car.speed;
            drop(s);
            if let (Some(writer), Some(row)) = (&trace, sample)
                && writer.try_send(row).is_err()
            {
                trace = None;
                tracing::error!("lab trace interrupted");
            }
            if mode != previous {
                info!(
                    ?mode,
                    ms = now,
                    view_ms = age,
                    command_age_ms,
                    speed_mps = v,
                    flags,
                    "safety transition"
                );
                previous = mode;
            }
        }
        thread::sleep(Duration::from_millis(10).saturating_sub(start.elapsed()));
    }
}
#[derive(Default)]
struct Track {
    enc: Option<H264>,
    profile: Profile,
    seq: u64,
    next_us: u64,
    last_key: u64,
    requested: bool,
    broken: bool,
    pending: Option<Pending>,
    estimate: usize,
}
impl Track {
    fn invalidate(&mut self) {
        self.pending = None;
        self.broken = true;
    }
}

fn video(state: Shared) -> Result<()> {
    let (replay, protection) = {
        let s = state.lock().unwrap();
        (s.replay, s.protection)
    };
    let fast_key = transport::enabled("RD_FAST_KEY");
    let mobile = transport::enabled("RD_MOBILE_CC");
    let mut tracks: [Track; 4] = Default::default();
    let mut last_refresh = 0;
    let mut serial = 0;
    let mut epoch = 0;
    let mut pacer = Pacer::default();
    let paced = transport::enabled("RD_PACING");
    let smooth_idr = paced && transport::enabled("RD_IDR_PACING");
    let protect_idr = transport::enabled("RD_IDR_FEC");
    let interleave = transport::enabled("RD_INTERLEAVE");
    let shed = transport::enabled("RD_AUX_SHED");
    loop {
        let (current, conn, plan, car, origin, keys, refresh) = {
            let mut s = state.lock().unwrap();
            let now = s.now();
            let progress = s.guard.progress_age(now);
            let age = s.guard.age(now);
            let refresh = mobile
                && matches!(s.guard.mode, Mode::Driving | Mode::Limited)
                && s.plan.tier >= 2
                && s.recovery.start(now, progress, age);
            (
                s.epoch,
                s.video.clone(),
                s.active_plan(now),
                s.car,
                s.origin,
                std::mem::take(&mut s.keys),
                refresh,
            )
        };
        let Some(conn) = conn else {
            thread::sleep(Duration::from_millis(15));
            continue;
        };
        if current != epoch {
            tracks = Default::default();
            last_refresh = 0;
            serial = 0;
            epoch = current;
            pacer.reset();
        }
        let main = usize::from(car.reverse);
        if refresh {
            // Finish a pending frame normally, then force the next capture.
            tracks[main].next_us = 0;
            tracks[main].broken = true;
            info!(camera = main, "compact recovery requested");
        }
        let kbps = plan.budget.saturating_sub(100).max(100);
        let mut lane = VideoLane {
            state: &state,
            conn: &conn,
            origin,
            main,
            kbps,
            paced,
            smooth_idr,
            serial: &mut serial,
            last_refresh: &mut last_refresh,
        };
        pacer.pump(&mut tracks, &mut lane);
        let backlog = 65536usize.saturating_sub(conn.datagram_send_buffer_space());
        let queue_us = Pacer::delay_us(backlog, kbps);
        let primary_us = tracks[main]
            .pending
            .as_ref()
            .map_or(0, |p| Pacer::delay_us(p.left, p.rate(kbps, smooth_idr)));
        let allowed = if shed {
            pacer.auxiliaries(origin.elapsed().as_micros() as u64, queue_us, primary_us)
        } else {
            3
        };
        for (rank, i) in [main, 1 - main, 2, 3].into_iter().enumerate() {
            pacer.pump(&mut tracks, &mut lane);
            let queued = tracks
                .iter()
                .filter_map(|t| t.pending.as_ref())
                .map(|p| p.left)
                .sum::<usize>();
            let t = &mut tracks[i];
            t.requested |= keys & (1 << i) != 0;
            let p = if i == main { plan.main } else { plan.aux };
            if t.pending.is_some() || rank > allowed {
                continue;
            }
            if p.fps == 0 {
                t.enc = None;
                continue;
            }
            let time_us = origin.elapsed().as_micros() as u64;
            if t.next_us > time_us {
                continue;
            }
            let period = 1_000_000 / p.fps as u64;
            t.next_us = if t.next_us + period <= time_us {
                time_us + period
            } else {
                t.next_us + period
            };
            let expected = Pacer::delay_us(t.estimate + if rank == 0 { 0 } else { queued }, kbps);
            if queue_us + expected > if rank == 0 { 100_000 } else { 55_000 }
                || conn.datagram_send_buffer_space() < 8192
            {
                event(
                    "pre_skip",
                    Header {
                        epoch,
                        camera: i as u8,
                        capture_ms: time_us / 1000,
                        ..Default::default()
                    },
                    queued,
                    queue_us,
                );
                t.estimate /= 2;
                continue;
            }
            let ms = time_us / 1000;
            // Large IDRs from four cameras can exhaust a 6 Mbps path in one burst.
            // Give the main view first use of the queue. Delay auxiliary IDRs
            // while continuing to send their deltas, up to the one-second GOP.
            let elapsed = ms.saturating_sub(t.last_key);
            let available = i == main || ms.saturating_sub(*lane.last_refresh) >= 100;
            if t.profile != p || t.enc.is_none() {
                if !available {
                    continue;
                }
                t.enc = Some(H264::new(p.kbps, p.fps)?);
                t.profile = p;
            }
            let interval = if fast_key && i == main { 100 } else { 240 };
            let force = t.broken
                || (available
                    && ((t.requested && elapsed >= interval) || (i != main && elapsed >= 840)))
                || elapsed + period / 1000 > 1000;
            let scene = if replay { lab::motion(ms) } else { car };
            let image = scene.capture(i as u8, p.width, p.height);
            let (key, raw) = t.enc.as_mut().unwrap().compress(&image, ms, force)?;
            if raw.is_empty() {
                continue;
            }
            t.seq += 1;
            let h = Header {
                epoch,
                frame: t.seq,
                capture_ms: ms,
                camera: i as u8,
                key,
                parity: if i == main {
                    protection.frame_parity(&plan, key, protect_idr)
                } else {
                    0
                },
                ..Default::default()
            };
            event("encoded", h, raw.len(), time_us);
            let packets = media::split(h, &raw, &mut 0)?;
            let pending = Pending::new(h, packets, interleave);
            let limit = conn.max_datagram_size().unwrap_or(0);
            if (!key && t.broken)
                || pending.packets.iter().any(|p| p.len() > limit)
                || origin.elapsed().as_millis() as u64 > ms + 100
            {
                event("skip_admission", h, pending.bytes, 0);
                t.invalidate();
                continue;
            }
            if key {
                // Reserve a refresh slot on enqueue. The stream's last successful
                // key frame moves only when the final fragment is accepted.
                *lane.last_refresh = ms;
                t.broken = false;
                t.requested = false;
            } else {
                t.estimate = (t.estimate * 3 + pending.bytes) / 4;
            }
            t.pending = Some(pending);
        }
        pacer.pump(&mut tracks, &mut lane);
        thread::sleep(Duration::from_millis(1));
    }
}
async fn session(mut link: Link, state: &Shared, bandwidth: u32) -> Result<()> {
    let mut timer = transport::interval(TICK_MS);
    let mut ctrl = Controller::new(bandwidth).with_mobile(transport::enabled("RD_MOBILE_CC"));
    let (mut epoch, mut lease) = (0, 0);
    let mut prior = link.video.stats();
    let mut loss = transport::loss::LossWindow::default();
    let two_hops = transport::enabled("RD_HOP_CC");
    let mut last_report = 0;
    let mut last_sequence = 0;
    loop {
        tokio::select! {
            _=link.video.closed()=>bail!("video closed"),
            _=link.control.closed()=>bail!("control closed"),
            msg=link.recv.recv()=>{
                let Some(e)=msg else{bail!("events ended")};
                let mut s=state.lock().unwrap();
                let now=s.now();
                match e{
                    Event::Ready(sid)=>{
                        epoch=sid;s.epoch=sid;s.plan=ctrl.protected(s.protection);s.video=Some(link.video.clone());s.keys=15;
                        info!(epoch,"vehicle online");
                    }
                    Event::Grant(sid,l) if sid==epoch=>{
                        if !s.replay && s.guard.grant(l,now){lease=l;last_sequence=0;info!("lease granted");}
                        else{link.send.try_send(Event::Revoked(l))?}
                    }
                    Event::Revoked(l) if l==lease=>{s.guard.stop(false);lease=0}
                    Event::Stop(sid) if sid==epoch=>{s.guard.stop(true);link.send.try_send(Event::Stopped(epoch))?;}
                    Event::Reset(sid) if sid==epoch=>{let speed=s.car.speed;s.guard.reset(speed);}
                    Event::Key(sid,mask) if sid==epoch=>s.keys|=mask,
                    _=>{}
                }
            }
            b=link.control.read_datagram()=>{
                let Ok(p)=decode::<Packet>(&b?) else{continue};
                if epoch==0||p.epoch!=epoch{continue}
                let mut s=state.lock().unwrap();
                let now=s.now();
                match p.data{
                    Data::Input(c)=>{
                        let car=s.car;
                        if s.guard.command(c,now,car.speed,car.reverse){
                            last_sequence=c.seq;
                            s.accepted+=1;
                            s.echo_age=now-c.echo_ms;
                            drop(s);
                            event("accepted",Header{epoch,frame:c.frame,camera:c.camera,..Default::default()},0,c.seq);
                        }
                    }
                    Data::Stop=>{s.guard.stop(true);drop(s);transport::send(&link.control,epoch,Data::Stopped)?;}
                    Data::Ping(ts)=>{drop(s);transport::send(&link.control,epoch,Data::Pong(ts,now))?;}
                    Data::Report(r) if now>=last_report+130=>{
                        let protection=s.protection;
                        drop(s);
                        let stats=link.video.stats();
                        let path=stats.path;
                        let sent=path.sent_packets.saturating_sub(prior.path.sent_packets);
                        let lost=path.lost_packets.saturating_sub(prior.path.lost_packets);
                        let tx=stats.udp_tx.bytes.saturating_sub(prior.udp_tx.bytes)*8/(now-last_report);
                        let up=Hop{
                            rtt_ms:path.rtt.as_millis().min(65535) as u16,
                            queue_ms:path.rtt.saturating_sub(path.min_rtt).as_millis().min(65535) as u16,
                            backlog_bytes:65536usize.saturating_sub(link.video.datagram_send_buffer_space()) as u32,
                            loss_permille:loss.sample(sent,lost),
                            shed:0,
                        };
                        last_report=now;
                        prior=stats;
                        let reason=ctrl.update(now,r,up,tx as u32,two_hops);
                        let plan=ctrl.protected(protection);
                        let mut s=state.lock().unwrap();
                        let changed=plan.tier!=s.plan.tier||plan.parity!=s.plan.parity||plan.budget!=s.plan.budget;
                        s.plan=plan;s.keys|=r.missing&15;
                        drop(s);
                        if changed || matches!(reason, "refresh_headroom" | "refresh_wait") {
                            info!(now,tier=plan.tier,budget=plan.budget,parity=plan.parity,loss=ctrl.loss,rtt_ms=ctrl.rtt,reason,tx_kbps=tx,rx_kbps=r.received_kbps,delay_ms=r.queue_ms,serial_loss=r.loss_permille,?up,down=?r.downlink,"adapt");
                        }
                    }
                    _=>{}
                }
            }
            _=timer.tick(),if epoch!=0=>{
                let mut s=state.lock().unwrap();
                let revoke=lease!=0&&s.guard.lease.is_none();
                let now=s.now();
                let t=Telemetry{tick_ms:now,mode:s.guard.mode,speed_cms:(s.car.speed*100.)as u16,reverse:s.car.reverse,
                    limit_cms:(s.guard.limit*100.)as u16,view_ms:s.guard.age(now).min(65535)as u16,
                    accepted_seq:s.guard.accepted_sequence(),accepted_frame:s.guard.accepted_frame,
                    accepted_camera:s.guard.accepted_camera,stop_flags:s.guard.stop_flags,
                    command_ms:if s.guard.accepted_sequence()==0{u16::MAX}else{s.guard.command_age(now).min(65535) as u16},
                    tier:s.active_plan(now).tier,loss_permille:ctrl.loss,budget_kbps:ctrl.budget,rtt_ms:ctrl.rtt,
                    distance_cm:(s.car.clearance()*100.)as u32};
                s.guard.seen_tick(now);
                drop(s);
                if revoke{
                    info!(last_sequence,"driving disabled");
                    link.send.try_send(Event::Revoked(lease))?;lease=0;
                }
                transport::send(&link.control,epoch,Data::Status(t))?;
            }
        }
    }
}
async fn run(cfg: Config, state: Shared) -> Result<()> {
    let bandwidth = cfg.bandwidth_kbps.unwrap_or(6000);
    loop {
        let result = match transport::connect(&cfg, Role::Vehicle).await {
            Ok(link) => session(link, &state, bandwidth).await,
            Err(e) => Err(e),
        };
        {
            let mut s = state.lock().unwrap();
            s.guard.disconnected();
            s.video = None;
            s.epoch = 0;
            s.recovery = Default::default();
        }
        warn!(?result, "offline, retrying");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let cfg = transport::init("configs/vehicle.toml")?;
    let protection = match std::env::var("RD_FEC").as_deref() {
        Ok("adaptive") => Protection::Adaptive,
        Ok("key") => Protection::Key,
        Ok("reference") | Err(_) => Protection::Reference,
        _ => bail!("RD_FEC must be adaptive, key or reference"),
    };
    let origin = Instant::now();
    let trace = lab::start(origin)?;
    let state = Arc::new(Mutex::new(State {
        origin,
        protection,
        accepted: 0,
        echo_age: 0,
        car: Car::default(),
        replay: std::env::var("RD_REPLAY").as_deref() == Ok("1"),
        guard: Guard::default(),
        plan: network::plan(cfg.bandwidth_kbps.unwrap_or(6000), 0),
        epoch: 0,
        recovery: Default::default(),
        video: None,
        keys: 0,
        tx_bytes: 0,
        frames: 0,
    }));
    let data = state.clone();
    transport::metrics(cfg.metrics,move||{
        let s=data.lock().unwrap();
        format!("rd_tx_bytes_total {}\nrd_frames_total {}\nrd_speed_mps {}\nrd_video_tier {}\nrd_view_age_ms {}\nrd_driving {}\n",
            s.tx_bytes,s.frames,s.car.speed,s.active_plan(s.now()).tier,s.guard.age(s.now()),u8::from(s.guard.lease.is_some()))
    }).await?;
    let a = state.clone();
    let b = state.clone();
    let (ptx, physics_done) = tokio::sync::oneshot::channel();
    let (vtx, video_done) = tokio::sync::oneshot::channel();
    thread::Builder::new()
        .name("vehicle-safety".into())
        .spawn(move || {
            physics(a, trace);
            let _ = ptx.send(());
        })?;
    thread::Builder::new()
        .name("vehicle-video".into())
        .spawn(move || {
            let _ = vtx.send(video(b));
        })?;
    tokio::select! {
        r=run(cfg,state)=>r,
        r=physics_done=>{r?;bail!("physics exited")},
        r=video_done=>{r??;bail!("encoder exited")},
        _=tokio::signal::ctrl_c()=>Ok(())
    }
}
