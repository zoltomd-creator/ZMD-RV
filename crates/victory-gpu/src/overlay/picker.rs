//! In-game Account Picker overlay: shown when the title invokes
//! `XUserAddAsync` without `AddDefaultUserSilently` (e.g. pressing **Y —
//! Account Picker** on GTA VI's title screen).
//!
//! Styled after the native GTA VI dusk-plum UI and navigable with Xbox
//! controller (D-Pad / Left Stick / A / B), keyboard (Arrows / Enter / Esc),
//! or mouse. While open, [`super::captured`] returns `true` so all title input
//! is cleanly paused.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};

use egui::epaint::CornerRadius;
use egui::{Align, Align2, Color32, FontId, Key, Layout, Margin, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, pos2, vec2};

/// One selectable save profile shown in the in-game Account Picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerEntry {
    /// Profile identifier (`"Default"` or custom profile name).
    pub name: String,
    /// Gamertag shown in-game (`"Player"` for Default, or `name`).
    pub gamertag: String,
    /// True for the built-in `"Default"` profile.
    pub is_default: bool,
    /// Human-readable save size (e.g. `"14.2 MB"` or `"Empty"`).
    pub size_text: String,
    /// Number of save files in this profile.
    pub files: usize,
}

/// Outcome returned to `XUserAddAsync` when the user closes the Account Picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerResult {
    /// User chose an existing profile by `name`.
    Selected(String),
    /// User created a new profile (`name`, optional `copy_from` source profile).
    Create { name: String, copy_from: Option<String> },
    /// User renamed an existing custom profile (`old_name` → `new_name`).
    Rename { old_name: String, new_name: String },
    /// User pressed Cancel / Esc / B.
    Cancelled,
}

/// Controller navigation event fed from XInput while the picker is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadNav {
    Up,
    Down,
    Confirm,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    List,
    Create,
    Rename { old_name: String },
}

struct Session {
    entries: Vec<PickerEntry>,
    active_name: String,
    /// Index of the highlighted row (`0..entries.len()` for profiles,
    /// `entries.len()` for the "+ New Profile" action row).
    selected: usize,
    mode: Mode,
    new_name: String,
    copy_from_active: bool,
    error: Option<String>,
    focus_input: bool,
    pad_queue: VecDeque<PadNav>,
    result: Option<PickerResult>,
}

static OPEN: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<Session>> = Mutex::new(None);
static DONE: Condvar = Condvar::new();

/// Fast atomic check: whether the in-game Account Picker modal is currently open.
pub fn is_open() -> bool {
    OPEN.load(Relaxed)
}

