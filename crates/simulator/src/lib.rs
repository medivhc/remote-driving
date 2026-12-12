//! A closed virtual test yard. Heading zero faces +Z, X points right.
use media::{CameraSource, YUVBuffer};
use protocol::Input;
use std::f32::consts::{FRAC_PI_2, PI};
const WALL_X: f32 = 14.;
const WALL_Z: f32 = 150.;
pub trait VehicleAdapter {
    fn advance(&mut self, command: Input, limit_mps: f32, dt: f32);
    fn clearance(&self) -> f32;
}
#[derive(Default, Clone, Copy)]
pub struct Car {
    pub x: f32,
    pub z: f32,
    pub yaw: f32,
    pub speed: f32,
    pub reverse: bool,
    pub steer: f32,
}
fn ray(x: f32, z: f32, dx: f32, dz: f32) -> (f32, bool) {
    let tx = if dx.abs() < 1e-5 {
        1e6
    } else {
        (WALL_X.copysign(dx) - x) / dx
    };
    let tz = if dz.abs() < 1e-5 {
        1e6
    } else {
        (WALL_Z.copysign(dz) - z) / dz
    };
    (tx.min(tz), tx < tz)
}
impl VehicleAdapter for Car {
    fn advance(&mut self, c: Input, limit: f32, dt: f32) {
        if self.speed < 0.001 {
            self.reverse = c.reverse;
        }
        let brake = if !c.enabled || self.speed > limit + 0.001 {
            1.
        } else {
            c.brake as f32 / 1000.
        };
        let acc = if brake > 0. {
            -3. * brake
        } else {
            c.throttle as f32 * 0.002 - 0.12
        };
        self.speed = (self.speed + acc * dt).max(0.);
        if acc >= 0. {
            self.speed = self.speed.min(limit)
        }
        let d = self.speed * dt * if self.reverse { -1. } else { 1. };
        self.steer += (c.steer as f32 * 0.00055 - self.steer).clamp(-dt, dt);
        self.yaw += d * self.steer.tan() / 2.6;
        self.x = (self.x + d * self.yaw.sin()).clamp(-WALL_X + 0.5, WALL_X - 0.5);
        self.z = (self.z + d * self.yaw.cos()).clamp(-WALL_Z + 0.5, WALL_Z - 0.5);
    }
    fn clearance(&self) -> f32 {
        let dir = if self.reverse { -1. } else { 1. };
        let (dx, dz) = self.yaw.sin_cos();
        (ray(self.x, self.z, dx * dir, dz * dir).0 - 1.5).max(0.)
    }
}
// Limited-range BT.601 YUV. Draw straight to planar I420 without RGB conversion.
type Color = (u8, u8, u8);
struct Surface {
    w: usize,
    h: usize,
    pixels: Vec<u8>,
}
impl Surface {
    #[inline(always)]
    fn dot(&mut self, x: usize, y: usize, c: Color) {
        let n = self.w * self.h;
        self.pixels[y * self.w + x] = c.0;
        if (x | y) & 1 == 0 {
            let p = y / 2 * (self.w / 2) + x / 2;
            self.pixels[n + p] = c.1;
            self.pixels[n + n / 4 + p] = c.2;
        }
    }
}
const WHITE: Color = (228, 127, 126);
const YELLOW: Color = (196, 46, 154);
const ORANGE: Color = (133, 67, 205);
const NAVY: Color = (53, 145, 115);
const TEAL: Color = (115, 135, 70);
impl CameraSource for Car {
    fn capture(&self, camera: u8, w: usize, h: usize) -> YUVBuffer {
        let mut s = Surface {
            w,
            h,
            pixels: vec![0; w * h * 3 / 2],
        };
        let yaw = self.yaw + [0., PI, -FRAC_PI_2, FRAC_PI_2][camera as usize];
        let (sin, cos) = yaw.sin_cos();
        let x0 = self.x + sin * 0.45;
        let z0 = self.z + cos * 0.45;
        let f = w as f32 * 0.56;
        let horizon = h as f32 * 0.44;
        let eye = 1.55;
        for y in 0..h {
            if (y as f32) <= horizon {
                let t = (y as f32 / horizon * 85.) as u8;
                for x in 0..w {
                    s.dot(x, y, (125 + t, 177 - t / 2, 94 + t / 3));
                }
                continue;
            }
            let depth = f * eye / (y as f32 - horizon);
            let step = depth / f;
            let mut xx = x0 + depth * sin - w as f32 * 0.5 * step * cos;
            let mut zz = z0 + depth * cos + w as f32 * 0.5 * step * sin;
            for x in 0..w {
                let ax = xx.abs();
                let stripe = (zz + 300.) as i32 % 7;
                let road = if ax < 5.1 {
                    if (ax - 4.88).abs() < 0.09
                        || ((ax - 2.55).abs() < 0.065 && stripe < 4)
                        || ((zz - 105.).abs() < 1.8 && ((xx + 9.) * 2.) as i32 % 2 == 0)
                    {
                        WHITE
                    } else if (zz - 100.).abs() < 0.14 {
                        YELLOW
                    } else if (ax - 0.88).abs() < 0.17 {
                        (67, 131, 126)
                    } else {
                        (73, 131, 126)
                    }
                } else if ax < 5.45 {
                    if stripe < 3 { YELLOW } else { NAVY }
                } else if ax < 7.4 {
                    if stripe == 0 {
                        (130, 125, 128)
                    } else {
                        (162, 127, 129)
                    }
                } else if ax < 9.4 {
                    if stripe < 3 {
                        (114, 99, 104)
                    } else {
                        (121, 99, 104)
                    }
                } else if stripe == 0 {
                    (129, 127, 128)
                } else {
                    (140, 126, 128)
                };
                s.dot(x, y, road);
                xx += cos * step;
                zz -= sin * step;
            }
        }
        // Perspective wall intersection for every column. Repeating service bays have
        // recessed doors, lintels, glass windows, contrasting rails and bumper markings.
        for x in 0..w {
            let u = (x as f32 - w as f32 * 0.5) / f;
            let (dx, dz) = (sin + u * cos, cos - u * sin);
            let (d, side) = ray(x0, z0, dx, dz);
            if d < 0.01 {
                continue;
            }
            let along = if side { z0 + d * dz } else { x0 + d * dx };
            let local = (along + 300.).rem_euclid(15.);
            let bay = ((along + 300.) / 15.).floor() as i32;
            let height = if side {
                if bay % 4 == 0 { 6.8 } else { 5.6 }
            } else {
                2.2
            };
            let top = (horizon - (height - eye) * f / d).max(0.) as usize;
            let bot = ((horizon + eye * f / d) as usize + 1).min(h);
            let accent = if !side || bay % 3 == 0 {
                ORANGE
            } else if dx < 0. {
                TEAL
            } else {
                (93, 176, 98)
            };
            for y in top..bot {
                let z = eye + (horizon - y as f32) * d / f;
                let color = if !side {
                    if z > 1.8 {
                        ORANGE
                    } else if (along + z + 40.) as i32 % 2 == 0 {
                        YELLOW
                    } else {
                        NAVY
                    }
                } else if z > height - 0.25 || z < 0.4 {
                    NAVY
                } else if z > height - 0.75 || local < 0.45 {
                    accent
                } else if (1.4..7.6).contains(&local) && z < 3.9 {
                    if (z * 4.).fract() < 0.15 {
                        (103, 134, 122)
                    } else if (1.8..2.5).contains(&z) && local.fract() > 0.12 {
                        NAVY
                    } else {
                        (142, 135, 123)
                    }
                } else if (8.4..14.4).contains(&local) && (1.4..3.7).contains(&z) {
                    if local.fract() < 0.08 || (z - 2.5).abs() < 0.06 {
                        WHITE
                    } else {
                        (78, 152, 108)
                    }
                } else if z < 0.6 {
                    YELLOW
                } else {
                    (194, 131, 125)
                };
                s.dot(x, y, color);
            }
        }
        // Delineator posts in the grass strip, painted far-to-near.
        let mut posts = vec![];
        for ix in [-1., 1.] {
            for iz in -18..=18 {
                let (rx, rz) = (ix * 7.8 - x0, iz as f32 * 8. - z0);
                let depth = rx * sin + rz * cos;
                let side = rx * cos - rz * sin;
                if depth > 0.25 && side.abs() < depth {
                    posts.push((depth, side));
                }
            }
        }
        posts.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (depth, side) in posts {
            let mid = w as f32 * 0.5 + f * side / depth;
            let half = (0.095 * f / depth).max(1.);
            let start = (mid - half).max(0.) as usize;
            let end = ((mid + half) as usize).min(w);
            for y in (horizon + (eye - 1.25) * f / depth) as usize
                ..((horizon + eye * f / depth) as usize).min(h)
            {
                let elevation = eye + (horizon - y as f32) * depth / f;
                for x in start..end {
                    s.dot(
                        x,
                        y,
                        if elevation > 1.0 {
                            ORANGE
                        } else if elevation > 0.76 {
                            NAVY
                        } else {
                            WHITE
                        },
                    )
                }
            }
        }
        YUVBuffer::from_vec(s.pixels, w, h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn move_and_stop() {
        let mut c = Car::default();
        for _ in 0..500 {
            c.advance(
                Input {
                    enabled: true,
                    throttle: 1000,
                    ..Default::default()
                },
                5.,
                0.01,
            )
        }
        assert!(c.z > 10. && c.speed <= 5.);
        for _ in 0..170 {
            c.advance(Input::default(), 0., 0.01)
        }
        assert_eq!(c.speed, 0.);
        c.advance(
            Input {
                enabled: true,
                reverse: true,
                throttle: 1000,
                ..Default::default()
            },
            2.,
            0.1,
        );
        assert!(c.reverse);
    }
}
