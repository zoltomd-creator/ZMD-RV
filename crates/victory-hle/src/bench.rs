//! Automated multi-location benchmark runner, scripted gamepad input, and
//! live coordinate bookmarker (`VICTORY_BENCH`, `VICTORY_BENCH_COORDS`).
//!
//! All game-memory operations run on the game's own update / task queue 4
//! (the same mechanism as `title_cheats`), guarded by code-byte verification
//! (`victory_loader::same_code`) and `ReadProcessMemory` probes (`peek`).
//!
//! - `VICTORY_BENCH=<path.toml>` or `VICTORY_BENCH=builtin:smoke`: runs a
//!   repeatable sequence of steps (`wait_world`, `press`, `hold`, `env`,
//!   `teleport`, `measure`, `wait`, `exit`) or `[[spot]]` bookmarks.
//! - `VICTORY_BENCH_COORDS=1`: logs the player's world coordinates every 5 s
//!   and bookmarks the current position to `%LOCALAPPDATA%\ReVIctory\bench_bookmarks.toml`
//!   whenever `F9` is pressed.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(all(windows, target_arch = "x86_64"))]
use crate::title_settings::peek;

// ---------------------------------------------------------------------------
// Gamepad button bitmask (matches `modules::gameinput`)
// ---------------------------------------------------------------------------

pub(crate) const BTN_MENU: u32 = 0x1;
pub(crate) const BTN_VIEW: u32 = 0x2;
pub(crate) const BTN_A: u32 = 0x4;
pub(crate) const BTN_B: u32 = 0x8;
pub(crate) const BTN_X: u32 = 0x10;
pub(crate) const BTN_Y: u32 = 0x20;
pub(crate) const BTN_UP: u32 = 0x40;
pub(crate) const BTN_DOWN: u32 = 0x80;
pub(crate) const BTN_LEFT: u32 = 0x100;
pub(crate) const BTN_RIGHT: u32 = 0x200;
pub(crate) const BTN_LEFT_SHOULDER: u32 = 0x400;
pub(crate) const BTN_RIGHT_SHOULDER: u32 = 0x800;
pub(crate) const BTN_LEFT_STICK: u32 = 0x1000;
pub(crate) const BTN_RIGHT_STICK: u32 = 0x2000;

/// Synthetic gamepad state injected into `gameinput` while a benchmark step
/// holds buttons, sticks, or triggers.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BenchPad {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_x: f32,
    pub left_y: f32,
    pub right_x: f32,
    pub right_y: f32,
}

impl BenchPad {
    pub fn is_active(&self) -> bool {
        self.buttons != 0
            || self.left_trigger != 0.0
            || self.right_trigger != 0.0
            || self.left_x != 0.0
            || self.left_y != 0.0
            || self.right_x != 0.0
            || self.right_y != 0.0
    }
}

/// Fast atomic gate so `gameinput::Hub::poll` costs one relaxed load when no
/// benchmark input is active.
static PAD_ACTIVE: AtomicBool = AtomicBool::new(false);
static PAD_STATE: Mutex<BenchPad> = Mutex::new(BenchPad {
    buttons: 0,
    left_trigger: 0.0,
    right_trigger: 0.0,
    left_x: 0.0,
    left_y: 0.0,
    right_x: 0.0,
    right_y: 0.0,
});

/// Returns the current synthetic gamepad input, or `None` when idle/inactive.
#[inline]
pub(crate) fn pad_state() -> Option<BenchPad> {
    if !PAD_ACTIVE.load(Relaxed) {
        return None;
    }
    let state = *PAD_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.is_active().then_some(state)
}

fn set_pad_state(pad: BenchPad) {
    let active = pad.is_active();
    *PAD_STATE.lock().unwrap_or_else(|e| e.into_inner()) = pad;
    PAD_ACTIVE.store(active, Relaxed);
}

fn clear_pad_state() {
    set_pad_state(BenchPad::default());
}

/// Maps a human button name (case-insensitive) to its GameInput bit.
pub fn parse_button(name: &str) -> Option<u32> {
    match name.trim().to_ascii_uppercase().as_str() {
        "MENU" | "START" => Some(BTN_MENU),
        "VIEW" | "BACK" | "SELECT" => Some(BTN_VIEW),
        "A" => Some(BTN_A),
        "B" => Some(BTN_B),
        "X" => Some(BTN_X),
        "Y" => Some(BTN_Y),
        "UP" | "DPAD_UP" => Some(BTN_UP),
        "DOWN" | "DPAD_DOWN" => Some(BTN_DOWN),
        "LEFT" | "DPAD_LEFT" => Some(BTN_LEFT),
        "RIGHT" | "DPAD_RIGHT" => Some(BTN_RIGHT),
        "LB" | "L1" | "LEFT_SHOULDER" => Some(BTN_LEFT_SHOULDER),
        "RB" | "R1" | "RIGHT_SHOULDER" => Some(BTN_RIGHT_SHOULDER),
        "LS" | "L3" | "LEFT_STICK" => Some(BTN_LEFT_STICK),
        "RS" | "R3" | "RIGHT_STICK" => Some(BTN_RIGHT_STICK),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Sector-packed world coordinates & Mat34 math (pure, cross-platform tested)
// ---------------------------------------------------------------------------

/// RAGE packed sector position (`CEntity + 0x70`):
/// `[lx: f32, ly: f32, world_z: f32, packed_sx_sy: u32]` where
/// `world_x = (sx as f32) * 32.0 + lx`, `world_y = (sy as f32) * 32.0 + ly`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldPos {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub heading_deg: f32,
}

/// Packs `(world_x, world_y, world_z)` into the 16-byte sector format the
/// engine expects in column 3 of `Mat34` (`vroundps(..., 3)` truncation toward zero).
pub fn pack_sector_pos(x: f32, y: f32, z: f32) -> [f32; 4] {
    let sx = (x / 32.0).trunc().clamp(i16::MIN as f32, i16::MAX as f32) as i32 as i16;
    let sy = (y / 32.0).trunc().clamp(i16::MIN as f32, i16::MAX as f32) as i32 as i16;
    let lx = x - f32::from(sx) * 32.0;
    let ly = y - f32::from(sy) * 32.0;
    let sector_bits = u32::from(sx as u16) | (u32::from(sy as u16) << 16);
    [lx, ly, z, f32::from_bits(sector_bits)]
}

/// Unpacks the 16-byte sector position (`CEntity + 0x70`) to world coordinates.
pub fn unpack_sector_pos(raw: [f32; 4]) -> (f32, f32, f32) {
    let bits = raw[3].to_bits();
    let sx = (bits & 0xffff) as u16 as i16;
    let sy = (bits >> 16) as u16 as i16;
    let x = f32::from(sx) * 32.0 + raw[0];
    let y = f32::from(sy) * 32.0 + raw[1];
    (x, y, raw[2])
}

/// Extracts heading in `[0, 360)` degrees from a `CEntity` forward vector (`+0x50`).
/// 0° = +Y (North), 90° = -X (West), 180° = -Y (South), 270° = +X (East).
pub fn heading_from_forward(fx: f32, fy: f32) -> f32 {
    if fx == 0.0 && fy == 0.0 {
        return 0.0;
    }
    (-fx).atan2(fy).to_degrees().rem_euclid(360.0)
}

/// Computes `(end_x, end_y)` moved `distance` meters forward along `heading_deg`.
pub fn forward_endpoint(x: f32, y: f32, heading_deg: f32, distance: f32) -> (f32, f32) {
    let (s, c) = heading_deg.to_radians().sin_cos();
    (x - s * distance, y + c * distance)
}

/// Linearly interpolates between two 3D points for `t` clamped to `[0, 1]`.
pub fn lerp_pos(start: (f32, f32, f32), end: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    let t = t.clamp(0.0, 1.0);
    (
        start.0 + (end.0 - start.0) * t,
        start.1 + (end.1 - start.1) * t,
        start.2 + (end.2 - start.2) * t,
    )
}

/// 16-byte aligned 3x4 transform matrix (`Mat34V`) passed to `CEntity::SetMatrix` (`vtable + 0x170`).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mat34 {
    pub cols: [[f32; 4]; 4],
}

impl Mat34 {
    /// Builds a teleport matrix preserving the entity's existing `.w` lanes in
    /// columns 0..3 (which carry engine metadata in RAGE `Mat34V`).
    pub fn for_teleport(existing: &Mat34, x: f32, y: f32, z: f32, heading_deg: Option<f32>) -> Self {
        let mut out = *existing;
        if let Some(deg) = heading_deg {
            let rad = deg.to_radians();
            let (s, c) = rad.sin_cos();
            out.cols[0] = [c, s, 0.0, existing.cols[0][3]];
            out.cols[1] = [-s, c, 0.0, existing.cols[1][3]];
            out.cols[2] = [0.0, 0.0, 1.0, existing.cols[2][3]];
        }
        out.cols[3] = pack_sector_pos(x, y, z);
        out
    }
}

