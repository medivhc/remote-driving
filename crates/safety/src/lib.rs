//! Vehicle-authoritative safety. All times are from one vehicle monotonic clock.
use protocol::*;
use std::collections::VecDeque;
pub const DECEL: f32 = 3.0;
pub const MAX_MPS: f32 = 20.0 / 3.6;

pub fn safe_speed(distance: f32, age_ms: u64) -> f32 {
    // Solve v*t + v²/(2*a) <= clearance - 2 metres.
    let at = DECEL * (1.25 + age_ms as f32 / 1000.);
    ((at * at + 2. * DECEL * (distance - 2.).max(0.)).sqrt() - at).clamp(0., MAX_MPS)
}
#[derive(Default)]
pub struct Guard {
    pub mode: Mode,
    pub lease: Option<u64>,
    last_seq: u64,
    pub accepted_frame: u64,
    pub accepted_camera: u8,
    pub stop_flags: u16,
    last_cmd: u64,
    // Highest telemetry tick returned on this lease, and when it first arrived.
    echo_progress: Option<(u64, u64)>,
    last_capture: Option<u64>,
    frames: [VecDeque<(u64, u64)>; 4],
    ticks: VecDeque<u64>,
    input: Input,
    pub limit: f32,
}
impl Guard {
    pub fn grant(&mut self, lease: u64, now: u64) -> bool {
        if lease == 0 || self.mode != Mode::Monitor {
            return false;
        }
        self.mode = Mode::Armed;
        self.lease = Some(lease);
        self.last_cmd = now;
        self.echo_progress = None;
        self.last_seq = 0;
        self.accepted_frame = 0;
        self.accepted_camera = 0;
        self.stop_flags = 0;
        self.last_capture = None;
        true
    }
    pub fn seen_tick(&mut self, ms: u64) {
        self.ticks.push_back(ms);
        self.ticks.truncate_front(24);
    }
    pub fn frame(&mut self, cam: u8, id: u64, ms: u64) {
        if let Some(q) = self.frames.get_mut(cam as usize) {
            q.push_back((id, ms));
            q.truncate_front(32);
        }
    }
    pub fn disconnected(&mut self) {
        self.halt(stop::DISCONNECT);
        self.ticks.clear();
        self.frames.iter_mut().for_each(|f| f.clear());
    }
    pub fn stop(&mut self, emergency: bool) {
        self.halt(if emergency {
            stop::EMERGENCY
        } else {
            stop::RELEASE
        })
    }
    fn halt(&mut self, reasons: u16) {
        if reasons & stop::EMERGENCY != 0 {
            self.mode = Mode::Emergency;
            self.stop_flags |= stop::EMERGENCY;
        } else if self.lease.is_some() && self.mode != Mode::Emergency {
            self.mode = Mode::Stopping;
            self.stop_flags = reasons;
        }
        self.lease = None;
        self.input = Input::default();
        self.limit = 0.;
    }
    pub fn reset(&mut self, speed: f32) {
        if speed <= 0.001 && matches!(self.mode, Mode::Emergency | Mode::Stopping) {
            self.mode = Mode::Monitor;
            self.echo_progress = None;
            self.last_capture = None;
            self.last_seq = 0;
            self.accepted_frame = 0;
            self.accepted_camera = 0;
            self.stop_flags = 0;
        }
    }
    pub fn accepted_sequence(&self) -> u64 {
        self.last_seq
    }
    pub fn command_age(&self, now: u64) -> u64 {
        now.saturating_sub(self.last_cmd)
    }
    pub fn progress_age(&self, now: u64) -> u64 {
        now.saturating_sub(self.echo_progress.map_or(self.last_cmd, |(_, at)| at))
    }
    // A driver may send several commands per telemetry update. They are
    // legitimate inputs, but must not keep a broken return path alive.
    fn expired(&self, now: u64) -> u16 {
        let mut reasons = 0;
        if self.command_age(now) >= WATCHDOG_MS {
            reasons |= stop::COMMAND;
        }
        if self.echo_progress.is_some_and(|(_, at)| at < self.last_cmd)
            && self.progress_age(now) >= WATCHDOG_MS
        {
            reasons |= stop::TELEMETRY;
        }
        if self.last_capture.is_some() && self.age(now) >= FRAME_MAX_MS {
            reasons |= stop::VIEW;
        }
        reasons
    }
    pub fn age(&self, now: u64) -> u64 {
        self.last_capture
            .map_or(u16::MAX as u64, |ms| now.saturating_sub(ms))
    }
    pub fn command(&mut self, c: Command, now: u64, speed: f32, reverse: bool) -> bool {
        if self.lease != Some(c.lease)
            || c.seq <= self.last_seq
            || !c.input.valid()
            || c.echo_ms > now
            || now - c.echo_ms > COMMAND_TTL
            || !self.ticks.contains(&c.echo_ms)
        {
            return false;
        }
        // A new acknowledgement may not erase a missed deadline between ticks.
        let mut reasons = self.expired(now);
        if !c.input.enabled {
            reasons |= stop::RELEASE
        }
        if reasons != 0 {
            self.halt(reasons);
            return false;
        }
        if c.input.reverse != reverse && speed > 0.001 {
            self.halt(stop::SHIFT);
            return false;
        }
        if c.camera != u8::from(c.input.reverse) {
            return false;
        }
        let Some(&(_, capture)) = self.frames[c.camera as usize]
            .iter()
            .find(|(id, _)| *id == c.frame)
        else {
            return false;
        };
        if now.saturating_sub(capture) >= FRAME_MAX_MS {
            self.halt(stop::VIEW);
            return false;
        }
        if self
            .echo_progress
            .is_none_or(|(stamp, _)| c.echo_ms > stamp)
        {
            self.echo_progress = Some((c.echo_ms, now));
        }
        self.last_capture = Some(capture);
        self.last_cmd = now;
        self.last_seq = c.seq;
        self.accepted_frame = c.frame;
        self.accepted_camera = c.camera;
        self.input = c.input;
        if self.mode == Mode::Armed {
            self.mode = Mode::Driving;
        }
        true
    }
    /// Called every 10 ms, including during reconnect and renderer failure.
    pub fn step(&mut self, now: u64, tier: u8, distance: f32, reverse: bool) -> Input {
        let age = self.age(now);
        if self.lease.is_some() {
            let mut reasons = self.expired(now);
            if tier < 2 {
                reasons |= stop::TIER;
            }
            if reasons != 0 {
                self.halt(reasons);
            }
        }
        if !matches!(self.mode, Mode::Driving | Mode::Limited) {
            self.limit = 0.;
            return Input {
                brake: 1000,
                reverse,
                ..Default::default()
            };
        }
        let cap = if age > FRAME_SLOW_MS || tier == 2 {
            5. / 3.6
        } else if tier == 3 {
            12. / 3.6
        } else {
            MAX_MPS
        };
        self.limit = cap.min(safe_speed(distance, age));
        self.mode = if self.limit < MAX_MPS {
            Mode::Limited
        } else {
            Mode::Driving
        };
        if self.limit <= 0.01 {
            self.halt(stop::CLEARANCE);
            return Input {
                brake: 1000,
                reverse,
                ..Default::default()
            };
        }
        self.input
    }
}
trait KeepRecent {
    fn truncate_front(&mut self, n: usize);
}
impl<T> KeepRecent for VecDeque<T> {
    fn truncate_front(&mut self, n: usize) {
        while self.len() > n {
            self.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn driving() -> (Guard, Command) {
        let mut g = Guard::default();
        assert!(g.grant(9, 50));
        g.frame(0, 5, 50);
        g.seen_tick(70);
        let c = Command {
            lease: 9,
            seq: 1,
            echo_ms: 70,
            frame: 5,
            camera: 0,
            input: Input {
                enabled: true,
                throttle: 800,
                ..Default::default()
            },
        };
        assert!(g.command(c, 100, 0., false));
        (g, c)
    }
    #[test]
    fn flags_and_last_receipt_are_latched_until_reset() {
        let (mut g, c) = driving();
        g.step(400, 1, 100., false);
        assert_eq!(g.stop_flags, stop::COMMAND | stop::TIER | stop::VIEW);
        g.disconnected();
        assert_eq!(g.stop_flags, 7);
        assert_eq!((g.accepted_sequence(), g.accepted_frame), (c.seq, c.frame));
        g.reset(0.);
        assert_eq!(
            (g.stop_flags, g.accepted_sequence(), g.accepted_frame),
            (0, 0, 0)
        );
    }
    #[test]
    fn fresh_command_cannot_overwrite_expiration_between_ticks() {
        let (mut g, c) = driving();
        g.seen_tick(290);
        assert!(g.command(
            Command {
                seq: 2,
                echo_ms: 290,
                ..c
            },
            310,
            2.,
            false
        ));
        g.frame(0, 6, 380);
        assert!(!g.command(
            Command {
                seq: 3,
                echo_ms: 290,
                frame: 6,
                ..c
            },
            400,
            2.,
            false
        ));
        assert_eq!(g.stop_flags, stop::VIEW);
        assert_eq!(g.accepted_sequence(), 2);
    }
    #[test]
    fn stale_duplicate_and_forged() {
        let (mut g, c) = driving();
        for cmd in [
            c,
            Command {
                seq: 2,
                lease: 10,
                ..c
            },
            Command {
                seq: 3,
                echo_ms: 91,
                ..c
            },
            Command {
                seq: 5,
                frame: 0,
                ..c
            },
        ] {
            assert!(!g.command(cmd, 110, 0., false))
        }
        assert!(!g.command(Command { seq: 7, ..c }, 271, 0., false));
        g.step(350, 4, 100., false);
        assert_eq!(g.mode, Mode::Stopping);
        assert!(!g.grant(1, 360));
        g.reset(1.);
        assert_eq!(g.mode, Mode::Stopping)
    }
    #[test]
    fn frozen_video_even_when_control_is_alive() {
        let (mut g, c) = driving();
        g.seen_tick(290);
        assert!(g.command(
            Command {
                seq: 2,
                echo_ms: 290,
                ..c
            },
            310,
            2.,
            false
        ));
        g.step(310, 4, 100., false);
        assert_eq!(g.mode, Mode::Limited);
        assert!(g.limit <= 5. / 3.6);
        g.step(400, 4, 100., false);
        assert_eq!(g.mode, Mode::Stopping)
    }
    #[test]
    fn repeated_echo_cannot_extend_telemetry_watchdog() {
        // upcut-202: a 3948 ms telemetry stamp was still echoed at 4135 ms.
        let mut g = Guard::default();
        assert!(g.grant(10, 3900));
        g.seen_tick(3948);
        g.frame(0, 102, 3890);
        g.frame(0, 104, 3957);
        let c = Command {
            lease: 10,
            seq: 1,
            echo_ms: 3948,
            frame: 102,
            camera: 0,
            input: Input {
                enabled: true,
                throttle: 800,
                ..Default::default()
            },
        };
        assert!(g.command(c, 4013, 0., false));
        assert!(g.command(
            Command {
                seq: 2,
                frame: 104,
                ..c
            },
            4135,
            0.,
            false
        ));
        assert!(g.step(4262, 4, 100., false).enabled);
        assert_eq!(g.step(4263, 4, 100., false).brake, 1000);
        assert_eq!(g.command_age(4263), 128);
        assert_eq!(g.age(4263), 306);
        assert_eq!(g.stop_flags, stop::TELEMETRY);
        assert!(g.lease.is_none());
    }
    #[test]
    fn late_echo_cannot_rearm_between_steps() {
        let (mut g, c) = driving();
        assert!(g.command(Command { seq: 2, ..c }, 245, 0., false));
        g.seen_tick(330);
        assert!(!g.command(
            Command {
                seq: 3,
                echo_ms: 330,
                ..c
            },
            350,
            0.,
            false
        ));
        assert_eq!(g.stop_flags, stop::TELEMETRY);
        assert_eq!(g.accepted_sequence(), 2);
        g.reset(0.);
        assert!(g.grant(11, 500));
        assert_eq!(g.progress_age(501), 1);
    }
    #[test]
    fn only_newer_accepted_echo_marks_progress() {
        let (mut g, c) = driving();
        g.seen_tick(175);
        assert!(g.command(
            Command {
                seq: 2,
                echo_ms: 175,
                ..c
            },
            195,
            0.,
            false
        ));
        assert!(g.command(Command { seq: 3, ..c }, 200, 0., false));
        assert!(g.command(
            Command {
                seq: 4,
                echo_ms: 175,
                ..c
            },
            205,
            0.,
            false
        ));
        g.seen_tick(230);
        assert!(!g.command(
            Command {
                seq: 5,
                frame: 88,
                echo_ms: 230,
                ..c
            },
            245,
            0.,
            false
        ));
        assert_eq!(g.progress_age(250), 55);
        assert!(g.step(350, 4, 100., false).enabled);
    }
    #[test]
    fn watchdog_stops_on_deadline_and_never_reengages() {
        let (mut g, c) = driving();
        assert!(g.step(349, 4, 100., false).enabled);
        assert_eq!(g.step(350, 4, 100., false).brake, 1000);
        assert!(g.lease.is_none());
        g.seen_tick(350);
        assert!(!g.command(
            Command {
                seq: 2,
                echo_ms: 350,
                ..c
            },
            351,
            0.,
            false
        ));
        assert!(!g.grant(11, 352));
        g.reset(0.);
        assert!(g.grant(11, 353));
        assert!(!g.command(
            Command {
                seq: 3,
                echo_ms: 350,
                ..c
            },
            354,
            0.,
            false
        ));
    }
    #[test]
    fn cannot_shift_while_rolling_or_apply_input_without_enable() {
        for reverse in [true, false] {
            let (mut g, c) = driving();
            let input = Input {
                reverse,
                enabled: reverse,
                ..Default::default()
            };
            assert!(!g.command(Command { input, seq: 2, ..c }, 101, 1., false));
            assert_eq!(g.mode, Mode::Stopping);
        }
    }
    #[test]
    fn emergency_survives_disconnect() {
        let (mut g, _) = driving();
        g.stop(true);
        g.disconnected();
        g.reset(1.);
        assert_eq!(g.mode, Mode::Emergency);
        g.reset(0.);
        assert_eq!(g.mode, Mode::Monitor);
    }
    #[test]
    fn distance_and_network() {
        assert!(safe_speed(15.3, 200) >= MAX_MPS - 0.01);
        assert_eq!(safe_speed(2., 0), 0.);
        let (mut g, _) = driving();
        g.step(150, 1, 80., false);
        assert_eq!(g.mode, Mode::Stopping);
    }
}
