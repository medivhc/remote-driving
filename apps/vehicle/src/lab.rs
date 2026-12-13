//! Sample in the physics thread, do file I/O off that thread.
use super::{Mode, State};
use anyhow::Result;
use std::{
    io::Write,
    sync::mpsc::{SyncSender, sync_channel},
    thread,
    time::Instant,
};

pub struct Sample {
    ms: u64,
    mode: Mode,
    speed: f32,
    tier: u8,
    parity: u8,
    budget: u32,
    view: u64,
    command: u64,
    lease: bool,
    online: bool,
    accepted: u64,
    echo: u64,
}

impl Sample {
    pub fn snapshot(s: &State, ms: u64) -> Self {
        Self {
            ms,
            mode: s.guard.mode,
            speed: s.car.speed,
            tier: s.plan.tier,
            parity: s.plan.parity,
            budget: s.plan.budget,
            view: s.guard.age(ms),
            command: s.guard.command_age(ms),
            lease: s.guard.lease.is_some(),
            online: s.epoch != 0,
            accepted: s.accepted,
            echo: s.echo_age,
        }
    }
}

pub fn start(origin: Instant) -> Result<Option<SyncSender<Sample>>> {
    let Some(mut file) = transport::lab::trace(
        origin,
        "ms,mode,speed_mps,tier,parity,budget_kbps,view_ms,command_ms,lease,online,accepted,echo_ms",
    )?
    else {
        return Ok(None);
    };
    let (send, recv) = sync_channel::<Sample>(512);
    thread::Builder::new()
        .name("lab-writer".into())
        .spawn(move || {
            for s in recv {
                let row = format!(
                    "{},{:?},{:.4},{},{},{},{},{},{},{},{},{}\n",
                    s.ms,
                    s.mode,
                    s.speed,
                    s.tier,
                    s.parity,
                    s.budget,
                    s.view,
                    s.command,
                    u8::from(s.lease),
                    u8::from(s.online),
                    s.accepted,
                    s.echo
                );
                if let Err(e) = file.write_all(row.as_bytes()) {
                    tracing::error!(?e, "lab trace write failed");
                    break;
                }
            }
        })?;
    Ok(Some(send))
}