// ---------------------------------------------------------------------------
// Script configuration & lightweight TOML-subset parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct BenchConfig {
    pub auto_enter_world: bool,
    pub world_timeout_s: f64,
    /// Seconds to wait after `PLAYER_PED` spawns at a real map coordinate
    /// (ignoring placeholder `(0, 0)`) for the post-load camera/world-intro
    /// vignette to finish handing over control (default 16 s).
    pub world_settle_s: f64,
    pub settle_s: f64,
    pub measure_s: f64,
    /// Duration (seconds) of the per-spot noclip streaming cruise after each
    /// saved `[[spot]]`'s idle measurement (`0` disables per-spot cruise; default 15 s).
    pub cruise_s: f64,
    /// Speed (m/s) of the per-spot noclip cruise (default 30.0 m/s ≈ 67 mph).
    pub cruise_speed: f32,
    /// Lift (meters) added during the per-spot noclip cruise (default 8.0 m).
    pub cruise_z_offset: f32,
    /// If true and 2+ `[[spot]]` entries exist, glide point-to-point between
    /// consecutive spots instead of gliding forward along each spot's heading.
    pub glide_between: bool,
    pub hour: Option<u32>,
    pub minute: Option<u32>,
    pub weather: Option<u32>,
    /// Exit vehicle (`Y`) before teleporting if the player is inside one.
    pub exit_vehicle: bool,
    /// Push left stick forward (`ly = 1.0`) for this many seconds before the
    /// first teleport (and on retry) to break out of spawn leaning/sitting scenarios.
    pub free_move_s: f64,
    pub auto_exit: bool,
    pub steps: Vec<Step>,
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self {
            auto_enter_world: true,
            world_timeout_s: 180.0,
            world_settle_s: 16.0,
            settle_s: 6.0,
            measure_s: 12.0,
            cruise_s: 15.0,
            cruise_speed: 30.0,
            cruise_z_offset: 8.0,
            glide_between: false,
            hour: Some(12),
            minute: Some(0),
            weather: Some(0),
            exit_vehicle: true,
            free_move_s: 1.0,
            auto_exit: true,
            steps: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    WaitWorld {
        press_a: bool,
        timeout_s: f64,
        settle_s: f64,
    },
    /// Exits any vehicle (`Y`) and nudges the left stick forward (`ly = 1.0`)
    /// so the player breaks out of leaning/sitting/vehicle spawn scenarios
    /// before teleporting.
    FreePlayer {
        exit_vehicle: bool,
        nudge_s: f64,
    },
    Wait {
        seconds: f64,
    },
    Press {
        buttons: u32,
        hold_ms: u64,
        after_ms: u64,
        repeat: u32,
    },
    Hold {
        name: String,
        pad: BenchPad,
        seconds: f64,
    },
    Env {
        hour: Option<u32>,
        minute: u32,
        weather: Option<u32>,
    },
    Teleport {
        name: String,
        x: f32,
        y: f32,
        z: f32,
        heading: Option<f32>,
        exit_vehicle: bool,
        nudge_s: f64,
    },
    /// Smoothly noclips the player across the world every frame at a steady
    /// speed to simulate driving/streaming without traffic or collisions.
    Glide {
        name: String,
        /// Optional explicit start position (defaults to current player pose).
        start: Option<(f32, f32, f32)>,
        /// Optional explicit destination (if omitted, moves forward along `heading`
        /// or current player heading at `speed` m/s for `seconds`).
        end: Option<(f32, f32, f32)>,
        /// Optional heading override in degrees.
        heading: Option<f32>,
        /// Relative heading offset added to the starting heading (e.g. `180.0` to reverse).
        heading_offset: f32,
        /// Height offset (meters) added during the glide (e.g. `+8.0` to stay
        /// clear of traffic/props).
        z_offset: f32,
        /// Travel speed in m/s (used when `seconds` is omitted for point-to-point,
        /// or to compute distance for forward glides; default 30.0 m/s ≈ 67 mph).
        speed: f32,
        /// Optional duration in seconds (computed from distance / speed if omitted).
        seconds: Option<f64>,
        /// Optional settle time before `BENCH_SPOT_START` when `measure = true`.
        settle_s: f64,
        /// Emit `BENCH_SPOT_START` / `BENCH_SPOT_END` markers around the glide.
        measure: bool,
        exit_vehicle: bool,
        nudge_s: f64,
    },
    Measure {
        name: String,
        settle_s: f64,
        seconds: f64,
    },
    Exit,
}

/// Built-in smoke benchmark (`VICTORY_BENCH=builtin:smoke`).
pub fn builtin_smoke_config() -> BenchConfig {
    BenchConfig {
        steps: vec![
            Step::WaitWorld { press_a: true, timeout_s: 180.0, settle_s: 16.0 },
            Step::Env { hour: Some(12), minute: 0, weather: Some(0) },
            Step::Measure { name: "spawn".to_owned(), settle_s: 6.0, seconds: 15.0 },
            Step::Exit,
        ],
        ..BenchConfig::default()
    }
}

/// Built-in streaming/driving benchmark (`VICTORY_BENCH=builtin:cruise`):
/// measures idle at spawn, then noclip-glides forward at 30 m/s (~67 mph)
/// for 15 s and glides back for 15 s to stress world streaming and `VICTORY_THIN`.
pub fn builtin_cruise_config() -> BenchConfig {
    BenchConfig {
        steps: vec![
            Step::WaitWorld { press_a: true, timeout_s: 180.0, settle_s: 16.0 },
            Step::Env { hour: Some(12), minute: 0, weather: Some(0) },
            Step::FreePlayer { exit_vehicle: true, nudge_s: 1.0 },
            Step::Measure { name: "spawn_idle".to_owned(), settle_s: 4.0, seconds: 10.0 },
            Step::Glide {
                name: "cruise_out".to_owned(),
                start: None,
                end: None,
                heading: None,
                heading_offset: 0.0,
                z_offset: 8.0,
                speed: 30.0,
                seconds: Some(15.0),
                settle_s: 0.5,
                measure: true,
                exit_vehicle: true,
                nudge_s: 1.0,
            },
            Step::Glide {
                name: "cruise_back".to_owned(),
                start: None,
                end: None,
                heading: None,
                heading_offset: 180.0,
                z_offset: 0.0,
                speed: 30.0,
                seconds: Some(15.0),
                settle_s: 0.5,
                measure: true,
                exit_vehicle: false,
                nudge_s: 0.0,
            },
            Step::Exit,
        ],
        ..BenchConfig::default()
    }
}

#[derive(Default)]
struct RawSection {
    kind: SectionKind,
    fields: Vec<(String, String)>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SectionKind {
    #[default]
    Global,
    Step,
    Spot,
}

impl RawSection {
    fn get(&self, key: &str) -> Option<&str> {
        self.fields.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn get_str(&self, key: &str) -> Option<String> {
        let raw = self.get(key)?.trim();
        Some(unquote(raw))
    }

    fn get_f64(&self, key: &str) -> Option<f64> {
        self.get(key)?.trim().parse::<f64>().ok()
    }

    fn get_f32(&self, key: &str) -> Option<f32> {
        self.get(key)?.trim().parse::<f32>().ok()
    }

    fn get_u32(&self, key: &str) -> Option<u32> {
        self.get(key)?.trim().parse::<u32>().ok()
    }

    fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.trim().parse::<u64>().ok()
    }

    fn get_bool(&self, key: &str) -> Option<bool> {
        match self.get(key)?.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        }
    }

