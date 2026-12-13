//! Trusted QUIC relay with optional monitor-only thumbnails. A room owns one epoch and at most one lease.
mod egress;
mod preview;
use anyhow::{Context, Result, ensure};
use protocol::*;
use quinn::Connection;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tracing::{info, warn};
use transport::{Config, Tx};

struct Client {
    name: String,
    egress: egress::Egress,
    preview: Option<preview::Worker>,
    role: Role,
    control: Connection,
    video: Option<Connection>,
    out: Tx,
}
impl Client {
    fn notify(&self, e: Event) {
        if self.out.try_send(e).is_err() {
            self.control.close(1u8.into(), b"control backlog");
        }
    }
}
#[derive(Default)]
struct Room {
    clients: HashMap<u64, Client>,
    vehicle: Option<u64>,
    epoch: u64,
    owner: Option<(u64, u64)>,
    last_key: [Option<std::time::Instant>; CAMERAS],
    main_camera: u8,
    feedback_peer: Option<u64>,
    media_bytes: u64,
    drops: u64,
}
fn nonce() -> u64 {
    rand::random::<u64>().max(1)
}
impl Room {
    fn car(&self) -> Option<&Client> {
        self.vehicle.and_then(|id| self.clients.get(&id))
    }
    fn ready(&self) -> bool {
        self.car().and_then(|c| c.video.as_ref()).is_some()
    }
    fn viewers(&self) -> impl Iterator<Item = &Client> {
        self.clients
            .values()
            .filter(|p| p.role == Role::Console && p.video.is_some())
    }
    fn revoke(&mut self) {
        if let Some((id, lease)) = self.owner.take() {
            info!(link = id, "lease revoked");
            if let Some(peer) = self.clients.get(&id) {
                peer.notify(Event::Revoked(lease))
            }
            if let Some(car) = self.car() {
                car.notify(Event::Revoked(lease))
            }
        }
    }
    fn remove(&mut self, id: u64) {
        if self.feedback_peer == Some(id) {
            self.feedback_peer = None;
        }
        if self.owner.is_some_and(|o| o.0 == id) || self.vehicle == Some(id) {
            self.revoke()
        }
        if let Some(client) = self.clients.remove(&id) {
            info!(peer = client.name, "disconnected");
            client.control.close(0u8.into(), b"pair closed");
            if let Some(v) = client.video {
                v.close(0u8.into(), b"pair closed");
            }
        }
        if self.vehicle == Some(id) {
            self.vehicle = None;
            self.epoch = 0;
            self.main_camera = 0;
            for v in self.clients.values_mut() {
                v.preview = None;
            }
            for v in self.viewers() {
                v.notify(Event::Offline)
            }
        }
    }
    fn attach(&mut self, h: &Hello, conn: Connection) -> Result<()> {
        let client = self.clients.get_mut(&h.link).context("control first")?;
        ensure!(
            h.name == client.name && client.role == h.role && client.video.is_none(),
            "bad lane binding"
        );
        client.video = Some(conn);
        info!(car=h.car,peer=h.name,role=?h.role,"paired");
        if self.ready() {
            if h.role == Role::Vehicle {
                self.car().unwrap().notify(Event::Ready(self.epoch));
                for v in self.viewers() {
                    v.notify(Event::Ready(self.epoch))
                }
            } else {
                self.clients[&h.link].notify(Event::Ready(self.epoch));
                if self.owner.is_none() {
                    self.car().unwrap().notify(Event::Key(self.epoch, 15));
                }
            }
        }
        Ok(())
    }
    fn event(&mut self, id: u64, e: Event) {
        let Some(peer) = self.clients.get(&id) else {
            return;
        };
        if !self.ready() || peer.video.is_none() {
            return;
        }
        let epoch = self.epoch;
        if self.vehicle == Some(id) {
            match e {
                Event::Revoked(l) if self.owner.is_some_and(|o| o.1 == l) => self.revoke(),
                Event::Stopped(s) if s == epoch => {
                    self.revoke();
                    for v in self.viewers() {
                        v.notify(e)
                    }
                }
                _ => {}
            }
            return;
        }
        info!(peer=peer.name,action=%match e{Event::Acquire(_)=>"acquire",Event::Release(_)=>"release",Event::Stop(_)=>"stop",Event::Reset(_)=>"reset",_=>"other"},"control event");
        match e {
            Event::Acquire(s) if s == epoch => {
                if self.owner.is_some() || peer.preview.is_some() {
                    peer.notify(Event::Busy);
                    return;
                }
                let l = nonce();
                self.owner = Some((id, l));
                self.feedback_peer = Some(id);
                self.car().unwrap().notify(Event::Grant(epoch, l));
                peer.notify(Event::Grant(epoch, l));
            }
            Event::Release(l) if self.owner == Some((id, l)) => self.revoke(),
            Event::Stop(s) if s == epoch => self.car().unwrap().notify(e),
            Event::Reset(s) if s == epoch && self.owner.is_none() => self.car().unwrap().notify(e),
            Event::Key(s, mask)
                if s == epoch && mask < 16 && self.owner.is_none_or(|o| o.0 == id) =>
            {
                let mut allowed = 0;
                for (i, at) in self.last_key.iter_mut().enumerate() {
                    if mask & (1 << i) != 0
                        && at.is_none_or(|t| t.elapsed() >= Duration::from_millis(90))
                    {
                        allowed |= 1 << i;
                        *at = Some(std::time::Instant::now());
                    }
                }
                if allowed != 0 {
                    self.car().unwrap().notify(Event::Key(epoch, allowed));
                }
            }
            _ => {}
        }
    }
    fn route(&mut self, id: u64, lane: Lane, b: bytes::Bytes) {
        if !self.ready() || !self.clients.get(&id).is_some_and(|p| p.video.is_some()) {
            return;
        }
        if lane == Lane::Video {
            let Some(h) = Header::read(&b)
                .filter(|h| !h.preview && h.epoch == self.epoch && self.vehicle == Some(id))
            else {
                return;
            };
            let mut drops = 0;
            static SHAPE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            static PREVIEW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let preview =
                *PREVIEW.get_or_init(|| std::env::var("RD_OBSERVER_PREVIEW").as_deref() == Ok("1"));
            let shape = *SHAPE.get_or_init(|| transport::enabled("RD_CLOUD_SHAPE"));
            for (&peer, v) in &mut self.clients {
                if self.vehicle == Some(peer) {
                    continue;
                }
                let Some(video) = &v.video else { continue };
                let driver = self.owner.is_none_or(|o| o.0 == peer);
                if v.preview.as_ref().is_some_and(|p| {
                    driver || p.camera != self.main_camera || p.epoch != self.epoch
                }) {
                    v.preview = None;
                    v.egress.require_idr();
                }
                if !driver
                    && shape
                    && preview
                    && v.preview.is_none()
                    && v.egress.pressure
                    && h.camera == self.main_camera
                {
                    v.preview = preview::Worker::start(video.clone(), h).ok();
                    if v.preview.is_some() {
                        info!(peer, "observer preview enabled");
                    }
                }
                if let Some(worker) = &v.preview {
                    worker.push(h, b.clone());
                    continue;
                }
                if shape
                    && !v.egress.admit(
                        h,
                        video.datagram_send_buffer_space(),
                        self.main_camera,
                        driver,
                    )
                {
                    drops += 1;
                    transport::lab::event("relay_shed", h, b.len(), peer);
                    continue;
                }
                if video.send_datagram(b.clone()).is_err() {
                    drops += 1;
                } else {
                    transport::lab::event("relay", h, b.len(), peer);
                }
            }
            self.drops += drops;
            self.media_bytes += b.len() as u64;
            return;
        }
        let Ok(p) = decode::<Packet>(&b) else { return };
        if p.epoch != self.epoch {
            return;
        }
        if self.vehicle == Some(id) {
            if let Data::Status(t) = p.data {
                self.main_camera = u8::from(t.reverse);
            }
            if matches!(p.data, Data::Status(_) | Data::Pong(..) | Data::Stopped) {
                for v in self.viewers() {
                    let _ = v.control.send_datagram(b.clone());
                }
            }
        } else {
            let permitted = match p.data {
                Data::Input(c) => self.owner == Some((id, c.lease)),
                Data::Report(mut report) => {
                    let v = self.clients.get_mut(&id).unwrap();
                    report.downlink = v.egress.feedback(v.video.as_ref().unwrap());
                    if *self.feedback_peer.get_or_insert(id) == id {
                        let _ = transport::send(
                            &self.car().unwrap().control,
                            self.epoch,
                            Data::Report(report),
                        );
                    }
                    return;
                }
                Data::Stop | Data::Ping(_) => true,
                _ => false,
            };
            if permitted {
                let _ = self.car().unwrap().control.send_datagram(b);
            }
        }
    }
}
type Rooms = Arc<Mutex<HashMap<String, Room>>>;
async fn handle(conn: Connection, cfg: Arc<Config>, rooms: Rooms) -> Result<()> {
    let (mut tx, mut rx, h) = tokio::time::timeout(Duration::from_secs(4), async {
        let (tx, mut rx) = conn.accept_bi().await?;
        let h = transport::read::<Hello>(&mut rx).await?;
        transport::authorize(&cfg, &conn, &h)?;
        Ok::<_, anyhow::Error>((tx, rx, h))
    })
    .await??;
    let id = h.link;
    if h.lane == Lane::Control {
        {
            let mut all = rooms.lock().unwrap();
            let r = all.entry(h.car.clone()).or_default();
            ensure!(!r.clients.contains_key(&id), "duplicate connection");
            ensure!(
                h.role != Role::Vehicle || r.vehicle.is_none(),
                "vehicle already online"
            );
            ensure!(
                !r.clients.values().any(|p| p.name == h.name),
                "identity already online"
            );
            // Register and queue the ACK before yielding, so a video lane cannot win the race.
            let (out, mut queue) = tokio::sync::mpsc::channel(32);
            if h.role == Role::Vehicle {
                r.vehicle = Some(id);
                r.epoch = nonce();
                r.last_key = [None; CAMERAS];
            }
            r.clients.insert(
                id,
                Client {
                    name: h.name.clone(),
                    egress: Default::default(),
                    preview: None,
                    role: h.role,
                    control: conn.clone(),
                    video: None,
                    out,
                },
            );
            let c = conn.clone();
            tokio::spawn(async move {
                if transport::write(&mut tx, &true).await.is_ok() {
                    while let Some(e) = queue.recv().await {
                        if transport::write(&mut tx, &e).await.is_err() {
                            break;
                        }
                    }
                }
                c.close(0u8.into(), b"writer ended");
            });
        }
        let (itx, mut irx) = tokio::sync::mpsc::channel(32);
        tokio::spawn(async move {
            while let Ok(e) = transport::read::<Event>(&mut rx).await {
                if itx.send(e).await.is_err() {
                    break;
                }
            }
        });
        let handshake_deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(handshake_deadline);
        let mut paired = false;
        loop {
            tokio::select! {
                Some(e)=irx.recv()=>rooms.lock().unwrap().get_mut(&h.car).unwrap().event(id,e),
                b=conn.read_datagram()=>if let Ok(b)=b{rooms.lock().unwrap().get_mut(&h.car).unwrap().route(id,h.lane,b)}else{break},
                _=&mut handshake_deadline,if !paired=>{
                    paired=rooms.lock().unwrap()[&h.car].clients.get(&id).is_some_and(|p|p.video.is_some());
                    if !paired{break}
                }
                _=conn.closed()=>break
            }
        }
    } else {
        rooms
            .lock()
            .unwrap()
            .get_mut(&h.car)
            .context("unknown room")?
            .attach(&h, conn.clone())?;
        if transport::write(&mut tx, &true).await.is_ok() {
            let _ = tx.finish();
            while let Ok(b) = conn.read_datagram().await {
                rooms
                    .lock()
                    .unwrap()
                    .get_mut(&h.car)
                    .unwrap()
                    .route(id, h.lane, b);
            }
        }
    }
    let mut all = rooms.lock().unwrap();
    let r = all.get_mut(&h.car).unwrap();
    if r.clients.get(&id).is_some_and(|p| match h.lane {
        Lane::Control => p.control.stable_id() == conn.stable_id(),
        Lane::Video => p
            .video
            .as_ref()
            .is_some_and(|v| v.stable_id() == conn.stable_id()),
    }) {
        r.remove(id)
    }
    Ok(())
}
#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let cfg = Arc::new(transport::init("configs/cloud.toml")?);
    let ep = transport::server(&cfg)?;
    let rooms: Rooms = Default::default();
    let data = rooms.clone();
    transport::metrics(cfg.metrics,move||{
        let r=data.lock().unwrap();
        format!("rd_clients {}\nrd_drivers {}\nrd_received_video_bytes_total {}\nrd_forward_errors_total {}\n",
            r.values().map(|r|r.clients.len()).sum::<usize>(),r.values().filter(|r|r.owner.is_some()).count(),
            r.values().map(|r|r.media_bytes).sum::<u64>(),r.values().map(|r|r.drops).sum::<u64>())
    }).await?;
    info!(addr=%ep.local_addr()?,"relay listening");
    while let Some(incoming) = ep.accept().await {
        let (cfg, rooms) = (cfg.clone(), rooms.clone());
        tokio::spawn(async move {
            match incoming.await {
                Ok(c) => {
                    if let Err(e) = handle(c.clone(), cfg, rooms).await {
                        warn!(error=%e,"registration denied");
                        c.close(1u8.into(), b"denied")
                    }
                }
                Err(e) => warn!(error=%e,"TLS error"),
            }
        });
    }
    Ok(())
}
