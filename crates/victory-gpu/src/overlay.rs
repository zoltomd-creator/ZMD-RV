//! The overlay on the picture: a compact stats HUD and a menu for looking
//! into the run and changing settings while playing, drawn with egui by a
//! painter of ours ([`paint`]) on the swap chain's buffer right before it is
//! presented (`crate::host` presenter, `host/panel.rs`).
//!
//! `VICTORY_OVERLAY` (on unless `0`): with it off neither shows, and F1/F3
//! do nothing.
//! - F3 shows and hides the HUD, and remembers its open/closed state across
//!   restarts in `overlay.txt` (`VICTORY_PANEL=1` or `0` overrides it).
//! - F1 opens and closes the menu (Esc closes it too). While it is open it
//!   has the keyboard and the mouse: the title gets neither (the window's
//!   input messages stop at our window procedure, [`input::message`], and
//!   the emulated GameInput reads every key, button and stick as released,
//!   `victory_hle::modules::gameinput`), and the cursor shows.
//!
//! `VICTORY_OVERLAY_SCALE=<factor>` scales both (default 1; the size also
//! follows the picture's height: 1 at 1080 lines).
//!
//! Hidden, a frame costs a look at two flags.

pub mod feed;
pub mod input;
pub(crate) mod paint;
pub mod picker;
#[cfg(all(test, feature = "diagnostics"))]
mod shots;
pub(crate) mod ui;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Whether the overlay is there at all (`VICTORY_OVERLAY`, on unless `0`).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_OVERLAY").is_none_or(|v| v != "0"))
}

/// Public check for whether the overlay is enabled (used by `XUser` to decide
/// whether the in-game Account Picker modal can be shown).
pub fn is_enabled() -> bool {
    enabled()
}

/// Whether a card says what the start is doing, from the first present
/// until the title draws its world (`VICTORY_STARTUP_CARD`, `0` or `1`; else
/// what the menu's "Startup card" saved last ([`saved`]); off by default).
pub(crate) fn startup_card() -> bool {
    enabled() && crate::live::STARTUP_CARD.get()
}

/// The overlay's settings kept from run to run: `key=value` lines in
/// `%LOCALAPPDATA%\revictory\overlay.txt`.
fn settings_file() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("revictory").join("overlay.txt"))
}

/// The value saved for `key`, if any.
pub(crate) fn saved(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(settings_file()?).ok()?;
    text.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_owned())
    })
}

/// [`saved`], for the start of a run (the FSR profile and version the
/// menu chose for the next start, read by the launcher).
pub fn saved_setting(key: &str) -> Option<String> {
    saved(key)
}

/// Saves `key=value`, keeping the other keys.
pub(crate) fn save(key: &str, value: &str) {
    let Some(path) = settings_file() else { return };
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> =
        old.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key)).map(str::to_owned).collect();
    lines.push(format!("{key}={value}"));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, lines.join("\n") + "\n") {
        tracing::warn!(error = %e, path = %path.display(), "overlay: the settings could not be saved");
    }
}

/// The HUD is shown.
static HUD: AtomicBool = AtomicBool::new(false);
/// The menu is open (and has the input).
static MENU: AtomicBool = AtomicBool::new(false);

/// Resolves whether the F3 HUD starts shown: explicit `VICTORY_PANEL` env var
/// wins; otherwise falls back to the persisted `hud_shown` setting in
/// `overlay.txt` (default off on first run).
fn hud_initial_state(env_panel: Option<&std::ffi::OsStr>, saved_shown: Option<&str>) -> bool {
    if let Some(v) = env_panel {
        return !matches!(v.to_string_lossy().trim().to_ascii_lowercase().as_str(), "" | "0" | "off" | "false");
    }
    saved_shown.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
}

fn hud_at_start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let env = std::env::var_os("VICTORY_PANEL");
        let saved_val = saved("hud_shown");
        if hud_initial_state(env.as_deref(), saved_val.as_deref()) {
            HUD.store(true, Relaxed);
        }
    });
}

