//! Title snow particle layer (`task::Snow` visual model).
//!
//! The title task owns 550 particle records (250 mixed, 120 medium, 180
//! small), each using one of three snowflake frames in the `snow` 216x70
//! sprite sheet (three 70x70 cells). Particle motion and the oscillation fields
//! come from `0x1402DB230` / `0x1402DB5E0`; the sprite source rectangle and
//! alpha classes come from `0x1402DBB00`.

use std::sync::Arc;

use crate::cz::Image;
use crate::scene::canvas::Canvas;

const SCREEN_WIDTH: f32 = 1920.0;
const SCREEN_HEIGHT: f32 = 1080.0;
const CELL: f32 = 70.0;
const WAVE_PERIOD_MS: f64 = 10_000.0;
const WAVE_AMPLITUDE: f32 = 4.0;
const DEFAULT_PARTICLES: usize = 550;
const SNOW_TINT: [f32; 3] = [200.0, 195.0, 190.0];

#[derive(Clone)]
struct Flake {
    active: bool,
    kind: u8,
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    speed: f32,
    min_size: f32,
    max_size: f32,
    size: f32,
    angle: f32,
    wave_cos: f32,
    wave_sin: f32,
    spawn_ms: f64,
    draw_x: f32,
    draw_y: f32,
    draw_size: f32,
    src_x: u32,
    src_y: u32,
    crop: u32,
}

impl Flake {
    fn empty() -> Self {
        Self {
            active: false,
            kind: 0,
            x: 0.0,
            y: 0.0,
            vx: 0.0,
            vy: 0.0,
            speed: 1.0,
            min_size: 0.3,
            max_size: 1.0,
            size: 0.5,
            angle: 0.0,
            wave_cos: 1.0,
            wave_sin: 0.0,
            spawn_ms: 0.0,
            draw_x: 0.0,
            draw_y: 0.0,
            draw_size: 1.0,
            src_x: 0,
            src_y: 0,
            crop: 70,
        }
    }

    fn type_factor(&self) -> f32 {
        match self.kind {
            0 => 0.4,
            1 => 0.6,
            _ => 1.0,
        }
    }

    fn frame(&self) -> (u32, u32, u32) {
        let crop = match self.kind {
            0 => 70.0,
            1 => 40.0,
            _ => 16.0,
        };
        let pad = (CELL - crop) * 0.5;
        let src_x = CELL * f32::from(self.kind) + pad;
        (src_x.round() as u32, pad.round() as u32, crop as u32)
    }

    fn configure_sprite(&mut self) {
        let (src_x, src_y, crop) = self.frame();
        self.src_x = src_x;
        self.src_y = src_y;
        self.crop = crop;
    }

    fn set_angle(&mut self, degrees: f32) {
        let angle = degrees * std::f32::consts::PI / 180.0;
        self.angle = angle;
        let speed = self.size * self.speed;
        self.vx = angle.cos() * speed;
        self.vy = angle.sin() * -speed;
        let wave_angle = angle + std::f32::consts::FRAC_PI_2;
        self.wave_cos = wave_angle.cos();
        self.wave_sin = wave_angle.sin();
    }

    fn reset_initial(&mut self, rng: &mut Mt19937, size_min: f32, size_max: f32, speed_c: f32, now: f64) {
        self.active = true;
        self.size = size_min + (size_max - size_min) * (rng.next_f32());
        self.min_size = size_min;
        self.max_size = size_max;
        // The original stores 36000 / speed as the per-unit velocity scale.
        self.speed = 36_000.0 / speed_c;
        self.x = (rng.next_u32() % 1921) as f32;
        self.y = (rng.next_u32() % 1081) as f32;
        let degrees = 260.0 + (rng.next_u32() % 20) as f32;
        self.configure_sprite();
        self.set_angle(degrees);
        self.spawn_ms = now;
        self.update_draw();
    }

    fn respawn(&mut self, rng: &mut Mt19937, now: f64) {
        let pick = rng.next_u32() % 3000;
        let degrees = if pick >= 1920 {
            self.y = (pick - 1920) as f32;
            self.x = SCREEN_WIDTH + 70.0;
            260.0 + (rng.next_u32() % 20) as f32
        } else {
            self.y = -70.0;
            self.x = pick as f32;
            280.0 - (rng.next_u32() % 20) as f32
        };
        let lower = (self.min_size * 1000.0) as i32;
        let upper = (self.max_size * 1000.0) as i32;
        let span = (upper - lower).max(0) as u32 + 1;
        self.size = (lower as u32 + rng.next_u32() % span) as f32 / 1000.0;
        self.configure_sprite();
        self.set_angle(degrees);
        self.spawn_ms = now;
        self.active = true;
        self.update_draw();
    }

