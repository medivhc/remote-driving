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
    lock_us: u64,
    step_us: u64,
    stop_flags: u16,
    frame: u64,
    seq: u64,
    progress: u64,
}

impl Sample {
    pub fn snapshot(s: &State, ms: u64, start: Instant, locked: Instant) -> Self {
        Self {
            ms,
            mode: s.guard.mode,
            speed: s.car.speed,
            tier: s.active_plan(ms).tier,
            parity: s.plan.parity,
            budget: s.plan.budget,
            view: s.guard.age(ms),
            command: s.guard.command_age(ms),
            stop_flags: s.guard.stop_flags,
            frame: s.guard.accepted_frame,
            seq: s.guard.accepted_sequence(),
            progress: s.guard.progress_age(ms),
            lease: s.guard.lease.is_some(),
            online: s.epoch != 0,
            accepted: s.accepted,
            echo: s.echo_age,
            lock_us: (locked - start).as_micros() as u64,
            step_us: locked.elapsed().as_micros() as u64,
        }
    }
}

pub fn start(origin: Instant) -> Result<Option<SyncSender<Sample>>> {
    let Some(mut file) = transport::lab::trace(
        origin,
        "ms,mode,speed_mps,tier,parity,budget_kbps,view_ms,command_ms,lease,online,accepted,echo_ms,lock_us,step_us,stop_flags,accepted_frame,accepted_seq,progress_ms",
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
                    "{},{:?},{:.4},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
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
                    s.echo,
                    s.lock_us,
                    s.step_us,
                    s.stop_flags,
                    s.frame,
                    s.seq,
                    s.progress
                );
                if let Err(e) = file.write_all(row.as_bytes()) {
                    tracing::error!(?e, "lab trace write failed");
                    break;
                }
            }
        })?;
    Ok(Some(send))
}

// Replay the same closed-yard camera poses on a 30 Hz clock. Unaffected
// by braking, retries or an encoder that skipped an input frame.
pub fn motion(ms: u64) -> super::Car {
    let frame = (ms % 40000) * 30 / 1000;
    super::Car {
        z: -100. + frame as f32 / 6.,
        speed: 5.,
        ..Default::default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pose_follows_time_not_dropped_frames() {
        assert_eq!(motion(0).z, motion(33).z);
        assert_eq!(motion(1000).z - motion(0).z, 5.);
        assert_eq!(motion(41234).z, motion(1234).z);
    }
}