    fn get_buttons(&self, key: &str) -> Result<u32, String> {
        let Some(raw) = self.get(key) else {
            return Ok(0);
        };
        let inner = raw.trim().trim_start_matches('[').trim_end_matches(']');
        let mut mask = 0u32;
        for tok in inner.split(',') {
            let name = unquote(tok.trim());
            if name.is_empty() {
                continue;
            }
            let bit = parse_button(&name).ok_or_else(|| format!("unknown gamepad button '{name}'"))?;
            mask |= bit;
        }
        Ok(mask)
    }
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Parses a `VICTORY_BENCH` TOML config containing global options, `[[step]]`
/// actions, and/or `[[spot]]` bookmark entries.
pub fn parse_config(text: &str) -> Result<BenchConfig, String> {
    let mut sections: Vec<RawSection> = vec![RawSection { kind: SectionKind::Global, fields: Vec::new() }];
    for (lineno, raw_line) in text.lines().enumerate() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            let header = line[2..line.len() - 2].trim();
            let kind = match header {
                "step" => SectionKind::Step,
                "spot" => SectionKind::Spot,
                other => return Err(format!("line {}: unsupported table [[{other}]] (expected [[step]] or [[spot]])", lineno + 1)),
            };
            sections.push(RawSection { kind, fields: Vec::new() });
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("line {}: expected key = value", lineno + 1));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_owned();
        sections.last_mut().expect("global section").fields.push((key, val));
    }

    let mut cfg = BenchConfig::default();
    let global = &sections[0];
    if let Some(v) = global.get_bool("auto_enter_world") {
        cfg.auto_enter_world = v;
    }
    if let Some(v) = global.get_f64("world_timeout_s") {
        cfg.world_timeout_s = v;
    }
    if let Some(v) = global.get_f64("world_settle_s") {
        cfg.world_settle_s = v.max(0.0);
    }
    if let Some(v) = global.get_f64("settle_s") {
        cfg.settle_s = v;
    }
    if let Some(v) = global.get_f64("measure_s") {
        cfg.measure_s = v;
    }
    if let Some(v) = global.get_f64("cruise_s") {
        cfg.cruise_s = v.max(0.0);
    }
    if let Some(v) = global.get_bool("cruise")
        && !v
    {
        cfg.cruise_s = 0.0;
    }
    if let Some(v) = global.get_f32("cruise_speed") {
        cfg.cruise_speed = v.max(0.5);
    }
    if let Some(v) = global.get_f32("cruise_z_offset") {
        cfg.cruise_z_offset = v;
    }
    if let Some(v) = global.get_bool("glide_between") {
        cfg.glide_between = v;
    }
    if let Some(v) = global.get_u32("hour") {
        cfg.hour = Some(v);
    }
    if let Some(v) = global.get_u32("minute") {
        cfg.minute = Some(v);
    }
    if let Some(v) = global.get_u32("weather") {
        cfg.weather = Some(v);
    }
    if let Some(v) = global.get_bool("exit_vehicle") {
        cfg.exit_vehicle = v;
    }
    if let Some(v) = global.get_f64("free_move_s") {
        cfg.free_move_s = v.max(0.0);
    }
    if let Some(v) = global.get_bool("auto_exit") {
        cfg.auto_exit = v;
    }

    let mut explicit_steps = Vec::new();
    let mut spots = Vec::new();
    for (idx, sec) in sections.iter().skip(1).enumerate() {
        match sec.kind {
            SectionKind::Global => {}
            SectionKind::Spot => {
                let name = sec.get_str("name").unwrap_or_else(|| format!("spot_{}", spots.len() + 1));
                let x = sec.get_f32("x").ok_or_else(|| format!("spot '{name}': missing float 'x'"))?;
                let y = sec.get_f32("y").ok_or_else(|| format!("spot '{name}': missing float 'y'"))?;
                let z = sec.get_f32("z").ok_or_else(|| format!("spot '{name}': missing float 'z'"))?;
                let heading = sec.get_f32("heading");
                let settle_s = sec.get_f64("settle_s").unwrap_or(cfg.settle_s);
                let measure_s = sec.get_f64("measure_s").or_else(|| sec.get_f64("seconds")).unwrap_or(cfg.measure_s);
                let cruise_s = if sec.get_bool("cruise") == Some(false) {
                    0.0
                } else {
                    sec.get_f64("cruise_s").unwrap_or(cfg.cruise_s).max(0.0)
                };
                let cruise_speed = sec.get_f32("cruise_speed").unwrap_or(cfg.cruise_speed).max(0.5);
                let cruise_z_offset = sec.get_f32("cruise_z_offset").unwrap_or(cfg.cruise_z_offset);
                let hour = sec.get_u32("hour");
                let minute = sec.get_u32("minute").unwrap_or(0);
                let weather = sec.get_u32("weather");
                let exit_vehicle = sec.get_bool("exit_vehicle").unwrap_or(cfg.exit_vehicle);
                let nudge_s = sec.get_f64("free_move_s").unwrap_or(cfg.free_move_s).max(0.0);
                spots.push((
                    name,
                    x,
                    y,
                    z,
                    heading,
                    settle_s,
                    measure_s,
                    cruise_s,
                    cruise_speed,
                    cruise_z_offset,
                    hour,
                    minute,
                    weather,
                    exit_vehicle,
                    nudge_s,
                ));
            }
            SectionKind::Step => {
                let ty = sec.get_str("type").ok_or_else(|| format!("step #{}: missing 'type'", idx + 1))?;
                let step = match ty.to_ascii_lowercase().as_str() {
                    "wait_world" => Step::WaitWorld {
                        press_a: sec.get_bool("press_a").unwrap_or(true),
                        timeout_s: sec.get_f64("timeout_s").unwrap_or(cfg.world_timeout_s),
                        settle_s: sec.get_f64("settle_s").unwrap_or(cfg.world_settle_s).max(0.0),
                    },
                    "free_player" => Step::FreePlayer {
                        exit_vehicle: sec.get_bool("exit_vehicle").unwrap_or(cfg.exit_vehicle),
                        nudge_s: sec.get_f64("nudge_s").or_else(|| sec.get_f64("free_move_s")).unwrap_or(cfg.free_move_s).max(0.0),
                    },
                    "wait" => Step::Wait {
                        seconds: sec.get_f64("seconds").unwrap_or(1.0),
                    },
                    "press" => Step::Press {
                        buttons: sec.get_buttons("buttons")?,
                        hold_ms: sec.get_u64("hold_ms").unwrap_or(150),
                        after_ms: sec.get_u64("after_ms").unwrap_or(500),
                        repeat: sec.get_u32("repeat").unwrap_or(1),
                    },
                    "hold" => Step::Hold {
                        name: sec.get_str("name").unwrap_or_else(|| "hold".to_owned()),
                        pad: BenchPad {
                            buttons: sec.get_buttons("buttons")?,
                            left_trigger: sec.get_f32("lt").unwrap_or(0.0).clamp(0.0, 1.0),
                            right_trigger: sec.get_f32("rt").unwrap_or(0.0).clamp(0.0, 1.0),
                            left_x: sec.get_f32("lx").unwrap_or(0.0).clamp(-1.0, 1.0),
                            left_y: sec.get_f32("ly").unwrap_or(0.0).clamp(-1.0, 1.0),
                            right_x: sec.get_f32("rx").unwrap_or(0.0).clamp(-1.0, 1.0),
                            right_y: sec.get_f32("ry").unwrap_or(0.0).clamp(-1.0, 1.0),
                        },
                        seconds: sec.get_f64("seconds").unwrap_or(1.0),
                    },
                    "env" => Step::Env {
                        hour: sec.get_u32("hour"),
                        minute: sec.get_u32("minute").unwrap_or(0),
                        weather: sec.get_u32("weather"),
                    },
                    "teleport" => {
                        let name = sec.get_str("name").unwrap_or_else(|| format!("teleport_{}", idx + 1));
                        let x = sec.get_f32("x").ok_or_else(|| format!("teleport '{name}': missing float 'x'"))?;
                        let y = sec.get_f32("y").ok_or_else(|| format!("teleport '{name}': missing float 'y'"))?;
                        let z = sec.get_f32("z").ok_or_else(|| format!("teleport '{name}': missing float 'z'"))?;
                        let exit_vehicle = sec.get_bool("exit_vehicle").unwrap_or(cfg.exit_vehicle);
                        let nudge_s = sec.get_f64("free_move_s").unwrap_or(cfg.free_move_s).max(0.0);
                        Step::Teleport { name, x, y, z, heading: sec.get_f32("heading"), exit_vehicle, nudge_s }
                    }
                    "glide" | "fly" | "noclip" => {
                        let name = sec.get_str("name").unwrap_or_else(|| format!("glide_{}", idx + 1));
                        let start = match (sec.get_f32("x"), sec.get_f32("y"), sec.get_f32("z")) {
                            (Some(x), Some(y), Some(z)) => Some((x, y, z)),
                            (None, None, None) => None,
                            _ => return Err(format!("glide '{name}': provide all of x, y, z or none")),
                        };
                        let end = match (sec.get_f32("to_x"), sec.get_f32("to_y"), sec.get_f32("to_z")) {
                            (Some(x), Some(y), Some(z)) => Some((x, y, z)),
                            (Some(x), Some(y), None) => Some((x, y, start.map_or(f32::NAN, |s| s.2))),
                            (None, None, None) => None,
                            _ => return Err(format!("glide '{name}': provide to_x and to_y (and optional to_z)")),
                        };
                        let speed = sec.get_f32("speed").unwrap_or(30.0).max(0.5);
                        let seconds = sec.get_f64("seconds").or_else(|| {
                            sec.get_f32("distance").map(|d| (d.abs() / speed) as f64)
                        });
                        let heading_offset = if sec.get_bool("reverse").unwrap_or(false) {
                            180.0
                        } else {
                            sec.get_f32("heading_offset").unwrap_or(0.0)
                        };
                        Step::Glide {
                            name,
                            start,
                            end,
                            heading: sec.get_f32("heading"),
                            heading_offset,
                            z_offset: sec.get_f32("z_offset").unwrap_or(0.0),
                            speed,
                            seconds,
                            settle_s: sec.get_f64("settle_s").unwrap_or(0.5).max(0.0),
                            measure: sec.get_bool("measure").unwrap_or(true),
                            exit_vehicle: sec.get_bool("exit_vehicle").unwrap_or(cfg.exit_vehicle),
                            nudge_s: sec.get_f64("free_move_s").unwrap_or(cfg.free_move_s).max(0.0),
                        }
                    }
                    "measure" => Step::Measure {
                        name: sec.get_str("name").unwrap_or_else(|| format!("spot_{}", idx + 1)),
                        settle_s: sec.get_f64("settle_s").unwrap_or(cfg.settle_s),
                        seconds: sec.get_f64("seconds").unwrap_or(cfg.measure_s),
                    },
                    "exit" => Step::Exit,
                    other => return Err(format!("step #{}: unknown type '{other}'", idx + 1)),
                };
                explicit_steps.push(step);
            }
        }
    }

    // Expand shorthand `[[spot]]` list into a full benchmark pipeline when
    // present (so a bookmarks file can be fed straight into VICTORY_BENCH).
    let has_wait_world = explicit_steps.iter().any(|s| matches!(s, Step::WaitWorld { .. }));
    if !spots.is_empty() {
        if cfg.auto_enter_world && !has_wait_world {
            cfg.steps.push(Step::WaitWorld {
                press_a: true,
                timeout_s: cfg.world_timeout_s,
                settle_s: cfg.world_settle_s,
            });
        }
        if cfg.hour.is_some() || cfg.weather.is_some() {
            cfg.steps.push(Step::Env {
                hour: cfg.hour,
                minute: cfg.minute.unwrap_or(0),
                weather: cfg.weather,
            });
        }
        for (
            idx,
            (
                name,
                x,
                y,
                z,
                heading,
                settle_s,
                measure_s,
                cruise_s,
                cruise_speed,
                cruise_z_offset,
                hour,
                minute,
                weather,
                exit_vehicle,
                nudge_s,
            ),
        ) in spots.iter().enumerate()
        {
            if hour.is_some() || weather.is_some() {
                cfg.steps.push(Step::Env { hour: *hour, minute: *minute, weather: *weather });
            }
            if !cfg.glide_between || idx == 0 {
                cfg.steps.push(Step::Teleport {
                    name: name.clone(),
                    x: *x,
                    y: *y,
                    z: *z,
                    heading: *heading,
                    exit_vehicle: *exit_vehicle,
                    nudge_s: *nudge_s,
                });
            }
            let idle_name = if *cruise_s > 0.0 || cfg.glide_between {
                format!("{name}_idle")
            } else {
                name.clone()
            };
            cfg.steps.push(Step::Measure { name: idle_name, settle_s: *settle_s, seconds: *measure_s });
            if cfg.glide_between {
                if let Some((next_name, nx, ny, nz, ..)) = spots.get(idx + 1) {
                    cfg.steps.push(Step::Glide {
                        name: format!("{name}_to_{next_name}"),
                        start: Some((*x, *y, *z)),
                        end: Some((*nx, *ny, *nz)),
                        heading: None,
                        heading_offset: 0.0,
                        z_offset: *cruise_z_offset,
                        speed: *cruise_speed,
                        seconds: None,
                        settle_s: 0.5,
                        measure: true,
                        exit_vehicle: *exit_vehicle,
                        nudge_s: *nudge_s,
                    });
                }
            } else if *cruise_s > 0.0 {
                cfg.steps.push(Step::Glide {
                    name: format!("{name}_cruise"),
                    start: Some((*x, *y, *z)),
                    end: None,
                    heading: *heading,
                    heading_offset: 0.0,
                    z_offset: *cruise_z_offset,
                    speed: *cruise_speed,
                    seconds: Some(*cruise_s),
                    settle_s: 0.5,
                    measure: true,
                    exit_vehicle: *exit_vehicle,
                    nudge_s: *nudge_s,
                });
            }
        }
    }
    cfg.steps.extend(explicit_steps);
    if cfg.auto_exit && !cfg.steps.is_empty() && !matches!(cfg.steps.last(), Some(Step::Exit)) {
        cfg.steps.push(Step::Exit);
    }
    Ok(cfg)
}

