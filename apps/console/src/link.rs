use super::*;
use anyhow::bail;
use media::{Player, Reorder};
use tracing::warn;
use transport::{Config, Link};

struct Stream {
    frames: [Reorder; 4],
    players: [Player; 4],
    serial: u64,
    first: u64,
    count: u64,
    bytes: u64,
    queue: u16,
    missing: u8,
    requested: u8,
    wait: u64,
}
impl Stream {
    fn new() -> Result<Self> {
        Ok(Self {
            frames: Default::default(),
            players: [
                Player::new()?,
                Player::new()?,
                Player::new()?,
                Player::new()?,
            ],
            serial: 0,
            first: 0,
            count: 0,
            bytes: 0,
            queue: 0,
            missing: 15,
            requested: 0,
            wait: 30,
        })
    }
    fn push(&mut self, h: Header, p: &[u8], now: u64) {
        if self.first == 0 {
            self.first = h.serial;
        }
        self.serial = self.serial.max(h.serial);
        self.count += 1;
        self.bytes += p.len() as u64;
        self.frames[h.camera as usize].push(h, p, now);
    }
    fn drain(&mut self, state: &Shared, now: u64) -> u8 {
        let mut urgent = 0;
        for (i, q) in self.frames.iter_mut().enumerate() {
            while let Some((h, data)) = q.next(now, self.wait) {
                transport::lab::event("assembled", h, data.len(), q.repaired);
                match self.players[i].decode(h, &data) {
                    Ok(image) => {
                        transport::lab::event("decoded", h, data.len(), q.skipped);
                        let mut b = state.lock().unwrap();
                        if b.offset.is_some() {
                            let age = b.age(h.capture_ms);
                            if age >= 350 {
                                transport::lab::event("late", h, 0, age as u64);
                                q.need_key = true;
                                continue;
                            }
                            if i == usize::from(b.status.reverse) {
                                self.queue =
                                    self.queue
                                        .max(age.saturating_sub(b.rtt as u32 / 2 + 25).min(1000)
                                            as u16);
                            }
                        }
                        b.pending[i] = Some(image);
                        if h.key {
                            self.missing &= !(1 << i);
                            self.requested &= !(1 << i);
                        }
                    }
                    Err(e) => {
                        transport::lab::event("decode_error", h, 0, 0);
                        warn!(cam=i,error=%e,"decode");
                        q.need_key = true;
                    }
                }
            }
            if q.need_key {
                self.missing |= 1 << i;
                if self.requested & (1 << i) == 0 {
                    self.requested |= 1 << i;
                    urgent |= 1 << i;
                }
            }
        }
        urgent
    }
    fn report(&mut self, b: &mut Board, elapsed: u64) -> Feedback {
        let total = self
            .serial
            .saturating_add(1)
            .saturating_sub(self.first)
            .max(1);
        let lost = if self.count == 0 || total < 8 {
            0
        } else {
            (total.saturating_sub(self.count).saturating_mul(1000) / total) as u16
        };
        if self.count > 0 {
            self.first = self.serial.saturating_add(1)
        }
        self.count = 0;
        b.loss = lost;
        b.rate = (self.bytes * 8 / elapsed.max(1)) as u32;
        self.bytes = 0;
        self.wait = (20 + b.rtt as u64 / 6).min(50);
        b.repaired = self.frames.iter().map(|q| q.repaired).sum();
        b.dropped = self.frames.iter().map(|q| q.skipped).sum();
        Feedback {
            downlink: Hop::default(),
            received_kbps: b.rate,
            loss_permille: lost,
            rtt_ms: b.rtt,
            queue_ms: std::mem::take(&mut self.queue),
            missing: self.missing,
        }
    }
}

