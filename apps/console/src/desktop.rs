use super::*;
use anyhow::{anyhow, ensure};
use fontdue::Font;
use sdl2::{
    event::{Event as UiEvent, WindowEvent},
    joystick::Joystick,
    keyboard::{Keycode, Scancode},
    pixels::{Color, PixelFormatEnum as Format},
    rect::Rect,
    render::{BlendMode, Texture, TextureCreator, WindowCanvas},
    video::WindowContext,
};
use serde::Deserialize;
use std::collections::HashMap;
use transport::Config;

fn err(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{e}")
}
#[derive(Deserialize)]
struct Wheel {
    steering: [i32; 4],
    throttle: [i32; 4],
    brake: [i32; 4],
    deadzone: f32,
    joystick_index: u32,
    enable_button: u32,
    stop_button: u32,
}
impl Wheel {
    fn check(&self) -> Result<()> {
        for [axis, a, mid, b] in [self.steering, self.throttle, self.brake] {
            ensure!(
                axis >= 0 && a != b && [a, mid, b].iter().all(|v| i16::try_from(*v).is_ok()),
                "bad axis range"
            );
        }
        let [_, a, m, b] = self.steering;
        ensure!(
            a.min(b) < m && m < a.max(b) && (0.0..0.5).contains(&self.deadzone),
            "bad wheel calibration"
        );
        Ok(())
    }
    fn axis(&self, j: &Joystick, m: [i32; 4], centered: bool) -> Option<i16> {
        let [axis, a, mid, b] = m;
        let raw = j.axis(axis as u32).ok()? as i32;
        Some(self.normalize(a, mid, b, raw, centered))
    }
    fn normalize(&self, a: i32, mid: i32, b: i32, raw: i32, centered: bool) -> i16 {
        let ratio = if centered {
            if (raw >= mid) == (b > mid) {
                (raw - mid) as f32 / (b - mid) as f32
            } else {
                -(raw - mid) as f32 / (a - mid) as f32
            }
        } else {
            ((raw - a) as f32 / (b - a) as f32).max(0.)
        };
        let value = (ratio.abs() - self.deadzone).max(0.) / (1. - self.deadzone);
        (ratio.signum() * value.min(1.) * 1000.) as i16
    }
    fn sample(&self, j: &Joystick, reverse: bool) -> Option<Input> {
        if !j.attached() {
            return None;
        }
        Some(Input {
            steer: self.axis(j, self.steering, true)?,
            throttle: self.axis(j, self.throttle, false)? as u16,
            brake: self.axis(j, self.brake, false)? as u16,
            enabled: j.button(self.enable_button).ok()?,
            reverse,
        })
    }
}

pub struct Hud {
    pub live: bool,
    epoch: u64,
    view: usize,
    status: Telemetry,
    rate: u32,
    loss: u16,
    rtt: u16,
    status_age: Option<u64>,
    age: u32,
    owns: bool,
    enabled: bool,
    busy: bool,
    stale: [bool; 4],
    waiting: bool,
    preview: bool,
}
impl Hud {
    pub fn from_board(b: &Board, next: &[Option<Header>; 4]) -> Self {
        let now = b.now();
        Self {
            live: b.live(),
            epoch: b.epoch,
            view: b.view,
            status: b.status,
            rate: b.rate,
            loss: b.loss.max(b.status.loss_permille),
            rtt: b.rtt,
            status_age: (b.rx != 0).then(|| now.saturating_sub(b.rx)),
            age: b.age(next[b.view].map_or(b.shown[b.view].capture, |h| h.capture_ms)),
            owns: b.lease != 0,
            enabled: b.input.enabled,
            busy: b.busy_until > now,
            waiting: b.stop,
            preview: next[b.view].map_or(b.shown[b.view].preview, |h| h.preview),
            stale: std::array::from_fn(|i| {
                next[i].is_none()
                    && (b.shown[i].id == 0 || now.saturating_sub(b.shown[i].at) > FRAME_MAX_MS)
            }),
        }
    }
}
fn receipt(h: &Hud) -> (String, Rgb) {
    let t = h.status;
    let telemetry = h.status_age.map_or("--".to_string(), |age| age.to_string());
    if !h.live {
        return (
            format!("车端状态未知    遥测 {} ms    驾驶权未知", telemetry),
            RED,
        );
    }
    let lease = if h.owns { "已接管" } else { "无驾驶权" };
    if t.stop_flags != 0 {
        let reason = if t.stop_flags & stop::EMERGENCY != 0 {
            "急停"
        } else if t.stop_flags & stop::COMMAND != 0 {
            "指令超时"
        } else if t.stop_flags & stop::TELEMETRY != 0 {
            "遥测回执超时"
        } else if t.stop_flags & stop::VIEW != 0 {
            "画面过期"
        } else if t.stop_flags & stop::TIER != 0 {
            "带宽受限"
        } else if t.stop_flags & stop::DISCONNECT != 0 {
            "断开连接"
        } else if t.stop_flags & stop::SHIFT != 0 {
            "换挡"
        } else if t.stop_flags & stop::CLEARANCE != 0 {
            "距离不足"
        } else {
            "释放"
        };
        return (
            format!("停车原因  {reason}    遥测 {telemetry} ms    {lease}"),
            GOLD,
        );
    }
    if t.accepted_seq == 0 || !h.owns {
        return (
            format!("{lease}    遥测 {telemetry} ms    等待指令回执"),
            MUTED,
        );
    }
    let warning = t.command_ms > 100
        || t.view_ms > FRAME_SLOW_MS as u16
        || h.status_age.is_some_and(|v| v > 100);
    (
        format!(
            "{lease}   指令 #{}  {} ms   {}视 #{}  {} ms   遥测 {telemetry} ms",
            t.accepted_seq,
            t.command_ms,
            if t.accepted_camera == 0 { "前" } else { "后" },
            t.accepted_frame,
            t.view_ms
        ),
        if warning { GOLD } else { LIGHT },
    )
}