/// Formats a captured player pose as a `[[spot]]` TOML entry.
pub fn format_bookmark_toml(name: &str, pos: WorldPos) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "[[spot]]");
    let _ = writeln!(s, "name = \"{name}\"");
    let _ = writeln!(s, "x = {:.2}", pos.x);
    let _ = writeln!(s, "y = {:.2}", pos.y);
    let _ = writeln!(s, "z = {:.2}", pos.z);
    let _ = writeln!(s, "heading = {:.1}", pos.heading_deg);
    s
}

// ---------------------------------------------------------------------------
// Windows x86_64 game integration: position probe, teleport, clock/weather
// ---------------------------------------------------------------------------

#[cfg(all(windows, target_arch = "x86_64"))]
mod title {
    use super::*;

    /// `[+0xab56e38]`: `g_pLocalPlayerPed`.
    const PLAYER_PED: usize = 0xab5_6e38;
    /// `[+0xab760c8]`: `g_pLocalPlayerVehicle`.
    const PLAYER_VEHICLE: usize = 0xab7_60c8;
    /// Task queue 4 (same phase as `title_cheats`).
    const PHASE: i32 = 4;
    const RUN_IN_PHASE: usize = 0x2e_5b80;
    const PHASE_FALLBACK: usize = 0xab5_6e40;
    const COPY_U32: usize = 0x13b_41f0;
    const NOTHING: usize = 0x4380;
    /// `CLOCK_SetTimeOfDayExact(hour, min, sec)`.
    const SET_CLOCK_EXACT: usize = 0x1ab_9b20;
    /// `WEATHER_SetWeatherTypeImmediate(weather_idx, flags)` (`flags=1` locks weather).
    const SET_WEATHER_IMMEDIATE: usize = 0x237_1e60;
    /// `PLAYER_GetPlayerPedWorldPosition` (proves `PLAYER_PED` and `ped + 0x70`).
    const PLAYER_POS_FN: usize = 0x4f9_3c60;
    /// `FUN_1433bcf30 + 0xd1` (proves `CEntity::vtable + 0x170` SetMatrix call).
    const ENTITY_SET_MATRIX_SITE: usize = 0x33b_d001;
    /// `CEntity::SetMatrix` vtable offset (`(**(code**)(*entity + 0x170))(entity, &mat34, 1, 1, 1)`).
    const SET_MATRIX_VTABLE_OFF: usize = 0x170;

    /// Upper bound for sanity-checking vtable targets inside the mapped title image.
    const MAX_IMAGE_SPAN: usize = 0x2000_0000;

    pub(super) struct Check {
        pub(super) what: &'static str,
        pub(super) at: usize,
        pub(super) hex: &'static str,
    }

    pub(super) const CHECKS: [Check; 7] = [
        Check {
            what: "task queue",
            at: RUN_IN_PHASE,
            hex: "41565657534883ec484889d78b059a2fb20665488b14255800000089ce488b04c280b808000000007505e8e55d2f0565488b042558000000488b08488b810014",
        },
        Check { what: "closure copy", at: COPY_U32, hex: "4885c974048b028901c3" },
        Check { what: "empty function", at: NOTHING, hex: "c3" },
        Check {
            what: "player world pos",
            at: PLAYER_POS_FN,
            hex: "4883ec38488b05cd31bc054889ca4885c0741bc5f8284070488d4c2420c5f829",
        },
        Check {
            what: "entity set matrix",
            at: ENTITY_SET_MATRIX_SITE,
            hex: "488b03488d56104889d941b00141b101c644242001ff9070010000",
        },
        Check {
            what: "set clock exact",
            at: SET_CLOCK_EXACT,
            hex: "5657534883ec50c5fc100591320a094589c14189d089ca488d742430488d0d8d320a09488d3d76320a09c5fc1106c744242000000000c5f877e8c21b4003c605",
        },
        Check {
            what: "set weather immediate",
            at: SET_WEATHER_IMMEDIATE,
            hex: "56574883ec28390d14407d08764f89d689cfe8c9eaffff89f289f9c70543437d080000000083e202d1eae851e8a1ffc5f057c9b9ffffffff41b001893def427d",
        },
    ];

    #[derive(Clone, Copy, Default)]
    struct Verified {
        queue_ok: bool,
        player_ok: bool,
        teleport_ok: bool,
        clock_ok: bool,
        weather_ok: bool,
    }

    static BASE: AtomicUsize = AtomicUsize::new(0);
    static VERIFIED: OnceLock<Verified> = OnceLock::new();
    /// Fast atomic gate read on every `queue_point` / `update_point` call.
    static PENDING_GAME_OP: AtomicBool = AtomicBool::new(false);
    static PENDING_OP: Mutex<Option<PendingOp>> = Mutex::new(None);
    /// Active per-frame noclip glide state stepped directly from `update_point()`.
    static GLIDE_ACTIVE: AtomicBool = AtomicBool::new(false);
    static ACTIVE_GLIDE: Mutex<Option<ActiveGlide>> = Mutex::new(None);
    static BOOKMARK_SEQ: AtomicU32 = AtomicU32::new(1);

    #[derive(Clone, Copy)]
    struct ActiveGlide {
        start: (f32, f32, f32),
        end: (f32, f32, f32),
        heading: Option<f32>,
        started_at: Instant,
        duration: Duration,
        last_step_at: Instant,
    }

    enum GameOp {
        Teleport {
            name: String,
            x: f32,
            y: f32,
            z: f32,
            heading: Option<f32>,
        },
        Env {
            hour: Option<u32>,
            minute: u32,
            weather: Option<u32>,
        },
    }

    struct PendingOp {
        op: GameOp,
        done: std::sync::mpsc::SyncSender<Result<String, String>>,
    }