/// Opens the in-game Account Picker modal and blocks the calling worker thread
/// until the player picks a profile, creates one, or cancels.
///
/// Returns `PickerResult::Cancelled` immediately if the overlay is disabled or
/// another picker session is already open.
pub fn open(entries: Vec<PickerEntry>, active_name: &str) -> PickerResult {
    if !super::enabled() {
        return PickerResult::Cancelled;
    }
    // Close the F1 menu if it happened to be open so the picker stands cleanly alone.
    super::set_menu(false);
    let initial = entries
        .iter()
        .position(|e| e.name.eq_ignore_ascii_case(active_name))
        .unwrap_or(0);
    {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return PickerResult::Cancelled;
        }
        *guard = Some(Session {
            entries,
            active_name: active_name.to_owned(),
            selected: initial,
            mode: Mode::List,
            new_name: String::new(),
            copy_from_active: false,
            error: None,
            focus_input: false,
            pad_queue: VecDeque::new(),
            result: None,
        });
        OPEN.store(true, Relaxed);
    }
    super::input::menu_changed(true);

    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let outcome = loop {
        match guard.as_mut().and_then(|s| s.result.take()) {
            Some(res) => break res,
            None if guard.is_none() => break PickerResult::Cancelled,
            None => {
                guard = DONE.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    };
    *guard = None;
    OPEN.store(false, Relaxed);
    drop(guard);
    super::input::menu_changed(false);
    outcome
}

/// Cancels any active Account Picker session (e.g. Esc key or `XAsyncCancel`).
pub fn cancel() {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = guard.as_mut() {
        if session.mode != Mode::List {
            session.mode = Mode::List;
            session.error = None;
            return;
        }
        session.result = Some(PickerResult::Cancelled);
        DONE.notify_all();
    }
}

/// Pushes a gamepad navigation event into the active Account Picker.
pub fn push_nav(nav: PadNav) {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = guard.as_mut() {
        session.pad_queue.push_back(nav);
    }
}

fn validate_inline_name(raw: &str, entries: &[PickerEntry], ignore_name: Option<&str>) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("Enter a profile name.".to_owned());
    }
    if name.len() > 24 {
        return Err("Name must be 24 characters or fewer.".to_owned());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
    {
        return Err("Use letters, numbers, spaces, - or _ only.".to_owned());
    }
    if name.eq_ignore_ascii_case("Default") || name.eq_ignore_ascii_case("Player") {
        return Err(format!("\"{name}\" is reserved for the default profile."));
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.iter().any(|r| name.eq_ignore_ascii_case(r)) {
        return Err(format!("\"{name}\" is a reserved Windows name."));
    }
    if entries.iter().any(|e| {
        e.name.eq_ignore_ascii_case(name)
            && !ignore_name.is_some_and(|ign| e.name.eq_ignore_ascii_case(ign))
    }) {
        return Err(format!("Profile \"{name}\" already exists."));
    }
    Ok(name.to_owned())
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    let a16 = a as u16;
    Color32::from_rgba_premultiplied(
        ((r as u16 * a16 + 127) / 255) as u8,
        ((g as u16 * a16 + 127) / 255) as u8,
        ((b as u16 * a16 + 127) / 255) as u8,
        a,
    )
}

const SCRIM: Color32 = rgba(12, 6, 22, 168);
const CARD_TOP: Color32 = rgba(58, 28, 78, 246);
const CARD_BOT: Color32 = rgba(34, 16, 52, 250);
const PANEL_DARK: Color32 = rgba(18, 9, 30, 175);
const INK_DARK: Color32 = Color32::from_rgb(28, 16, 38);
const TEXT: Color32 = Color32::from_rgb(248, 244, 252);
const SUBTEXT: Color32 = Color32::from_rgb(218, 206, 232);
const DIM: Color32 = Color32::from_rgb(176, 160, 196);
const ROSE: Color32 = Color32::from_rgb(246, 138, 178);
const ROSE_TOGGLE: Color32 = Color32::from_rgb(244, 108, 158);
const TEAL: Color32 = Color32::from_rgb(68, 218, 202);
const AMBER: Color32 = Color32::from_rgb(255, 198, 96);
const HAIRLINE: Color32 = rgba(255, 255, 255, 42);
const BORDER_CRISP: Color32 = rgba(255, 255, 255, 56);

fn paint_card_backdrop(painter: &egui::Painter, rect: Rect) {
    let mut mesh = egui::epaint::Mesh::default();
    let v = |p: Pos2, color: Color32| egui::epaint::Vertex { pos: p, uv: Pos2::ZERO, color };
    mesh.vertices.push(v(rect.left_top(), CARD_TOP));
    mesh.vertices.push(v(rect.right_top(), CARD_TOP));
    mesh.vertices.push(v(rect.right_bottom(), CARD_BOT));
    mesh.vertices.push(v(rect.left_bottom(), CARD_BOT));
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
    painter.rect_stroke(rect, CornerRadius::same(4), Stroke::new(1.0_f32, BORDER_CRISP), StrokeKind::Inside);
    painter.line_segment(
        [pos2(rect.left(), rect.top() + 1.0), pos2(rect.right(), rect.top() + 1.0)],
        Stroke::new(2.0_f32, ROSE_TOGGLE),
    );
}

fn paint_selection_bar(painter: &egui::Painter, rect: Rect) {
    let mut mesh = egui::epaint::Mesh::default();
    let v = |p: Pos2, color: Color32| egui::epaint::Vertex { pos: p, uv: Pos2::ZERO, color };
    let left_col = Color32::from_rgba_unmultiplied(255, 255, 255, 245);
    let right_col = Color32::from_rgba_unmultiplied(245, 232, 248, 210);
    mesh.vertices.push(v(rect.left_top(), left_col));
    mesh.vertices.push(v(rect.right_top(), right_col));
    mesh.vertices.push(v(rect.right_bottom(), right_col));
    mesh.vertices.push(v(rect.left_bottom(), left_col));
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

/// Draws the in-game Account Picker modal if open.
pub(crate) fn draw(ctx: &egui::Context) {
    if !is_open() {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(session) = guard.as_mut() else {
        return;
    };
    if session.result.is_some() {
        return;
    }

    // Drain keyboard & gamepad navigation events.
    let total_rows = session.entries.len() + 1; // +1 for "+ NEW PROFILE"
    let mut navs: Vec<PadNav> = session.pad_queue.drain(..).collect();
    let mut start_rename_selected = false;
    if session.mode == Mode::List {
        ctx.input(|i| {
            if i.key_pressed(Key::ArrowUp) || i.key_pressed(Key::W) {
                navs.push(PadNav::Up);
            }
            if i.key_pressed(Key::ArrowDown) || i.key_pressed(Key::S) {
                navs.push(PadNav::Down);
            }
            if i.key_pressed(Key::Enter) || i.key_pressed(Key::Space) {
                navs.push(PadNav::Confirm);
            }
            if i.key_pressed(Key::F2) {
                start_rename_selected = true;
            }
            if i.key_pressed(Key::Escape) {
                navs.push(PadNav::Cancel);
            }
        });
    } else {
        ctx.input(|i| {
            if i.key_pressed(Key::Escape) {
                navs.push(PadNav::Cancel);
            }
        });
    }

    if start_rename_selected
        && session.mode == Mode::List
        && let Some(entry) = session.entries.get(session.selected)
        && !entry.is_default
    {
        session.new_name = entry.name.clone();
        session.mode = Mode::Rename { old_name: entry.name.clone() };
        session.error = None;
        session.focus_input = true;
    }

    for nav in navs {
        if session.mode != Mode::List {
            if nav == PadNav::Cancel {
                session.mode = Mode::List;
                session.error = None;
            }
            continue;
        }
        match nav {
            PadNav::Up => {
                session.selected = (session.selected + total_rows - 1) % total_rows;
            }
            PadNav::Down => {
                session.selected = (session.selected + 1) % total_rows;
            }
            PadNav::Confirm => {
                if session.selected < session.entries.len() {
                    let chosen = session.entries[session.selected].name.clone();
                    session.result = Some(PickerResult::Selected(chosen));
                    DONE.notify_all();
                    return;
                } else {
                    session.mode = Mode::Create;
                    session.new_name.clear();
                    session.error = None;
                    session.focus_input = true;
                }
            }
            PadNav::Cancel => {
                session.result = Some(PickerResult::Cancelled);
                DONE.notify_all();
                return;
            }
        }
    }

    // Full-screen translucent scrim behind the modal.
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::new("victory_account_picker_scrim"))
        .fixed_pos(screen.min)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(rect, CornerRadius::ZERO, SCRIM);
        });

    let card_w = 500.0_f32.min(screen.width() - 48.0);
    egui::Window::new("victory_account_picker")
        .title_bar(false)
        .resizable(false)
        .collapsible(false)
        .movable(false)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .min_width(card_w)
        .max_width(card_w)
        .order(egui::Order::Tooltip)
        .frame(egui::Frame::NONE.inner_margin(Margin::same(22)))
        .show(ctx, |ui| {
            let rect = ui.max_rect().expand(22.0);
            paint_card_backdrop(ui.painter(), rect);

            // Header
            ui.horizontal(|ui| {
                ui.label(RichText::new("ACCOUNT PICKER").font(FontId::proportional(19.0)).strong().color(TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} PROFILE{}", session.entries.len(), if session.entries.len() == 1 { "" } else { "S" }))
                            .font(FontId::proportional(11.0))
                            .strong()
                            .color(ROSE),
                    );
                });
            });
            ui.add_space(2.0);
            let subtitle = match &session.mode {
                Mode::Create => "Create a new isolated save profile. Your Default saves stay untouched.".to_owned(),
                Mode::Rename { old_name } => format!("Rename save profile \"{old_name}\" without losing its saves."),
                Mode::List => "Choose a save profile. Each profile keeps its own separate saves.".to_owned(),
            };
            ui.label(
                RichText::new(subtitle)
                    .font(FontId::proportional(12.5))
                    .color(SUBTEXT),
            );
            ui.add_space(12.0);
            let sep = ui.allocate_space(vec2(ui.available_width(), 1.0)).1;
            ui.painter().line_segment([sep.left_center(), sep.right_center()], Stroke::new(1.0_f32, HAIRLINE));
            ui.add_space(10.0);

            match session.mode.clone() {
                Mode::Create => {
                    ui.label(RichText::new("PROFILE NAME").font(FontId::proportional(11.0)).strong().color(DIM));
                    ui.add_space(4.0);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut session.new_name)
                            .desired_width(ui.available_width())
                            .char_limit(24)
                            .hint_text("e.g. Testing, Story, Modded"),
                    );
                    if session.focus_input {
                        resp.request_focus();
                        session.focus_input = false;
                    }
                    let enter_submit = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

                    ui.add_space(10.0);
                    ui.checkbox(
                        &mut session.copy_from_active,
                        RichText::new(format!("Copy current saves from \"{}\"", session.active_name))
                            .font(FontId::proportional(13.0))
                            .color(TEXT),
                    );
                    if let Some(err) = &session.error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(err).font(FontId::proportional(12.0)).color(AMBER));
                    }
                    ui.add_space(14.0);

                    let mut submit = enter_submit;
                    ui.horizontal(|ui| {
                        let create_btn = egui::Button::new(
                            RichText::new("CREATE & SWITCH").font(FontId::proportional(12.5)).strong().color(INK_DARK),
                        )
                        .fill(ROSE)
                        .corner_radius(CornerRadius::same(3));
                        if ui.add_sized(vec2(160.0, 32.0), create_btn).clicked() {
                            submit = true;
                        }
                        ui.add_space(8.0);
                        let back_btn = egui::Button::new(
                            RichText::new("BACK").font(FontId::proportional(12.5)).strong().color(TEXT),
                        )
                        .fill(PANEL_DARK)
                        .stroke(Stroke::new(1.0_f32, BORDER_CRISP))
                        .corner_radius(CornerRadius::same(3));
                        if ui.add_sized(vec2(96.0, 32.0), back_btn).clicked() {
                            session.mode = Mode::List;
                            session.error = None;
                        }
                    });

                    if submit {
                        match validate_inline_name(&session.new_name, &session.entries, None) {
                            Ok(clean) => {
                                let copy_from = session.copy_from_active.then(|| session.active_name.clone());
                                session.result = Some(PickerResult::Create { name: clean, copy_from });
                                DONE.notify_all();
                            }
                            Err(e) => {
                                session.error = Some(e);
                            }
                        }
                    }
                }
                Mode::Rename { old_name } => {
                    ui.label(RichText::new("NEW PROFILE NAME").font(FontId::proportional(11.0)).strong().color(DIM));
                    ui.add_space(4.0);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut session.new_name)
                            .desired_width(ui.available_width())
                            .char_limit(24)
                            .hint_text("Enter new profile name"),
                    );
                    if session.focus_input {
                        resp.request_focus();
                        session.focus_input = false;
                    }
                    let enter_submit = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

                    if let Some(err) = &session.error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(err).font(FontId::proportional(12.0)).color(AMBER));
                    }
                    ui.add_space(14.0);

                    let mut submit = enter_submit;
                    ui.horizontal(|ui| {
                        let rename_btn = egui::Button::new(
                            RichText::new("RENAME & SELECT").font(FontId::proportional(12.5)).strong().color(INK_DARK),
                        )
                        .fill(ROSE)
                        .corner_radius(CornerRadius::same(3));
                        if ui.add_sized(vec2(160.0, 32.0), rename_btn).clicked() {
                            submit = true;
                        }
                        ui.add_space(8.0);
                        let back_btn = egui::Button::new(
                            RichText::new("BACK").font(FontId::proportional(12.5)).strong().color(TEXT),
                        )
                        .fill(PANEL_DARK)
                        .stroke(Stroke::new(1.0_f32, BORDER_CRISP))
                        .corner_radius(CornerRadius::same(3));
                        if ui.add_sized(vec2(96.0, 32.0), back_btn).clicked() {
                            session.mode = Mode::List;
                            session.error = None;
                        }
                    });

                    if submit {
                        match validate_inline_name(&session.new_name, &session.entries, Some(&old_name)) {
                            Ok(clean) => {
                                if clean == old_name {
                                    session.mode = Mode::List;
                                    session.error = None;
                                } else {
                                    session.result = Some(PickerResult::Rename { old_name, new_name: clean });
                                    DONE.notify_all();
                                }
                            }
                            Err(e) => {
                                session.error = Some(e);
                            }
                        }
                    }
                }
                Mode::List => {
                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        let mut clicked_idx: Option<usize> = None;
                        let mut rename_target: Option<String> = None;
                        for (idx, entry) in session.entries.iter().enumerate() {
                            let is_selected = session.selected == idx;
                            let is_active = entry.name.eq_ignore_ascii_case(&session.active_name);
                            let row_h = 46.0;
                            let (row_rect, resp) =
                                ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                            if resp.hovered() {
                                session.selected = idx;
                            }
                            if is_selected {
                                paint_selection_bar(ui.painter(), row_rect);
                            } else {
                                ui.painter().line_segment(
                                    [row_rect.left_bottom(), row_rect.right_bottom()],
                                    Stroke::new(1.0_f32, HAIRLINE),
                                );
                            }
                            let fg = if is_selected { INK_DARK } else { TEXT };
                            let sub_fg = if is_selected { Color32::from_rgb(76, 56, 94) } else { DIM };

                            let title = if entry.is_default {
                                format!("{}  (Default)", entry.gamertag)
                            } else {
                                entry.gamertag.clone()
                            };
                            ui.painter().text(
                                pos2(row_rect.left() + 14.0, row_rect.top() + 14.0),
                                Align2::LEFT_CENTER,
                                &title,
                                FontId::proportional(14.5),
                                fg,
                            );
                            let detail = if entry.files == 0 {
                                "New game (no saves yet)".to_owned()
                            } else {
                                format!(
                                    "{}  \u{00b7}  {} file{}",
                                    entry.size_text,
                                    entry.files,
                                    if entry.files == 1 { "" } else { "s" }
                                )
                            };
                            ui.painter().text(
                                pos2(row_rect.left() + 14.0, row_rect.bottom() - 12.0),
                                Align2::LEFT_CENTER,
                                &detail,
                                FontId::proportional(11.5),
                                sub_fg,
                            );

                            let mut right_edge = row_rect.right() - 12.0;
                            if is_active {
                                let badge = Rect::from_center_size(
                                    pos2(right_edge - 30.0, row_rect.center().y),
                                    vec2(60.0, 20.0),
                                );
                                let badge_bg = if is_selected { ROSE_TOGGLE } else { rgba(246, 138, 178, 48) };
                                let badge_fg = if is_selected { TEXT } else { ROSE };
                                ui.painter().rect_filled(badge, CornerRadius::same(3), badge_bg);
                                ui.painter().text(
                                    badge.center(),
                                    Align2::CENTER_CENTER,
                                    "ACTIVE",
                                    FontId::proportional(10.0),
                                    badge_fg,
                                );
                                right_edge = badge.left() - 8.0;
                            }

                            let mut rename_clicked = false;
                            if !entry.is_default {
                                let rbtn = Rect::from_center_size(
                                    pos2(right_edge - 32.0, row_rect.center().y),
                                    vec2(64.0, 22.0),
                                );
                                let rresp = ui.interact(
                                    rbtn,
                                    egui::Id::new(("victory_picker_rename", idx)),
                                    Sense::click(),
                                );
                                let rhot = rresp.hovered();
                                let rbg = if rhot {
                                    ROSE
                                } else if is_selected {
                                    rgba(34, 16, 52, 220)
                                } else {
                                    PANEL_DARK
                                };
                                let rfg = if rhot { INK_DARK } else { TEXT };
                                ui.painter().rect_filled(rbtn, CornerRadius::same(3), rbg);
                                ui.painter().rect_stroke(
                                    rbtn,
                                    CornerRadius::same(3),
                                    Stroke::new(1.0_f32, if rhot { ROSE } else { BORDER_CRISP }),
                                    StrokeKind::Inside,
                                );
                                ui.painter().text(
                                    rbtn.center(),
                                    Align2::CENTER_CENTER,
                                    "RENAME",
                                    FontId::proportional(9.5),
                                    rfg,
                                );
                                if rresp.clicked() {
                                    rename_clicked = true;
                                    rename_target = Some(entry.name.clone());
                                }
                            }

                            if resp.clicked() && !rename_clicked {
                                clicked_idx = Some(idx);
                            }
                            ui.add_space(2.0);
                        }
                        if let Some(old_name) = rename_target {
                            session.new_name = old_name.clone();
                            session.mode = Mode::Rename { old_name };
                            session.error = None;
                            session.focus_input = true;
                            return;
                        }
                        if let Some(idx) = clicked_idx {
                            let chosen = session.entries[idx].name.clone();
                            session.result = Some(PickerResult::Selected(chosen));
                            DONE.notify_all();
                            return;
                        }

                        // "+ NEW PROFILE" row at bottom of list
                        ui.add_space(6.0);
                        let new_idx = session.entries.len();
                        let is_selected = session.selected == new_idx;
                        let (row_rect, resp) =
                            ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
                        if resp.hovered() {
                            session.selected = new_idx;
                        }
                        if is_selected {
                            paint_selection_bar(ui.painter(), row_rect);
                        } else {
                            ui.painter().rect_filled(row_rect, CornerRadius::same(3), PANEL_DARK);
                            ui.painter().rect_stroke(
                                row_rect,
                                CornerRadius::same(3),
                                Stroke::new(1.0_f32, BORDER_CRISP),
                                StrokeKind::Inside,
                            );
                        }
                        ui.painter().text(
                            row_rect.center(),
                            Align2::CENTER_CENTER,
                            "+  CREATE NEW PROFILE",
                            FontId::proportional(12.5),
                            if is_selected { INK_DARK } else { TEAL },
                        );
                        if resp.clicked() {
                            session.mode = Mode::Create;
                            session.new_name.clear();
                            session.error = None;
                            session.focus_input = true;
                        }
                    });
                }
            }

            ui.add_space(12.0);
            let sep2 = ui.allocate_space(vec2(ui.available_width(), 1.0)).1;
            ui.painter().line_segment([sep2.left_center(), sep2.right_center()], Stroke::new(1.0_f32, HAIRLINE));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let can_rename_sel = session
                    .entries
                    .get(session.selected)
                    .is_some_and(|e| !e.is_default);
                let hint = match &session.mode {
                    Mode::Create => "[Enter] Create   \u{00b7}   [Esc / B] Back",
                    Mode::Rename { .. } => "[Enter] Rename   \u{00b7}   [Esc / B] Back",
                    Mode::List if can_rename_sel => {
                        "[\u{2191}\u{2193} / D-Pad] Move   \u{00b7}   [Enter / A] Select   \u{00b7}   [F2] Rename"
                    }
                    Mode::List => {
                        "[\u{2191}\u{2193} / D-Pad] Move   \u{00b7}   [Enter / A] Select   \u{00b7}   [Esc / B] Cancel"
                    }
                };
                ui.label(
                    RichText::new(hint)
                        .font(FontId::proportional(11.0))
                        .color(DIM),
                );
                if session.mode == Mode::List {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let cancel_btn = egui::Button::new(
                            RichText::new("CANCEL").font(FontId::proportional(11.0)).strong().color(SUBTEXT),
                        )
                        .fill(PANEL_DARK)
                        .stroke(Stroke::new(1.0_f32, BORDER_CRISP))
                        .corner_radius(CornerRadius::same(3));
                        if ui.add_sized(vec2(74.0, 24.0), cancel_btn).clicked() {
                            session.result = Some(PickerResult::Cancelled);
                            DONE.notify_all();
                        }
                    });
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_name_validation_matches_profile_rules() {
        let entries = vec![
            PickerEntry {
                name: "Default".into(),
                gamertag: "Player".into(),
                is_default: true,
                size_text: "Empty".into(),
                files: 0,
            },
            PickerEntry {
                name: "Testing".into(),
                gamertag: "Testing".into(),
                is_default: false,
                size_text: "Empty".into(),
                files: 0,
            },
        ];
        assert!(validate_inline_name("", &entries, None).is_err());
        assert!(validate_inline_name("default", &entries, None).is_err());
        assert!(validate_inline_name("Player", &entries, None).is_err());
        assert!(validate_inline_name("testing", &entries, None).is_err());
        assert!(validate_inline_name("../bad", &entries, None).is_err());
        assert_eq!(validate_inline_name("  Story Run  ", &entries, None).unwrap(), "Story Run");
        // Renaming "Testing" allows case-only rename while still blocking reserved names.
        assert_eq!(validate_inline_name("testing", &entries, Some("Testing")).unwrap(), "testing");
        assert!(validate_inline_name("Default", &entries, Some("Testing")).is_err());
    }
}