pub struct Dashboard {
    _sdl: sdl2::Sdl,
    pub canvas: WindowCanvas,
    events: sdl2::EventPump,
    wheel: Wheel,
    joystick: Option<Joystick>,
    focused: bool,
    using_wheel: bool,
    name: String,
    font: Font,
    stop_button: bool,
}
pub struct Cache<'a> {
    creator: &'a TextureCreator<WindowContext>,
    video: [Option<Texture<'a>>; 4],
    labels: HashMap<(String, u16), Texture<'a>>,
    epoch: u64,
}
impl<'a> Cache<'a> {
    pub fn new(creator: &'a TextureCreator<WindowContext>) -> Self {
        Self {
            creator,
            video: Default::default(),
            labels: HashMap::new(),
            epoch: 0,
        }
    }
    fn upload(&mut self, idx: usize, p: Image) -> Result<()> {
        let (w, h) = (p.width as u32, p.height as u32);
        if self.video[idx]
            .as_ref()
            .is_none_or(|t| t.query().width != w || t.query().height != h)
        {
            self.video[idx] = Some(
                self.creator
                    .create_texture_streaming(Format::IYUV, w, h)
                    .map_err(err)?,
            );
        }
        let n = p.width * p.height;
        let (y, uv) = p.yuv.split_at(n);
        let (u, v) = uv.split_at(n / 4);
        self.video[idx]
            .as_mut()
            .unwrap()
            .update_yuv(None, y, p.width, u, p.width / 2, v, p.width / 2)
            .map_err(err)
    }
}
type Rgb = (u8, u8, u8);
const LIGHT: Rgb = (235, 244, 250);
const MUTED: Rgb = (143, 168, 185);
const MINT: Rgb = (62, 231, 192);
const RED: Rgb = (255, 105, 100);
const GOLD: Rgb = (255, 195, 91);
const INK: Rgb = (12, 23, 34);
const SLATE: Rgb = (23, 39, 54);
fn color(c: Rgb) -> Color {
    Color::RGB(c.0, c.1, c.2)
}
impl Dashboard {
    pub fn new(cfg: &Config) -> Result<Self> {
        let wheel: Wheel = toml::from_str(&std::fs::read_to_string(
            cfg.input.as_ref().context("missing input path")?,
        )?)?;
        wheel.check()?;
        let sdl = sdl2::init().map_err(err)?;
        let video = sdl.video().map_err(err)?;
        sdl2::hint::set("SDL_RENDER_SCALE_QUALITY", "linear");
        let window = video
            .window("远程驾驶  /  Rust Drive", 1280, 800)
            .position_centered()
            .resizable()
            .allow_highdpi()
            .build()?;
        let mut canvas = window.into_canvas().build()?;
        canvas.set_logical_size(1440, 900)?;
        let events = sdl.event_pump().map_err(err)?;
        let joystick = sdl
            .joystick()
            .ok()
            .and_then(|js| js.open(wheel.joystick_index).ok());
        if let Some(j) = &joystick {
            info!(
                name = j.name(),
                axes = j.num_axes(),
                "wheel available, press J to switch"
            )
        }
        let font = Font::from_bytes(
            include_bytes!("../assets/drive.otf") as &[u8],
            fontdue::FontSettings::default(),
        )
        .map_err(err)?;
        Ok(Self {
            _sdl: sdl,
            canvas,
            events,
            wheel,
            joystick,
            focused: true,
            using_wheel: false,
            name: cfg.car.clone(),
            font,
            stop_button: false,
        })
    }
    pub fn poll(&mut self, b: &mut Board, demo: bool) -> bool {
        use Keycode as K;
        for e in self.events.poll_iter() {
            match e {
                UiEvent::Quit { .. }
                | UiEvent::KeyDown {
                    keycode: Some(K::Escape),
                    ..
                } => return false,
                UiEvent::Window {
                    win_event: WindowEvent::FocusLost | WindowEvent::Minimized,
                    ..
                } => {
                    self.focused = false;
                    b.input.enabled = false;
                    b.request(Action::Release)
                }
                UiEvent::Window {
                    win_event: WindowEvent::FocusGained,
                    ..
                } => self.focused = true,
                UiEvent::JoyDeviceRemoved { .. } if self.using_wheel => {
                    b.input.enabled = false;
                    b.request(Action::Release);
                }
                UiEvent::KeyDown {
                    keycode: Some(key),
                    repeat: false,
                    ..
                } => match key {
                    K::G => b.request(Action::Acquire),
                    K::X => b.request(Action::Release),
                    K::E => b.request(Action::Stop),
                    K::T => b.request(Action::Reset),
                    K::J if b.lease == 0 => {
                        self.joystick = self
                            ._sdl
                            .joystick()
                            .ok()
                            .and_then(|js| js.open(self.wheel.joystick_index).ok());
                        self.using_wheel = !self.using_wheel && self.joystick.is_some()
                    }
                    K::R if b.status.speed_cms == 0 && b.lease != 0 => {
                        b.input.reverse = !b.input.reverse;
                        b.view = b.input.reverse as usize;
                    }
                    K::Num1 | K::Num2 | K::Num3 | K::Num4 if b.lease == 0 => {
                        b.view = match key {
                            K::Num1 => 0,
                            K::Num2 => 1,
                            K::Num3 => 2,
                            _ => 3,
                        };
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if demo {
            return true;
        }
        let reverse = b.input.reverse;
        let k = self.events.keyboard_state();
        let down = |code| k.is_scancode_pressed(code);
        b.input = if !self.focused {
            Input {
                reverse,
                ..Default::default()
            }
        } else if self.using_wheel {
            let pressed = self
                .joystick
                .as_ref()
                .and_then(|j| j.button(self.wheel.stop_button).ok())
                .unwrap_or(false);
            if pressed && !self.stop_button {
                b.request(Action::Stop)
            }
            self.stop_button = pressed;
            self.joystick
                .as_ref()
                .and_then(|j| self.wheel.sample(j, reverse))
                .unwrap_or(Input {
                    reverse,
                    ..Default::default()
                })
        } else {
            Input {
                enabled: down(Scancode::Space),
                steer: (down(Scancode::D) as i16 - down(Scancode::A) as i16) * 880,
                throttle: down(Scancode::W) as u16 * 820,
                brake: down(Scancode::S) as u16 * 1000,
                reverse,
            }
        };
        true
    }
    fn rect(&mut self, r: Rect, c: Rgb) -> Result<()> {
        self.canvas.set_draw_color(color(c));
        self.canvas.fill_rect(r).map_err(err)
    }
    fn label(
        &mut self,
        cache: &mut Cache,
        x: i32,
        y: i32,
        size: u16,
        c: Rgb,
        s: &str,
    ) -> Result<()> {
        let key = (s.to_owned(), size);
        if !cache.labels.contains_key(&key) {
            let px = size as f32;
            let width = s
                .chars()
                .map(|ch| self.font.metrics(ch, px).advance_width.ceil() as i32)
                .sum::<i32>()
                + 6;
            let height = i32::from(size) * 3 / 2 + 4;
            let mut pixels = vec![0u8; (width * height * 4) as usize];
            let mut pos = 1;
            for ch in s.chars() {
                let (m, bitmap) = self.font.rasterize(ch, px);
                for row in 0..m.height {
                    for col in 0..m.width {
                        let dx = pos + m.xmin + col as i32;
                        let dy = i32::from(size) - m.ymin - m.height as i32 + row as i32;
                        if dx < 0 || dy < 0 || dx >= width || dy >= height {
                            continue;
                        }
                        let i = ((dy * width + dx) * 4) as usize;
                        pixels[i..i + 4].copy_from_slice(&[
                            255,
                            255,
                            255,
                            bitmap[row * m.width + col],
                        ]);
                    }
                }
                pos += m.advance_width.ceil() as i32;
            }
            let mut t =
                cache
                    .creator
                    .create_texture_static(Format::RGBA32, width as u32, height as u32)?;
            t.update(None, &pixels, width as usize * 4)?;
            t.set_blend_mode(BlendMode::BLEND);
            if cache.labels.len() > 384 {
                cache.labels.clear();
            }
            cache.labels.insert(key.clone(), t);
        }
        let t = cache.labels.get_mut(&key).unwrap();
        t.set_color_mod(c.0, c.1, c.2);
        let q = t.query();
        self.canvas
            .copy(t, None, Rect::new(x, y, q.width, q.height))
            .map_err(err)
    }
    pub fn present(
        &mut self,
        cache: &mut Cache,
        h: &Hud,
        pics: [Option<Image>; 4],
        capture: Option<&str>,
    ) -> Result<()> {
        if cache.epoch != h.epoch {
            cache.video = Default::default();
            cache.epoch = h.epoch;
        }
        for (i, pic) in pics.into_iter().enumerate() {
            if let Some(pic) = pic {
                cache.upload(i, pic)?
            }
        }
        self.canvas.set_draw_color(color(INK));
        self.canvas.clear();
        let t = h.status;
        let (state, c) = if !h.live {
            ("连接中", GOLD)
        } else if h.waiting {
            ("急停请求", RED)
        } else {
            match t.mode {
                Mode::Driving if h.owns => ("驾驶中", MINT),
                Mode::Limited if h.owns => ("限速驾驶", GOLD),
                Mode::Stopping => ("安全停车", GOLD),
                Mode::Emergency => ("急停锁定", RED),
                Mode::Armed if h.owns => ("接管中", MINT),
                _ => ("监看模式", MUTED),
            }
        };
        self.rect(Rect::new(25, 24, 7, 30), MINT)?;
        self.label(cache, 46, 18, 30, LIGHT, "远程驾驶")?;
        self.label(
            cache,
            210,
            26,
            17,
            MUTED,
            &format!("{}    /    模拟车辆", self.name),
        )?;
        let (feedback, colour) = receipt(h);
        self.label(cache, 480, 27, 16, colour, &feedback)?;
        self.rect(Rect::new(1090, 16, 134, 45), SLATE)?;
        self.label(cache, 1113, 25, 19, c, state)?;
        self.rect(Rect::new(1262, 34, 10, 10), if h.live { MINT } else { RED })?;
        self.label(
            cache,
            1287,
            26,
            17,
            LIGHT,
            if h.live {
                "QUIC  在线"
            } else {
                "正在重连"
            },
        )?;
        let views = [
            Rect::new(24, 78, 1032, 581),
            Rect::new(1072, 78, 344, 193),
            Rect::new(1072, 272, 344, 193),
            Rect::new(1072, 466, 344, 193),
        ];
        let order = std::iter::once(h.view).chain((0..4).filter(|i| *i != h.view));
        for (slot, i) in order.enumerate() {
            let dst = views[slot];
            let ok = h.live && cache.video[i].is_some() && !h.stale[i];
            self.rect(dst, SLATE)?;
            if ok {
                self.canvas
                    .copy(cache.video[i].as_ref().unwrap(), None, dst)
                    .map_err(err)?;
            } else {
                let reason = if !h.live {
                    "等待连接"
                } else if i != usize::from(t.reverse) {
                    "画面暂停"
                } else {
                    "画面失效"
                };
                self.label(
                    cache,
                    dst.center().x - 47,
                    dst.center().y - 15,
                    21,
                    GOLD,
                    reason,
                )?;
            }
            let (x, y) = (dst.x() + 12, dst.y() + 12);
            self.rect(Rect::new(x, y, 92, 34), INK)?;
            self.rect(Rect::new(x, y, 4, 34), if ok { MINT } else { GOLD })?;
            self.label(
                cache,
                x + 12,
                y + 6,
                16,
                LIGHT,
                ["01  前视", "02  后视", "03  左视", "04  右视"][i],
            )?;
            if slot == 0 && ok {
                let q = cache.video[i].as_ref().unwrap().query();
                self.rect(Rect::new(844, 90, 200, 34), INK)?;
                self.label(
                    cache,
                    858,
                    96,
                    16,
                    LIGHT,
                    &format!("{} x {}   {} ms", q.width, q.height, h.age),
                )?;
            }
        }
        self.rect(Rect::new(24, 674, 1392, 98), SLATE)?;
        let speed = t.speed_cms as f32 * 0.036;
        let values = [
            (45, "车速  km/h", format!("{:.1}", speed), MINT),
            (
                230,
                "挡位",
                if t.reverse { "R".into() } else { "D".into() },
                LIGHT,
            ),
            (
                352,
                "限速  km/h",
                format!("{:.1}", t.limit_cms as f32 * 0.036),
                LIGHT,
            ),
            (
                556,
                "可用距离",
                format!("{:.1} m", t.distance_cm as f32 / 100.),
                LIGHT,
            ),
            (
                776,
                "网络往返",
                format!("{} ms", h.rtt),
                if h.rtt > 180 { GOLD } else { LIGHT },
            ),
            (991, "接收码率", format!("{} kbps", h.rate), LIGHT),
            (
                1240,
                "丢包率",
                format!("{:.1} %", h.loss as f32 / 10.),
                if h.loss > 30 { GOLD } else { LIGHT },
            ),
        ];
        for (x, title, value, col) in values {
            self.label(cache, x, 685, 16, MUTED, title)?;
            self.label(cache, x, 709, 34, col, if h.live { &value } else { "--" })?;
        }
        let tip = if !h.live {
            "车辆未连接，驾驶不可用"
        } else if h.preview {
            "网络受限，仅可监看"
        } else if h.busy {
            "接管失败，驾驶权已被占用"
        } else if matches!(t.mode, Mode::Stopping | Mode::Emergency) {
            "停车后按 T 复位，再手动接管"
        } else if t.tier < 2 {
            "网络受限，仅可监看"
        } else if h.owns {
            "松开使能即停车    R  静止换挡    X  释放"
        } else if h.enabled {
            "使能已按下，按 G 接管"
        } else {
            "按住使能并按 G 接管"
        };
        self.label(cache, 26, 789, 20, if h.live { LIGHT } else { GOLD }, tip)?;
        let keys = if self.using_wheel {
            "方向盘模式    按钮使能    J  切换键盘"
        } else {
            "空格  使能     W / S  油门与制动     A / D  转向     J  方向盘"
        };
        self.label(cache, 26, 841, 17, MUTED, keys)?;
        self.label(cache, 764, 842, 16, MUTED, "1 - 4  监看切换      ESC  退出")?;
        self.rect(Rect::new(1197, 797, 219, 69), (95, 35, 46))?;
        self.label(cache, 1228, 815, 23, (255, 173, 167), "E   紧急停车")?;
        if let Some(path) = capture {
            let (w, h) = self.canvas.output_size().map_err(err)?;
            let mut data = self.canvas.read_pixels(None, Format::RGB24).map_err(err)?;
            let surface = sdl2::surface::Surface::from_data(&mut data, w, h, w * 3, Format::RGB24)
                .map_err(err)?;
            surface.save_bmp(path).map_err(err)?;
        }
        self.canvas.present();
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn axis_calibration() {
        let w: Wheel = toml::from_str(include_str!("../../../configs/wheel.toml")).unwrap();
        w.check().unwrap();
        assert_eq!(w.normalize(-32768, 0, 32767, 80, true), 0);
        assert_eq!(w.normalize(32767, 0, -32768, -32768, false), 1000);
        assert_eq!(w.normalize(32767, 0, -32768, 32767, false), 0);
    }
}