/// Whether the compact HUD is shown.
pub(crate) fn hud_shown() -> bool {
    hud_at_start();
    enabled() && HUD.load(Relaxed)
}

/// Whether the menu is open.
pub(crate) fn menu_open() -> bool {
    enabled() && MENU.load(Relaxed)
}

/// Whether the menu or in-game Account Picker has the keyboard and the mouse:
/// the title must not get them (its window's input messages and the emulated
/// GameInput's readings).
pub fn captured() -> bool {
    MENU.load(Relaxed) || picker::is_open()
}

/// Sets the F3 HUD visibility and persists it to `overlay.txt` across restarts.
pub(crate) fn set_hud(shown: bool) {
    hud_at_start();
    if HUD.swap(shown, Relaxed) != shown {
        save("hud_shown", if shown { "1" } else { "0" });
        tracing::info!(shown, "overlay: the HUD (F3)");
    }
}

pub(crate) fn toggle_hud() {
    hud_at_start();
    let shown = !HUD.fetch_xor(true, Relaxed);
    save("hud_shown", if shown { "1" } else { "0" });
    tracing::info!(shown, "overlay: the HUD (F3)");
}

pub(crate) fn set_menu(open: bool) {
    if !enabled() || MENU.swap(open, Relaxed) == open {
        return;
    }
    tracing::info!(open, "overlay: the menu (F1); while open the title gets no keyboard or mouse");
    input::menu_changed(open);
}

/// The upscaler serving the title's FidelityFX, as the Stats tab names it
/// (`victory_hle::modules::fidelityfx`); `None`: the title's own.
static UPSCALER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Names the upscaler for the Stats tab (read-only there).
pub fn set_upscaler(line: String) {
    *UPSCALER.lock().unwrap_or_else(|e| e.into_inner()) = Some(line);
}

/// The FSR version the menu chose while playing (3 or 4; 0: none chosen).
static FSR_VERSION: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub(crate) fn choose_fsr_version(version: &str) {
    let version = if version == "4" { 4 } else { 3 };
    FSR_VERSION.store(version, std::sync::atomic::Ordering::Relaxed);
}

/// The FSR version the menu chose while playing: 3 or 4.
pub fn fsr_version_chosen() -> Option<u8> {
    match FSR_VERSION.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        version => Some(version),
    }
}

/// Told the frame interval in milliseconds whenever the menu changes it
/// (0: no wait), so the title's own limiter and step follow.
static ON_INTERVAL: std::sync::OnceLock<Box<dyn Fn(f64) + Send + Sync>> = std::sync::OnceLock::new();

pub fn on_frame_interval(f: impl Fn(f64) + Send + Sync + 'static) {
    let _ = ON_INTERVAL.set(Box::new(f));
}

pub(crate) fn frame_interval(ms: f64) {
    if let Some(f) = ON_INTERVAL.get() {
        f(ms);
    }
}

/// What [`set_upscaler`] named last.
pub(crate) fn upscaler() -> Option<String> {
    UPSCALER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Pixels per egui point for a picture `height` lines high, at the scale
/// asked for (`crate::live::OVERLAY_SCALE`, from `VICTORY_OVERLAY_SCALE`).
pub(crate) fn pixels_per_point(height: u32, user: f32) -> f32 {
    ((height as f32 / 1080.0).clamp(0.75, 3.0) * user).clamp(0.5, 6.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_follows_the_picture() {
        assert_eq!(pixels_per_point(1080, 1.0), 1.0);
        assert_eq!(pixels_per_point(2160, 1.0), 2.0);
        assert_eq!(pixels_per_point(720, 1.0), 0.75);
        assert_eq!(pixels_per_point(1440, 1.5), 2.0);
    }

    #[test]
    fn hud_visibility_persists_with_env_override() {
        use std::ffi::OsStr;
        assert!(!hud_initial_state(None, None));
        assert!(!hud_initial_state(None, Some("0")));
        assert!(hud_initial_state(None, Some("1")));
        assert!(hud_initial_state(Some(OsStr::new("1")), Some("0")));
        assert!(!hud_initial_state(Some(OsStr::new("0")), Some("1")));
    }
}