    pub(super) fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len() / 2)
            .filter_map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok())
            .collect()
    }

    fn read_mem(at: usize, n: usize) -> Option<Vec<u8>> {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut out = vec![0u8; n];
        let mut done = 0usize;
        // SAFETY: kernel copies at most `n` bytes into `out`, failing cleanly if unreadable.
        let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), n, &mut done) };
        (ok != 0 && done == n).then_some(out)
    }

    fn check_one(base: usize, c: &Check) -> bool {
        let skip = if c.at == RUN_IN_PHASE && victory_loader::queue_hook::hooked() == Some(Ok(())) {
            victory_loader::queue_hook::PROLOGUE.len()
        } else {
            0
        };
        let expected = bytes(c.hex);
        let Some(live) = read_mem(base + c.at + skip, expected.len() - skip) else {
            tracing::warn!(what = c.what, "bench: game code unreadable");
            return false;
        };
        let ok = victory_loader::same_code(&live, &expected[skip..]);
        if !ok {
            tracing::warn!(what = c.what, at = format_args!("{:#x}", c.at), "bench: game code differs from expected build");
        }
        ok
    }

    fn verify(base: usize) -> Verified {
        let ok = |name: &str| CHECKS.iter().find(|c| c.what == name).is_some_and(|c| check_one(base, c));
        let queue_ok = ok("task queue") && ok("closure copy") && ok("empty function");
        let player_ok = ok("player world pos");
        let teleport_ok = player_ok && ok("entity set matrix");
        let clock_ok = ok("set clock exact");
        let weather_ok = ok("set weather immediate");
        tracing::info!(queue_ok, player_ok, teleport_ok, clock_ok, weather_ok, "bench: verified title hooks");
        Verified { queue_ok, player_ok, teleport_ok, clock_ok, weather_ok }
    }

    fn read_mat34(entity: usize) -> Option<Mat34> {
        let raw = read_mem(entity + 0x40, 64)?;
        let mut cols = [[0.0f32; 4]; 4];
        for (c, col) in cols.iter_mut().enumerate() {
            for (r, val) in col.iter_mut().enumerate() {
                let off = (c * 4 + r) * 4;
                *val = f32::from_le_bytes(raw[off..off + 4].try_into().ok()?);
            }
        }
        Some(Mat34 { cols })
    }

    /// Reads the current player world position & heading, plus whether the
    /// player is currently in a vehicle. Returns `None` while loading / in menus.
    pub(super) fn read_player_pose(base: usize) -> Option<(WorldPos, bool)> {
        if base == 0 {
            return None;
        }
        if !VERIFIED.get().is_some_and(|v| v.player_ok) {
            return None;
        }
        let ped = peek(base + PLAYER_PED, 8)? as usize;
        if ped == 0 {
            return None;
        }
        let vehicle = peek(base + PLAYER_VEHICLE, 8).unwrap_or(0) as usize;
        let entity = if vehicle != 0 { vehicle } else { ped };
        let mat = read_mat34(entity)?;
        let (x, y, z) = unpack_sector_pos(mat.cols[3]);
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return None;
        }
        let heading_deg = heading_from_forward(mat.cols[1][0], mat.cols[1][1]);
        Some((WorldPos { x, y, z, heading_deg }, vehicle != 0))
    }

    /// Checks whether the current thread has the title's task queues (same as `title_cheats`).
    fn thread_has_queues(base: usize) -> bool {
        let tls: usize;
        // SAFETY: reads TEB TLS array pointer (gs:[0x58] on Windows x64).
        unsafe { std::arch::asm!("mov {}, qword ptr gs:[0x58]", out(reg) tls, options(nostack, readonly, preserves_flags)) };
        if tls == 0 {
            return false;
        }
        let fallback = peek(base + PHASE_FALLBACK + PHASE as usize * 4, 4).map(|v| v as u32 as i32);
        let index = victory_loader::image_tls_index();
        let ready = || -> Option<bool> {
            let block = peek(tls + index as usize * 8, 8)? as usize;
            let initialised = peek(block + 8, 1)? != 0;
            let queues = peek(block + 0x1400, 8)? as usize;
            let mut queue = peek(queues + PHASE as usize * 8, 8)?;
            if queue == 0
                && let Some(other) = fallback.filter(|&f| (0..32).contains(&f))
            {
                queue = peek(queues + other as usize * 8, 8)?;
            }
            Some(initialised && queues != 0 && queue != 0)
        };
        ready().unwrap_or(false)
    }

    #[repr(C)]
    struct Closure {
        data: *const u32,
        invoke: extern "system" fn(*const u32),
        manage: usize,
        finish: usize,
    }

    const BENCH_OP_MAGIC: u32 = 0xB34C_0001;

    fn dispatch_to_queue(base: usize) {
        let code = BENCH_OP_MAGIC;
        let closure = Closure {
            data: &code,
            invoke: run_queued_op,
            manage: base + COPY_U32,
            finish: base + NOTHING,
        };
        type RunInPhase = unsafe extern "system" fn(i32, *const Closure);
        // SAFETY: `RUN_IN_PHASE`, `COPY_U32`, and `NOTHING` were byte-verified at startup
        // and we checked `thread_has_queues(base)` on this thread.
        unsafe {
            let run_in_phase = std::mem::transmute::<usize, RunInPhase>(base + RUN_IN_PHASE);
            run_in_phase(PHASE, &closure);
        }
    }

    extern "system" fn run_queued_op(code: *const u32) {
        // SAFETY: closure capture copied by the game's task queue.
        let code = unsafe { code.read() };
        if code != BENCH_OP_MAGIC {
            return;
        }
        let _ = std::panic::catch_unwind(execute_pending_op);
    }

    /// Called from `victory_hle::title_queue_hook` on threads with task queues.
    /// Costs one relaxed atomic load when idle.
    pub(super) fn queue_point() {
        if !PENDING_GAME_OP.load(Relaxed) {
            return;
        }
        thread_local! {
            static INSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if INSIDE.with(|i| i.replace(true)) {
            return;
        }
        let _ = std::panic::catch_unwind(|| {
            let base = BASE.load(Relaxed);
            if base != 0
                && VERIFIED.get().is_some_and(|v| v.queue_ok)
                && thread_has_queues(base)
                && PENDING_GAME_OP.swap(false, Relaxed)
            {
                dispatch_to_queue(base);
            }
        });
        INSIDE.with(|i| i.set(false));
    }

    /// Called from `title_settings::update_hook` on the game's update thread.
    /// Costs two relaxed atomic loads when idle.
    pub(super) fn update_point() {
        if GLIDE_ACTIVE.load(Relaxed) {
            let _ = std::panic::catch_unwind(step_active_glide);
        }
        if !PENDING_GAME_OP.load(Relaxed) {
            return;
        }
        let _ = std::panic::catch_unwind(|| {
            let base = BASE.load(Relaxed);
            if base == 0 || !PENDING_GAME_OP.swap(false, Relaxed) {
                return;
            }
            if VERIFIED.get().is_some_and(|v| v.queue_ok) && thread_has_queues(base) {
                dispatch_to_queue(base);
            } else {
                execute_pending_op();
            }
        });
    }

    fn step_active_glide() {
        let base = BASE.load(Relaxed);
        if base == 0 {
            return;
        }
        let sample = {
            let mut guard = ACTIVE_GLIDE.lock().unwrap_or_else(|e| e.into_inner());
            let Some(g) = guard.as_mut() else {
                GLIDE_ACTIVE.store(false, Relaxed);
                return;
            };
            let now = Instant::now();
            g.last_step_at = now;
            let dur = g.duration.as_secs_f32().max(1e-4);
            let t = (now.saturating_duration_since(g.started_at).as_secs_f32() / dur).clamp(0.0, 1.0);
            let pos = lerp_pos(g.start, g.end, t);
            (pos, g.heading)
        };
        let ((x, y, z), heading) = sample;
        let _ = run_teleport(base, "glide", x, y, z, heading);
    }

    fn execute_pending_op() {
        let Some(pending) = PENDING_OP.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let base = BASE.load(Relaxed);
        let result = match pending.op {
            GameOp::Teleport { name, x, y, z, heading } => run_teleport(base, &name, x, y, z, heading),
            GameOp::Env { hour, minute, weather } => run_env(base, hour, minute, weather),
        };
        let _ = pending.done.send(result);
    }

    fn run_teleport(base: usize, name: &str, x: f32, y: f32, z: f32, heading: Option<f32>) -> Result<String, String> {
        let Some(v) = VERIFIED.get() else {
            return Err("title hooks not verified yet".to_owned());
        };
        if !v.teleport_ok {
            return Err("teleport hook disabled (game binary differs from expected build)".to_owned());
        }
        let ped = peek(base + PLAYER_PED, 8).unwrap_or(0) as usize;
        if ped == 0 {
            return Err("no player ped in world yet".to_owned());
        }
        let vehicle = peek(base + PLAYER_VEHICLE, 8).unwrap_or(0) as usize;
        let (entity, kind) = if vehicle != 0 { (vehicle, "vehicle") } else { (ped, "ped") };
        let existing = read_mat34(entity).ok_or_else(|| format!("{kind} transform unreadable"))?;
        let vtable = peek(entity, 8).ok_or_else(|| format!("{kind} vtable unreadable"))? as usize;
        let set_matrix_addr = peek(vtable + SET_MATRIX_VTABLE_OFF, 8)
            .ok_or_else(|| format!("{kind} SetMatrix slot unreadable"))? as usize;
        if set_matrix_addr < base || set_matrix_addr >= base.saturating_add(MAX_IMAGE_SPAN) {
            return Err(format!("{kind} SetMatrix target {set_matrix_addr:#x} outside image"));
        }
        let target = Mat34::for_teleport(&existing, x, y, z, heading);
        type SetMatrixFn = unsafe extern "system" fn(usize, *const Mat34, u8, u8, u8);
        // SAFETY: `entity` is the live player ped/vehicle on the game's update phase,
        // `target` is 16-byte aligned `Mat34`, and vtable +0x170 was verified in the image.
        unsafe {
            let set_matrix = std::mem::transmute::<usize, SetMatrixFn>(set_matrix_addr);
            set_matrix(entity, &target, 1, 1, 1);
        }
        let after = read_player_pose(base)
            .map(|(p, _)| format!("({:.2}, {:.2}, {:.2}, hdg {:.1})", p.x, p.y, p.z, p.heading_deg))
            .unwrap_or_else(|| "unreadable".to_owned());
        Ok(format!("teleported {kind} to '{name}' requested=({x:.2}, {y:.2}, {z:.2}) actual={after}"))
    }

    fn run_env(base: usize, hour: Option<u32>, minute: u32, weather: Option<u32>) -> Result<String, String> {
        let Some(v) = VERIFIED.get() else {
            return Err("title hooks not verified yet".to_owned());
        };
        let mut parts = Vec::new();
        if let Some(h) = hour {
            if !v.clock_ok {
                return Err("clock hook disabled (game binary differs)".to_owned());
            }
            type SetClock = unsafe extern "system" fn(u32, u32, u32);
            // SAFETY: byte-verified `CLOCK_SetTimeOfDayExact` on the game's update phase.
            unsafe {
                let f = std::mem::transmute::<usize, SetClock>(base + SET_CLOCK_EXACT);
                f(h % 24, minute % 60, 0);
            }
            parts.push(format!("clock={:02}:{:02}", h % 24, minute % 60));
        }
        if let Some(w) = weather {
            if !v.weather_ok {
                return Err("weather hook disabled (game binary differs)".to_owned());
            }
            type SetWeather = unsafe extern "system" fn(u32, u32);
            // SAFETY: byte-verified `WEATHER_SetWeatherTypeImmediate(idx, 1)` (locks weather).
            unsafe {
                let f = std::mem::transmute::<usize, SetWeather>(base + SET_WEATHER_IMMEDIATE);
                f(w, 1);
            }
            parts.push(format!("weather={w} (locked)"));
        }
        Ok(parts.join(", "))
    }

    fn run_on_game_thread(op: GameOp, timeout: Duration) -> Result<String, String> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        {
            let mut slot = PENDING_OP.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(PendingOp { op, done: tx });
        }
        PENDING_GAME_OP.store(true, Relaxed);
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => {
                PENDING_GAME_OP.store(false, Relaxed);
                *PENDING_OP.lock().unwrap_or_else(|e| e.into_inner()) = None;
                Err(format!("timed out after {:.1}s waiting for game update thread", timeout.as_secs_f64()))
            }
        }
    }

    fn bookmarks_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("ReVIctory").join("bench_bookmarks.toml")
    }

    fn next_bookmark_name(path: &Path) -> String {
        let existing = std::fs::read_to_string(path).unwrap_or_default();
        let existing_count = existing.lines().filter(|l| l.trim() == "[[spot]]").count() as u32;
        let seq = BOOKMARK_SEQ.fetch_add(1, Relaxed);
        let n = existing_count.saturating_add(1).max(seq);
        format!("spot_{n}")
    }

    fn save_bookmark(pos: WorldPos, in_vehicle: bool) {
        let path = bookmarks_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let name = next_bookmark_name(&path);
        let snippet = format_bookmark_toml(&name, pos);
        let write_res = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "\n{snippet}")
            });
        match write_res {
            Ok(()) => {
                tracing::info!(
                    name = %name,
                    x = pos.x,
                    y = pos.y,
                    z = pos.z,
                    heading = pos.heading_deg,
                    in_vehicle,
                    file = %path.display(),
                    "BENCH_BOOKMARK: saved spot (F9)"
                );
                eprintln!(
                    "VIctory bench: saved bookmark '{name}' ({:.2}, {:.2}, {:.2}, hdg {:.1}) -> {}",
                    pos.x, pos.y, pos.z, pos.heading_deg, path.display()
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, file = %path.display(), "bench: failed to append bookmark");
            }
        }
    }

    fn f9_down() -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        const VK_F9: i32 = 0x78;
        // SAFETY: plain Windows keyboard state query.
        unsafe { (GetAsyncKeyState(VK_F9) as u16 & 0x8000) != 0 }
    }

    /// Background coordinate logger + `F9` bookmark watcher (`VICTORY_BENCH_COORDS=1`).
    fn spawn_coords_watcher(base: usize) {
        let _ = std::thread::Builder::new().name("victory-bench-coords".into()).spawn(move || {
            let mut last_log = Instant::now() - Duration::from_secs(10);
            let mut was_f9 = false;
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let is_f9 = f9_down();
                if is_f9 && !was_f9 {
                    if let Some((pos, in_veh)) = read_player_pose(base) {
                        save_bookmark(pos, in_veh);
                    } else {
                        tracing::info!("BENCH_BOOKMARK: F9 pressed, but player is not in world yet");
                    }
                }
                was_f9 = is_f9;

                if last_log.elapsed() >= Duration::from_secs(5) {
                    if let Some((pos, in_veh)) = read_player_pose(base) {
                        tracing::info!(
                            x = format_args!("{:.2}", pos.x),
                            y = format_args!("{:.2}", pos.y),
                            z = format_args!("{:.2}", pos.z),
                            heading = format_args!("{:.1}", pos.heading_deg),
                            in_vehicle = in_veh,
                            "BENCH_COORDS: player pose (press F9 to save bookmark)"
                        );
                    }
                    last_log = Instant::now();
                }
            }
        });
    }

    fn load_bench_config(spec: &str) -> Result<BenchConfig, String> {
        let trimmed = spec.trim();
        if trimmed.eq_ignore_ascii_case("builtin:smoke") || trimmed.eq_ignore_ascii_case("smoke") {
            return Ok(builtin_smoke_config());
        }
        if trimmed.eq_ignore_ascii_case("builtin:cruise") || trimmed.eq_ignore_ascii_case("cruise") {
            return Ok(builtin_cruise_config());
        }
        let path = Path::new(trimmed);
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading benchmark config '{}': {e}", path.display()))?;
        parse_config(&text)
    }

    /// Breaks the player out of spawn vehicles (`Y`) and leaning/sitting
    /// ambient scenarios (holding left stick forward) so `CEntity::SetMatrix`
    /// teleports are not ignored or snapped back by an active task.
    fn free_player_for_teleport(base: usize, exit_vehicle: bool, nudge_s: f64) {
        if exit_vehicle && read_player_pose(base).is_some_and(|(_, in_veh)| in_veh) {
            tracing::info!("BENCH_PREP: player is in a vehicle; pressing Y to exit before teleport");
            for attempt in 1..=2 {
                set_pad_state(BenchPad { buttons: BTN_Y, ..BenchPad::default() });
                std::thread::sleep(Duration::from_millis(160));
                clear_pad_state();
                let wait_start = Instant::now();
                while wait_start.elapsed() < Duration::from_millis(2500) {
                    std::thread::sleep(Duration::from_millis(200));
                    if read_player_pose(base).is_some_and(|(_, in_veh)| !in_veh) {
                        tracing::info!(attempt, "BENCH_PREP: exited vehicle");
                        std::thread::sleep(Duration::from_millis(600));
                        break;
                    }
                }
                if read_player_pose(base).is_some_and(|(_, in_veh)| !in_veh) {
                    break;
                }
            }
        }
        if nudge_s > 0.0 {
            for attempt in 1..=3 {
                let before = read_player_pose(base).map(|(p, _)| p);
                tracing::info!(attempt, nudge_s, "BENCH_PREP: nudging left stick forward to exit leaning/idle scenario");
                set_pad_state(BenchPad { left_y: 1.0, ..BenchPad::default() });
                std::thread::sleep(Duration::from_secs_f64(nudge_s));
                clear_pad_state();
                std::thread::sleep(Duration::from_millis(350));
                let moved = match (before, read_player_pose(base).map(|(p, _)| p)) {
                    (Some(b), Some(a)) => (a.x - b.x).hypot(a.y - b.y),
                    _ => 1.0,
                };
                if moved >= 0.15 {
                    tracing::info!(attempt, moved = format_args!("{moved:.2}"), "BENCH_PREP: player moved freely");
                    break;
                }
                if attempt < 3 {
                    tracing::info!(
                        attempt,
                        moved = format_args!("{moved:.2}"),
                        "BENCH_PREP: player did not move yet (intro/scenario still active); waiting 3s before retrying"
                    );
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        }
    }

    fn run_script(base: usize, spec: String, cfg: BenchConfig) {
        tracing::info!(
            spec = %spec,
            steps = cfg.steps.len(),
            "BENCH_START: starting automated benchmark runner"
        );
        let run_start = Instant::now();
        let mut freed_once = false;
        for (idx, step) in cfg.steps.iter().enumerate() {
            match step {
                Step::WaitWorld { press_a, timeout_s, settle_s } => {
                    tracing::info!(step = idx + 1, press_a, timeout_s, settle_s, "BENCH_STEP: waiting for player in 3D world");
                    let start = Instant::now();
                    let limit = Duration::from_secs_f64((*timeout_s).max(1.0));
                    let mut last_press = Instant::now() - Duration::from_secs(10);
                    let mut entered = false;
                    while start.elapsed() < limit {
                        if let Some((pos, in_veh)) = read_player_pose(base)
                            && pos.x.hypot(pos.y) >= 1.0
                        {
                            clear_pad_state();
                            tracing::info!(
                                elapsed_s = format_args!("{:.1}", start.elapsed().as_secs_f64()),
                                x = format_args!("{:.2}", pos.x),
                                y = format_args!("{:.2}", pos.y),
                                z = format_args!("{:.2}", pos.z),
                                heading = format_args!("{:.1}", pos.heading_deg),
                                in_vehicle = in_veh,
                                "BENCH_WORLD_READY: player spawned in world"
                            );
                            entered = true;
                            break;
                        }
                        if *press_a && start.elapsed() >= Duration::from_secs(4) && last_press.elapsed() >= Duration::from_millis(1600) {
                            set_pad_state(BenchPad { buttons: BTN_A, ..BenchPad::default() });
                            std::thread::sleep(Duration::from_millis(140));
                            clear_pad_state();
                            last_press = Instant::now();
                        } else {
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                    clear_pad_state();
                    if !entered {
                        tracing::error!(timeout_s, "BENCH_ERROR: timed out waiting for player in world");
                        break;
                    }
                    // Wait for the game's post-load world intro / camera zoom-in vignette to hand over control.
                    if *settle_s > 0.0 {
                        tracing::info!(settle_s, "BENCH_WORLD_SETTLE: waiting for post-load world intro / camera handoff");
                        std::thread::sleep(Duration::from_secs_f64(*settle_s));
                    }
                }
                Step::FreePlayer { exit_vehicle, nudge_s } => {
                    tracing::info!(step = idx + 1, exit_vehicle, nudge_s, "BENCH_STEP: free player from vehicle/scenario");
                    free_player_for_teleport(base, *exit_vehicle, *nudge_s);
                    freed_once = true;
                }
                Step::Wait { seconds } => {
                    tracing::info!(step = idx + 1, seconds, "BENCH_STEP: wait");
                    std::thread::sleep(Duration::from_secs_f64((*seconds).max(0.0)));
                }
                Step::Press { buttons, hold_ms, after_ms, repeat } => {
                    tracing::info!(step = idx + 1, buttons = format_args!("{buttons:#x}"), hold_ms, after_ms, repeat, "BENCH_STEP: press");
                    for _ in 0..(*repeat).max(1) {
                        set_pad_state(BenchPad { buttons: *buttons, ..BenchPad::default() });
                        std::thread::sleep(Duration::from_millis(*hold_ms));
                        clear_pad_state();
                        if *after_ms > 0 {
                            std::thread::sleep(Duration::from_millis(*after_ms));
                        }
                    }
                }
                Step::Hold { name, pad, seconds } => {
                    tracing::info!(step = idx + 1, name = %name, seconds, "BENCH_STEP: hold input");
                    set_pad_state(*pad);
                    std::thread::sleep(Duration::from_secs_f64((*seconds).max(0.0)));
                    clear_pad_state();
                }
                Step::Env { hour, minute, weather } => {
                    tracing::info!(step = idx + 1, ?hour, minute, ?weather, "BENCH_STEP: lock time/weather");
                    match run_on_game_thread(
                        GameOp::Env { hour: *hour, minute: *minute, weather: *weather },
                        Duration::from_secs(10),
                    ) {
                        Ok(msg) => tracing::info!(result = %msg, "BENCH_ENV_APPLIED"),
                        Err(why) => tracing::warn!(why = %why, "BENCH_ENV_FAILED"),
                    }
                }
                Step::Teleport { name, x, y, z, heading, exit_vehicle, nudge_s } => {
                    tracing::info!(step = idx + 1, name = %name, x, y, z, ?heading, exit_vehicle, nudge_s, "BENCH_STEP: teleport");
                    let in_veh = read_player_pose(base).is_some_and(|(_, v)| v);
                    if !freed_once || (*exit_vehicle && in_veh) {
                        let do_nudge = if !freed_once { *nudge_s } else { 0.0 };
                        free_player_for_teleport(base, *exit_vehicle, do_nudge);
                        freed_once = true;
                    }
                    let do_tp = || {
                        run_on_game_thread(
                            GameOp::Teleport { name: name.clone(), x: *x, y: *y, z: *z, heading: *heading },
                            Duration::from_secs(10),
                        )
                    };
                    match do_tp() {
                        Ok(msg) => {
                            tracing::info!(spot = %name, result = %msg, "BENCH_TELEPORT_OK");
                            // Verify the game did not snap the ped back into a spawn/leaning/vehicle task.
                            std::thread::sleep(Duration::from_millis(350));
                            if let Some((after, after_veh)) = read_player_pose(base) {
                                let dist = (after.x - *x).hypot(after.y - *y);
                                if dist > 25.0 {
                                    tracing::warn!(
                                        spot = %name,
                                        dist = format_args!("{dist:.1}"),
                                        in_vehicle = after_veh,
                                        "BENCH_TELEPORT_RETRY: player snapped back; freeing player and retrying teleport"
                                    );
                                    free_player_for_teleport(base, *exit_vehicle, (*nudge_s).max(1.0));
                                    match do_tp() {
                                        Ok(msg2) => tracing::info!(spot = %name, result = %msg2, "BENCH_TELEPORT_RETRY_OK"),
                                        Err(why2) => tracing::warn!(spot = %name, why = %why2, "BENCH_TELEPORT_RETRY_FAILED"),
                                    }
                                }
                            }
                        }
                        Err(why) => tracing::warn!(spot = %name, why = %why, "BENCH_TELEPORT_FAILED"),
                    }
                }
                Step::Glide {
                    name,
                    start,
                    end,
                    heading,
                    heading_offset,
                    z_offset,
                    speed,
                    seconds,
                    settle_s,
                    measure,
                    exit_vehicle,
                    nudge_s,
                } => {
                    let in_veh = read_player_pose(base).is_some_and(|(_, v)| v);
                    if !freed_once || (*exit_vehicle && in_veh) {
                        let do_nudge = if !freed_once { *nudge_s } else { 0.0 };
                        free_player_for_teleport(base, *exit_vehicle, do_nudge);
                        freed_once = true;
                    }
                    let Some((cur_pose, _)) = read_player_pose(base) else {
                        tracing::warn!(spot = %name, "BENCH_GLIDE_FAILED: player pose unreadable");
                        continue;
                    };
                    let base_start = start.unwrap_or((cur_pose.x, cur_pose.y, cur_pose.z));
                    let glide_start = (base_start.0, base_start.1, base_start.2 + *z_offset);
                    let (glide_end, glide_heading, dur_s) = match *end {
                        Some((ex, ey, ez_raw)) => {
                            let ez = if ez_raw.is_nan() { glide_start.2 } else { ez_raw + *z_offset };
                            let dx = ex - glide_start.0;
                            let dy = ey - glide_start.1;
                            let dz = ez - glide_start.2;
                            let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                            let dur = seconds.unwrap_or_else(|| (dist / (*speed).max(0.5)) as f64).max(0.2);
                            let hdg = heading.or_else(|| {
                                (dx.hypot(dy) > 0.1).then(|| heading_from_forward(dx, dy))
                            });
                            ((ex, ey, ez), hdg, dur)
                        }
                        None => {
                            let hdg = (heading.unwrap_or(cur_pose.heading_deg) + *heading_offset).rem_euclid(360.0);
                            let dur = seconds.unwrap_or(15.0).max(0.2);
                            let dist = (*speed).max(0.5) * dur as f32;
                            let (ex, ey) = forward_endpoint(glide_start.0, glide_start.1, hdg, dist);
                            ((ex, ey, glide_start.2), Some(hdg), dur)
                        }
                    };
                    tracing::info!(
                        step = idx + 1,
                        spot = %name,
                        from = format_args!("({:.1}, {:.1}, {:.1})", glide_start.0, glide_start.1, glide_start.2),
                        to = format_args!("({:.1}, {:.1}, {:.1})", glide_end.0, glide_end.1, glide_end.2),
                        speed,
                        seconds = format_args!("{dur_s:.1}"),
                        ?glide_heading,
                        "BENCH_STEP: noclip glide"
                    );
                    // Snap to start first so lift/heading take effect before starting the clock.
                    let _ = run_on_game_thread(
                        GameOp::Teleport {
                            name: name.clone(),
                            x: glide_start.0,
                            y: glide_start.1,
                            z: glide_start.2,
                            heading: glide_heading,
                        },
                        Duration::from_secs(10),
                    );
                    if *settle_s > 0.0 {
                        std::thread::sleep(Duration::from_secs_f64(*settle_s));
                    }
                    let duration = Duration::from_secs_f64(dur_s);
                    let started_at = Instant::now();
                    {
                        let mut guard = ACTIVE_GLIDE.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = Some(ActiveGlide {
                            start: glide_start,
                            end: glide_end,
                            heading: glide_heading,
                            started_at,
                            duration,
                            last_step_at: started_at,
                        });
                    }
                    GLIDE_ACTIVE.store(true, Relaxed);
                    let frames_start = crate::frames_begun();
                    if *measure {
                        tracing::info!(
                            spot = %name,
                            seconds = format_args!("{dur_s:.2}"),
                            frames_start,
                            x = glide_start.0,
                            y = glide_start.1,
                            z = glide_start.2,
                            "BENCH_SPOT_START"
                        );
                    }
                    // Keep gliding until duration elapses; fall back to task-queue stepping
                    // if `update_point` is disabled or stalled for >100 ms.
                    while started_at.elapsed() < duration {
                        std::thread::sleep(Duration::from_millis(33));
                        let stale = {
                            let guard = ACTIVE_GLIDE.lock().unwrap_or_else(|e| e.into_inner());
                            guard.as_ref().is_some_and(|g| g.last_step_at.elapsed() > Duration::from_millis(100))
                        };
                        if stale {
                            let t = (started_at.elapsed().as_secs_f32() / dur_s as f32).clamp(0.0, 1.0);
                            let (px, py, pz) = lerp_pos(glide_start, glide_end, t);
                            let _ = run_on_game_thread(
                                GameOp::Teleport { name: name.clone(), x: px, y: py, z: pz, heading: glide_heading },
                                Duration::from_millis(250),
                            );
                        }
                    }
                    GLIDE_ACTIVE.store(false, Relaxed);
                    *ACTIVE_GLIDE.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    // Land cleanly at exact endpoint.
                    let _ = run_on_game_thread(
                        GameOp::Teleport {
                            name: name.clone(),
                            x: glide_end.0,
                            y: glide_end.1,
                            z: glide_end.2,
                            heading: glide_heading,
                        },
                        Duration::from_secs(5),
                    );
                    if *measure {
                        let elapsed = started_at.elapsed().as_secs_f64();
                        let frames_end = crate::frames_begun();
                        let delta_frames = frames_end.saturating_sub(frames_start);
                        let avg_fps = if elapsed > 0.0 { delta_frames as f64 / elapsed } else { 0.0 };
                        tracing::info!(
                            spot = %name,
                            elapsed_s = format_args!("{elapsed:.2}"),
                            frames = delta_frames,
                            avg_fps = format_args!("{avg_fps:.2}"),
                            "BENCH_SPOT_END"
                        );
                    }
                }
                Step::Measure { name, settle_s, seconds } => {
                    if *settle_s > 0.0 {
                        tracing::info!(spot = %name, settle_s, "BENCH_SPOT_SETTLE: waiting for streaming/pipelines to settle");
                        std::thread::sleep(Duration::from_secs_f64(*settle_s));
                    }
                    let frames_start = crate::frames_begun();
                    let pose_start = read_player_pose(base).map(|(p, _)| p);
                    tracing::info!(
                        spot = %name,
                        seconds,
                        frames_start,
                        x = pose_start.map(|p| p.x).unwrap_or(f32::NAN),
                        y = pose_start.map(|p| p.y).unwrap_or(f32::NAN),
                        z = pose_start.map(|p| p.z).unwrap_or(f32::NAN),
                        "BENCH_SPOT_START"
                    );
                    let measure_start = Instant::now();
                    std::thread::sleep(Duration::from_secs_f64((*seconds).max(0.1)));
                    let elapsed = measure_start.elapsed().as_secs_f64();
                    let frames_end = crate::frames_begun();
                    let delta_frames = frames_end.saturating_sub(frames_start);
                    let avg_fps = if elapsed > 0.0 { delta_frames as f64 / elapsed } else { 0.0 };
                    tracing::info!(
                        spot = %name,
                        elapsed_s = format_args!("{elapsed:.2}"),
                        frames = delta_frames,
                        avg_fps = format_args!("{avg_fps:.2}"),
                        "BENCH_SPOT_END"
                    );
                }
                Step::Exit => {
                    tracing::info!(
                        total_s = format_args!("{:.1}", run_start.elapsed().as_secs_f64()),
                        "BENCH_COMPLETE: flushing caches and exiting cleanly"
                    );
                    clear_pad_state();
                    crate::known_pipelines::flush();
                    victory_recomp::log_summary();
                    std::thread::sleep(Duration::from_millis(500));
                    // SAFETY: intentional clean benchmark termination after flushing caches/logs.
                    unsafe { windows_sys::Win32::System::Threading::ExitProcess(0) };
                }
            }
        }
        clear_pad_state();
        tracing::info!(
            total_s = format_args!("{:.1}", run_start.elapsed().as_secs_f64()),
            "BENCH_COMPLETE: all steps finished"
        );
    }

    pub(super) fn start(base: usize) {
        if base == 0 {
            return;
        }
        let bench_env = std::env::var("VICTORY_BENCH").ok().filter(|v| !v.trim().is_empty());
        let coords_env = std::env::var("VICTORY_BENCH_COORDS").ok().as_deref() == Some("1");
        if bench_env.is_none() && !coords_env {
            return;
        }
        BASE.store(base, Relaxed);
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(move || {
            let _ = std::thread::Builder::new().name("victory-bench".into()).spawn(move || {
                // Wait briefly for the title image and hooks to settle (same as `title_cheats`).
                std::thread::sleep(Duration::from_secs(1));
                let _ = VERIFIED.set(verify(base));
                if coords_env || bench_env.is_some() {
                    spawn_coords_watcher(base);
                }
                if let Some(spec) = bench_env {
                    match load_bench_config(&spec) {
                        Ok(cfg) => run_script(base, spec, cfg),
                        Err(why) => tracing::error!(spec = %spec, why = %why, "BENCH_ERROR: failed to load benchmark config"),
                    }
                }
            });
        });
    }
}

/// Starts the benchmark runner and/or coordinate bookmarker if enabled via
/// `VICTORY_BENCH` or `VICTORY_BENCH_COORDS=1`. Zero overhead when unset.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn start(base: usize) {
    title::start(base);
}

/// Game task-queue call-in (`victory_loader::queue_hook`). Single atomic load when idle.
#[cfg(all(windows, target_arch = "x86_64"))]
#[inline]
pub(crate) fn queue_point() {
    title::queue_point();
}

/// Game update-thread call-in (`title_settings::update_hook`). Single atomic load when idle.
#[cfg(all(windows, target_arch = "x86_64"))]
#[inline]
pub(crate) fn update_point() {
    title::update_point();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sector_pack_unpack_round_trips_across_quadrants() {
        let cases = [
            (0.0f32, 0.0f32, 0.0f32),
            (31.99, -31.99, 12.5),
            (32.0, -32.0, -4.25),
            (1234.56, -7890.12, 45.75),
            (-4096.25, 8192.75, 250.0),
            (15.25, 64.0, -10.5),
        ];
        for (x, y, z) in cases {
            let packed = pack_sector_pos(x, y, z);
            let (ux, uy, uz) = unpack_sector_pos(packed);
            assert!((ux - x).abs() < 1e-3, "x mismatch for ({x},{y},{z}): got {ux}");
            assert!((uy - y).abs() < 1e-3, "y mismatch for ({x},{y},{z}): got {uy}");
            assert!((uz - z).abs() < 1e-5, "z mismatch for ({x},{y},{z}): got {uz}");
            assert!(packed[0].abs() < 32.0, "local x out of sector range: {}", packed[0]);
            assert!(packed[1].abs() < 32.0, "local y out of sector range: {}", packed[1]);
        }
    }

    #[test]
    fn teleport_mat34_preserves_w_lanes_and_heading_round_trips() {
        let existing = Mat34 {
            cols: [
                [1.0, 0.0, 0.0, f32::from_bits(0x3f80_0001)],
                [0.0, 1.0, 0.0, f32::from_bits(0x1234_5678)],
                [0.0, 0.0, 1.0, f32::from_bits(0x0000_0042)],
                [0.0, 0.0, 0.0, 0.0],
            ],
        };
        for deg in [0.0f32, 45.0, 90.0, 180.0, 270.0, 315.0] {
            let m = Mat34::for_teleport(&existing, 512.5, -1024.25, 18.0, Some(deg));
            assert_eq!(m.cols[0][3].to_bits(), existing.cols[0][3].to_bits());
            assert_eq!(m.cols[1][3].to_bits(), existing.cols[1][3].to_bits());
            assert_eq!(m.cols[2][3].to_bits(), existing.cols[2][3].to_bits());
            let got = heading_from_forward(m.cols[1][0], m.cols[1][1]);
            assert!((got - deg).abs() < 1e-3, "heading {deg} -> {got}");
            let (ux, uy, uz) = unpack_sector_pos(m.cols[3]);
            assert!((ux - 512.5).abs() < 1e-3);
            assert!((uy + 1024.25).abs() < 1e-3);
            assert!((uz - 18.0).abs() < 1e-5);
        }
    }

    #[test]
    fn parses_spot_bookmarks_into_full_benchmark_pipeline() {
        let toml = r#"
            # Saved spots
            settle_s = 4.0
            measure_s = 12.0
            hour = 14
            weather = 2

            [[spot]]
            name = "downtown"
            x = 100.5
            y = -200.25
            z = 22.0
            heading = 90.0

            [[spot]]
            name = "beach"
            x = -500.0
            y = 800.0
            z = 5.5
        "#;
        let cfg = parse_config(toml).expect("valid config");
        assert_eq!(cfg.steps.len(), 9);
        assert!(matches!(cfg.steps[0], Step::WaitWorld { press_a: true, .. }));
        assert_eq!(cfg.steps[1], Step::Env { hour: Some(14), minute: 0, weather: Some(2) });
        assert_eq!(
            cfg.steps[2],
            Step::Teleport {
                name: "downtown".into(),
                x: 100.5,
                y: -200.25,
                z: 22.0,
                heading: Some(90.0),
                exit_vehicle: true,
                nudge_s: 1.0,
            }
        );
        assert_eq!(cfg.steps[3], Step::Measure { name: "downtown_idle".into(), settle_s: 4.0, seconds: 12.0 });
        assert!(matches!(
            &cfg.steps[4],
            Step::Glide { name, start: Some((100.5, -200.25, 22.0)), end: None, heading: Some(90.0), seconds: Some(15.0), .. }
                if name == "downtown_cruise"
        ));
        assert_eq!(
            cfg.steps[5],
            Step::Teleport {
                name: "beach".into(),
                x: -500.0,
                y: 800.0,
                z: 5.5,
                heading: None,
                exit_vehicle: true,
                nudge_s: 1.0,
            }
        );
        assert_eq!(cfg.steps[6], Step::Measure { name: "beach_idle".into(), settle_s: 4.0, seconds: 12.0 });
        assert!(matches!(
            &cfg.steps[7],
            Step::Glide { name, start: Some((-500.0, 800.0, 5.5)), end: None, heading: None, seconds: Some(15.0), .. }
                if name == "beach_cruise"
        ));
        assert_eq!(cfg.steps[8], Step::Exit);
    }

    #[test]
    fn parses_explicit_steps_and_gamepad_buttons() {
        let toml = r#"
            auto_exit = false

            [[step]]
            type = "press"
            buttons = ["A", "RB"]
            hold_ms = 200
            after_ms = 300
            repeat = 2

            [[step]]
            type = "hold"
            name = "pan"
            rx = 0.5
            ly = 1.0
            rt = 0.75
            seconds = 3.5
        "#;
        let cfg = parse_config(toml).expect("valid config");
        assert_eq!(cfg.steps.len(), 2);
        assert_eq!(
            cfg.steps[0],
            Step::Press { buttons: BTN_A | BTN_RIGHT_SHOULDER, hold_ms: 200, after_ms: 300, repeat: 2 }
        );
        assert_eq!(
            cfg.steps[1],
            Step::Hold {
                name: "pan".into(),
                pad: BenchPad {
                    buttons: 0,
                    left_trigger: 0.0,
                    right_trigger: 0.75,
                    left_x: 0.0,
                    left_y: 1.0,
                    right_x: 0.5,
                    right_y: 0.0,
                },
                seconds: 3.5,
            }
        );
    }

    #[test]
    fn bookmark_format_round_trips_through_parser() {
        let snippet = format_bookmark_toml(
            "spot_1",
            WorldPos { x: 42.25, y: -99.5, z: 12.0, heading_deg: 135.5 },
        );
        let cfg = parse_config(&snippet).expect("parse formatted bookmark");
        assert!(cfg.steps.iter().any(|s| matches!(
            s,
            Step::Teleport { name, x, y, z, heading: Some(h), .. }
                if name == "spot_1" && (*x - 42.25).abs() < 0.02 && (*y + 99.5).abs() < 0.02 && (*z - 12.0).abs() < 0.02 && (*h - 135.5).abs() < 0.2
        )));
    }

    #[test]
    fn forward_endpoint_and_lerp_match_heading_convention() {
        for deg in [0.0f32, 45.0, 90.0, 180.0, 270.0, 315.0] {
            let (ex, ey) = forward_endpoint(10.0, -20.0, deg, 100.0);
            let got = heading_from_forward(ex - 10.0, ey + 20.0);
            assert!((got - deg).abs() < 1e-3, "heading {deg} -> {got}");
            let dist = (ex - 10.0).hypot(ey + 20.0);
            assert!((dist - 100.0).abs() < 1e-3);
        }
        let mid = lerp_pos((0.0, 10.0, 20.0), (100.0, -30.0, 40.0), 0.25);
        assert!((mid.0 - 25.0).abs() < 1e-5);
        assert!((mid.1 - 0.0).abs() < 1e-5);
        assert!((mid.2 - 25.0).abs() < 1e-5);
    }

    #[test]
    fn parses_glide_steps_and_world_settle() {
        let toml = r#"
            world_settle_s = 15.0
            auto_exit = false

            [[step]]
            type = "glide"
            name = "strip_run"
            x = 10.0
            y = 20.0
            z = 30.0
            to_x = 10.0
            to_y = 470.0
            to_z = 35.0
            speed = 30.0
            z_offset = 6.0

            [[step]]
            type = "noclip"
            name = "return_run"
            speed = 25.0
            distance = 250.0
            reverse = true
        "#;
        let cfg = parse_config(toml).expect("parse glide");
        assert!((cfg.world_settle_s - 15.0).abs() < 1e-6);
        assert_eq!(cfg.steps.len(), 2);
        assert!(matches!(
            &cfg.steps[0],
            Step::Glide { name, start: Some((10.0, 20.0, 30.0)), end: Some((10.0, 470.0, 35.0)), speed, z_offset, measure: true, .. }
                if name == "strip_run" && (*speed - 30.0).abs() < 1e-4 && (*z_offset - 6.0).abs() < 1e-4
        ));
        assert!(matches!(
            &cfg.steps[1],
            Step::Glide { name, start: None, end: None, heading_offset, seconds: Some(s), .. }
                if name == "return_run" && (*heading_offset - 180.0).abs() < 1e-4 && (*s - 10.0).abs() < 1e-4
        ));
    }

    #[test]
    fn pad_state_injection_activates_and_clears() {
        clear_pad_state();
        assert_eq!(pad_state(), None);
        let p = BenchPad { buttons: BTN_A, right_x: 0.5, ..BenchPad::default() };
        set_pad_state(p);
        assert_eq!(pad_state(), Some(p));
        clear_pad_state();
        assert_eq!(pad_state(), None);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn title_checks_match_game_exe_if_present() {
        for c in &title::CHECKS {
            assert_eq!(c.hex.len() % 2, 0, "odd hex length for {}", c.what);
            assert!(c.hex.len() <= 512, "hex exceeds asset policy limit for {}", c.what);
            assert_eq!(title::bytes(c.hex).len(), c.hex.len() / 2);
        }
        let Ok(path) = std::env::var("VICTORY_TEST_GAME_EXE") else {
            return;
        };
        let raw = std::fs::read(&path).expect("read VICTORY_TEST_GAME_EXE");
        let pe = victory_pe::ImageInfo::parse(&raw).expect("parse PE");
        for c in &title::CHECKS {
            let expected = title::bytes(c.hex);
            let sec = pe
                .sections
                .iter()
                .find(|s| {
                    let va = s.rva as usize;
                    let len = (s.virtual_size.max(s.file_size)) as usize;
                    c.at >= va && c.at + expected.len() <= va + len
                })
                .unwrap_or_else(|| panic!("no section for {} at {:#x}", c.what, c.at));
            let off = sec.file_offset as usize + (c.at - sec.rva as usize);
            assert_eq!(
                &raw[off..off + expected.len()],
                expected.as_slice(),
                "code check '{}' at +{:#x} did not match {}",
                c.what,
                c.at,
                path
            );
        }
    }
}