async fn session(mut link: Link, state: &Shared) -> Result<()> {
    let start = state.lock().unwrap().start;
    let fast_key = transport::enabled("RD_FAST_KEY");
    let mut demand = transport::interval(TICK_MS);
    let mut render = transport::interval(4);
    let mut stream = Stream::new()?;
    let (mut epoch, mut seq, mut last_report) = (0, 0, 0);
    let (mut ping, mut best, mut offset_time) = (None, u16::MAX, 0);
    loop {
        tokio::select! {
            _=link.control.closed()=>bail!("control disconnected"),
            _=link.video.closed()=>bail!("video disconnected"),
            ev=link.recv.recv()=>{
                let Some(e)=ev else{bail!("channel closed")};
                let mut b=state.lock().unwrap();
                match e{
                    Event::Ready(sid)=>{
                        epoch=sid;b.change(epoch);stream=Stream::new()?;best=u16::MAX;
                        info!(epoch,"stream ready");
                    }
                    Event::Offline=>{epoch=0;b.change(0);warn!("vehicle offline")}
                    Event::Grant(s,l) if s==epoch=>{
                        b.lease=l;seq=0;info!("lease acquired");
                    }
                    Event::Revoked(l) if b.lease==l=>{b.lease=0;info!("lease released")}
                    Event::Busy=>{b.busy_until=b.now()+2500;warn!("lease busy")}
                    Event::Stopped(s) if s==epoch=>{b.stop=false;b.lease=0;info!("emergency confirmed")}
                    _=>{}
                }
            }
            data=link.video.read_datagram()=>{
                let bytes=data?;
                if let Some(h)=Header::read(&bytes).filter(|h|h.epoch==epoch&&epoch!=0){
                    stream.push(h,&bytes,start.elapsed().as_millis()as u64)
                }
            }
            _=render.tick()=>{
                let mask=stream.drain(state,start.elapsed().as_millis()as u64);
                if fast_key && mask!=0 && epoch!=0 {
                    // Best effort. The periodic report is the fallback under backpressure.
                    let _=link.send.try_send(Event::Key(epoch,mask));
                }
            },
            data=link.control.read_datagram()=>{
                let Ok(p)=decode::<Packet>(&data?) else{continue};
                if p.epoch!=epoch||epoch==0{continue}
                let mut b=state.lock().unwrap();let now=b.now();
                match p.data{
                    Data::Status(t) if t.tick_ms>b.status.tick_ms=>{
                        if t.mode!=b.status.mode{info!(ms=now,mode=?t.mode,speed_cms=t.speed_cms,"vehicle state")}
                        if b.lease==0{if t.reverse!=b.status.reverse{b.view=t.reverse as usize;} b.input.reverse=t.reverse;}
                        b.status=t;b.rx=now;
                    }
                    Data::Stopped=>b.stop=false,
                    Data::Pong(sent,car_ms) if ping==Some(sent)=>{
                        let rtt=now.saturating_sub(sent).min(65535)as u16;
                        b.rtt=rtt;ping=None;
                        if rtt<=best||now>offset_time+5000{
                            b.offset=Some(car_ms as i64+rtt as i64/2-now as i64);
                            offset_time=now;best=rtt;
                        }
                    }
                    _=>{}
                }
            }
            _=demand.tick(),if epoch!=0=>{
                let mut b=state.lock().unwrap();let now=b.now();
                while let Some(a)=b.actions.pop_front(){
                    match a{
                        Action::Acquire if b.live()&&b.lease==0&&b.input.enabled&&b.status.tier>=2&&!b.stop
                            &&b.offset.is_some()&&b.age(b.shown[b.input.reverse as usize].capture)<250
                            &&b.shown[b.input.reverse as usize].id!=0&&now.saturating_sub(b.shown[b.input.reverse as usize].at)<250=>{
                            b.view=b.input.reverse as usize;
                            link.send.try_send(Event::Acquire(epoch))?;
                        }
                        Action::Release if b.lease!=0=>{
                            link.send.try_send(Event::Release(b.lease))?;b.lease=0;
                        }
                        Action::Reset if b.status.speed_cms==0=>link.send.try_send(Event::Reset(epoch))?,
                        Action::Stop=>{link.send.try_send(Event::Stop(epoch))?;b.stop=true;}
                        _=>{}
                    }
                }
                if b.stop{transport::send(&link.control,epoch,Data::Stop)?;}
                if b.lease!=0{
                    seq+=1;
                    let camera=u8::from(b.input.reverse);
                    let shown=b.shown[camera as usize];
                    let input=Input{enabled:b.input.enabled&&b.live()&&b.view==camera as usize,..b.input};
                    let cmd=Command{lease:b.lease,seq,echo_ms:b.status.tick_ms,camera,frame:shown.id,input};
                    transport::send(&link.control,epoch,Data::Input(cmd))?;
                    if !input.enabled{link.send.try_send(Event::Release(b.lease))?;b.lease=0}
                }
                if now>=last_report+200{
                    let report=stream.report(&mut b,now-last_report);
                    transport::send(&link.control,epoch,Data::Report(report))?;
                    if ping.is_none_or(|ts|now>ts+500){
                        ping=Some(now);transport::send(&link.control,epoch,Data::Ping(now))?;
                    }
                    last_report=now;
                }
            }
        }
    }
}
pub async fn run(cfg: Config, state: Shared) {
    loop {
        let result = match transport::connect(&cfg, Role::Console).await {
            Ok(link) => session(link, &state).await,
            Err(e) => Err(e),
        };
        state.lock().unwrap().change(0);
        warn!(?result, "offline, retrying");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
