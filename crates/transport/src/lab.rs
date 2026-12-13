//! Opt-in local measurement. Never use this wall-clock mapping for control.
//! Only comparable when both endpoints and proxies run on the same host.
use anyhow::Result;
use std::{
    fs::File,
    io::Write,
    time::{Instant, SystemTime},
};

pub fn trace(start: Instant, header: &str) -> Result<Option<File>> {
    let Some(path) = std::env::var_os("RD_LAB_TRACE") else {
        return Ok(None);
    };
    let origin = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)? - start.elapsed();
    let mut file = File::create_new(path)?;
    writeln!(file, "# origin_us={}\n{header}", origin.as_micros())?;
    Ok(Some(file))
}

// Optional event clock shared by all tasks in one process. Never wait for disk
// from a codec, network task or the control loop.
use protocol::Header;
use std::sync::{
    OnceLock,
    mpsc::{SyncSender, sync_channel},
};

struct Event {
    at: u128,
    name: &'static str,
    h: Header,
    bytes: usize,
    detail: u64,
}

struct Recorder {
    clock: Instant,
    epoch_us: u128,
    tx: SyncSender<Event>,
}

static RECORDER: OnceLock<Recorder> = OnceLock::new();

pub fn start_events() -> Result<()> {
    let Some(path) = std::env::var_os("RD_LAB_EVENTS") else {
        return Ok(());
    };
    let mut out = File::create_new(path)?;
    writeln!(
        out,
        "unix_us,event,epoch,camera,frame,serial,capture_ms,key,parity,bytes,detail"
    )?;
    let (tx, rx) = sync_channel::<Event>(4096);
    std::thread::Builder::new()
        .name("rd-events".into())
        .spawn(move || {
            for e in rx {
                let h = e.h;
                let line = format!(
                    "{},{},{},{},{},{},{},{},{},{},{}\n",
                    e.at,
                    e.name,
                    h.epoch,
                    h.camera,
                    h.frame,
                    h.serial,
                    h.capture_ms,
                    u8::from(h.key),
                    h.parity,
                    e.bytes,
                    e.detail
                );
                if let Err(err) = out.write_all(line.as_bytes()) {
                    tracing::error!(?err, "lab trace write failed");
                    break;
                }
            }
        })?;
    let clock = Instant::now();
    let epoch_us = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_micros();
    anyhow::ensure!(
        RECORDER
            .set(Recorder {
                clock,
                epoch_us,
                tx
            })
            .is_ok(),
        "events already started"
    );
    Ok(())
}

pub fn event(name: &'static str, h: Header, bytes: usize, detail: u64) {
    if let Some(r) = RECORDER.get() {
        let at = r.epoch_us + r.clock.elapsed().as_micros();
        if r.tx
            .try_send(Event {
                at,
                name,
                h,
                bytes,
                detail,
            })
            .is_err()
        {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::error!("lab trace interrupted"));
        }
    }
}