    fn wave(&self, now: f64) -> f32 {
        let phase = (now - self.spawn_ms) * 2.0 * std::f64::consts::PI / WAVE_PERIOD_MS;
        (phase.sin() as f32) * WAVE_AMPLITUDE * self.size
    }

    fn update_draw(&mut self) {
        let half_drop = self.size * CELL * self.type_factor() * 0.5;
        let x = self.x - half_drop;
        let y = self.y - half_drop;
        let width = self.size * self.type_factor() * self.crop as f32;
        self.draw_x = x + width * 0.5;
        self.draw_y = y + width * 0.5;
        self.draw_size = width;
    }

    fn advance(&mut self, now: f64, dt: f64, rng: &mut Mt19937) {
        if !self.active {
            return;
        }
        self.x += self.vx * dt as f32;
        self.y += self.vy * dt as f32;
        let half_drop = self.size * CELL * self.type_factor() * 0.5;
        let bottom = self.y - half_drop;
        if (self.vy <= 0.0 && bottom < 0.0) || (self.vy > 0.0 && bottom >= SCREEN_HEIGHT) {
            self.respawn(rng, now);
            return;
        }
        let wave = self.wave(now);
        let x = self.x - half_drop + wave * self.wave_cos;
        let y = self.y - half_drop + wave * self.wave_sin;
        let width = self.size * self.type_factor() * self.crop as f32;
        self.draw_x = x + width * 0.5;
        self.draw_y = y + width * 0.5;
        self.draw_size = width;
    }
}

/// Deterministic MT19937 implementation matching the engine's distribution
/// shape; the oracle can later supply a captured seed.
pub struct Mt19937 {
    state: [u32; 624],
    index: usize,
}

impl Mt19937 {
    pub fn new(seed: u32) -> Self {
        let mut state = [0u32; 624];
        state[0] = seed;
        for index in 1..624 {
            state[index] = 69_069u32.wrapping_mul(state[index - 1]);
        }
        let mut rng = Self { state, index: 624 };
        rng.twist();
        rng
    }

    fn twist(&mut self) {
        for index in 0..624 {
            let next = (index + 1) % 624;
            let value = (self.state[index] & 0x7fff_ffff)
                | (self.state[next] & 0x8000_0000);
            let mut twisted = self.state[(index + 397) % 624] ^ (value >> 1);
            if value & 1 != 0 {
                twisted ^= 0x9908_b0df;
            }
            self.state[index] = twisted;
        }
        self.index = 0;
    }

    pub fn next_u32(&mut self) -> u32 {
        if self.index >= 624 {
            self.twist();
        }
        let mut value = self.state[self.index];
        self.index += 1;
        value ^= value >> 11;
        value ^= (value << 7) & 0x9d2c_5680;
        value ^= (value << 15) & 0xefc6_0000;
        value ^= value >> 18;
        value
    }

    fn next_f32(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / 16_777_216.0
    }
}

/// Live snow particle collection for a screen.
pub struct SnowSystem {
    flakes: Vec<Flake>,
    rng: Mt19937,
    started: bool,
    last_ms: f64,
}

impl Default for SnowSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl SnowSystem {
    pub fn new() -> Self {
        let seed = std::env::var("SHINKI_LUCA_SNOW_SEED")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0x1234_5678);
        Self::with_seed(seed)
    }

    /// Build a snow layer with an explicit deterministic MT19937 seed.
    pub fn with_seed(seed: u32) -> Self {
        Self {
            flakes: Vec::new(),
            rng: Mt19937::new(seed),
            started: false,
            last_ms: 0.0,
        }
    }

    fn initialize(&mut self, now: f64) {
        if self.started {
            return;
        }
        self.started = true;
        self.last_ms = now;
        self.flakes = (0..DEFAULT_PARTICLES)
            .map(|_| Flake::empty())
            .collect();
        for index in 0..self.flakes.len() {
            let (kind, speed, min_size, max_size) = if index < 250 {
                let mut kind = (self.rng.next_u32() % 3) as u8;
                let mut speed = 12_500.0f32;
                if kind == 0 {
                    let pick = self.rng.next_u32() % 6;
                    kind = (pick & 2) as u8;
                    if pick == 0 {
                        kind = 0;
                    }
                }
                if kind == 1 {
                    kind = ((self.rng.next_u32() % 2) + 1) as u8;
                    speed = 17_000.0;
                }
                if kind == 2 {
                    speed = 25_000.0;
                }
                let (min_size, max_size) = if kind == 0 { (0.3, 1.0) } else { (0.6, 1.0) };
                (kind, speed, min_size, max_size)
            } else if index < 370 {
                (1, 19_000.0, 0.4, 0.8)
            } else {
                (2, 27_000.0, 0.5, 0.7)
            };
            let flake = &mut self.flakes[index];
            flake.kind = kind;
            flake.reset_initial(&mut self.rng, min_size, max_size, speed, now);
        }
    }

    /// Advance by one deterministic 60 Hz render step.
    pub fn advance_frame(&mut self) {
        let next = self.last_ms + 1000.0 / 60.0;
        self.advance(next);
    }

    /// Advance the particle system to `elapsed_ms` since the title entered.
    pub fn advance(&mut self, elapsed_ms: f64) {
        self.initialize(elapsed_ms);
        let dt = (elapsed_ms - self.last_ms).max(0.0);
        self.last_ms = elapsed_ms;
        if dt <= 0.0 {
            return;
        }
        for flake in &mut self.flakes {
            flake.advance(elapsed_ms, dt, &mut self.rng);
        }
    }

    /// Draw the currently active snowflakes over the canvas.
    pub fn draw(&self, canvas: &mut Canvas, sheet: &Arc<Image>) {
        if !self.started || sheet.width < 216 || sheet.height < 70 {
            return;
        }
        for flake in &self.flakes {
            if !flake.active || flake.draw_size < 1.0 {
                continue;
            }
            let size = flake.draw_size.round().max(1.0) as i32;
            let x0 = flake.draw_x.round() as i32;
            let y0 = flake.draw_y.round() as i32;
            let base_alpha = if flake.kind > 1 { 255.0 } else { 220.0 } / 255.0;
            draw_sprite(
                canvas,
                sheet,
                flake.src_x,
                flake.src_y,
                flake.crop,
                x0,
                y0,
                size,
                base_alpha,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sprite(
    canvas: &mut Canvas,
    sheet: &Image,
    src_x: u32,
    src_y: u32,
    crop: u32,
    dest_x: i32,
    dest_y: i32,
    dest_size: i32,
    alpha: f32,
) {
    let image_width = sheet.width as usize;
    let image_height = sheet.height as usize;
    if image_width == 0
        || image_height == 0
        || sheet.pixels.len() < image_width * image_height * 4
        || crop == 0
        || dest_size <= 0
    {
        return;
    }
    let scale = crop as f32 / dest_size as f32;
    let min_x = src_x as usize;
    let max_x = (src_x as usize + crop as usize - 1).min(image_width - 1);
    let min_y = src_y as usize;
    let max_y = (src_y as usize + crop as usize - 1).min(image_height - 1);
    for row in 0..dest_size {
        let target_y = dest_y + row;
        if target_y < 0 || target_y >= canvas.height as i32 {
            continue;
        }
        let sy = src_y as f32 + (row as f32 + 0.5) * scale - 0.5;
        let y0 = (sy.floor() as i32).clamp(min_y as i32, max_y as i32) as usize;
        let y1 = (y0 + 1).min(max_y);
        let fy = (sy - y0 as f32).clamp(0.0, 1.0);
        for column in 0..dest_size {
            let target_x = dest_x + column;
            if target_x < 0 || target_x >= canvas.width as i32 {
                continue;
            }
            let sx = src_x as f32 + (column as f32 + 0.5) * scale - 0.5;
            let x0 = (sx.floor() as i32).clamp(min_x as i32, max_x as i32) as usize;
            let x1 = (x0 + 1).min(max_x);
            let fx = (sx - x0 as f32).clamp(0.0, 1.0);
            let mut out = [0u8; 4];
            for channel in 0..4 {
                let sample = |px: usize, py: usize| -> f32 {
                    sheet.pixels[(py * image_width + px) * 4 + channel] as f32
                };
                let top = sample(x0, y0) * (1.0 - fx) + sample(x1, y0) * fx;
                let bottom = sample(x0, y1) * (1.0 - fx) + sample(x1, y1) * fx;
                out[channel] = (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
            }
            if out[3] == 0 {
                continue;
            }
            for (channel, tint) in SNOW_TINT.iter().enumerate() {
                out[channel] = (f32::from(out[channel]) * *tint / 255.0).round() as u8;
            }
            let scaled_alpha = (f32::from(out[3]) * alpha).round().clamp(0.0, 255.0) as u8;
            canvas.blend_pixel(target_x, target_y, [out[0], out[1], out[2], scaled_alpha]);
        }
    }
}
