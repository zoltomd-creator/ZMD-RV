//! Diagnostics: a recording of what the title presents, every frame of it, for
//! looking at what only one frame shows. F11 starts it, F11 again ends it.
//! Meanwhile each presented frame is read back (before the overlay is drawn on
//! it), made at most `VICTORY_REC_WIDE` (1920) pixels wide and kept in memory:
//! the last `VICTORY_REC_GB` (4) of them, fewer if the PC's memory runs short.
//! Nothing is compressed or written until the recording ends, so it disturbs
//! the frame times little. Then they go to a folder of its own in
//! `VICTORY_REC_FOLDER` (`%LOCALAPPDATA%\revictory\captures`): a PNG each, in
//! order, `frames.csv` (with how many parts of each look unlike the frames
//! around it: a hint, as what moves fast does too) and `events.txt`: what was
//! noted of those frames ([`note`]): the dispatches of the title's culling
//! programs ([`cull`]), reads ahead of the write they stand behind
//! (`crate::host::early`), fetches caught in the middle of a flight
//! (`crate::host::torn`). And `lists.txt`: of each frame, in the order they
//! were given to the card, the submissions, what went up ahead of them, their
//! lists with their indirect executions by pipeline ([`Exec`]): how many, how
//! many of them ran nothing and the groups of all, as the arguments stand in
//! title memory when the frame's submissions have landed. Nothing is read back
//! for that: what shaders wrote comes to title memory anyway.
//! The depth pyramid the culling tests against is kept too, of each frame, as
//! the pass that makes it leaves it (`hzb.bin`: per picture 128x64 of the
//! nearest and 128x64 of the farthest of its first level, as floats, zeros
//! where there is none), which is one copy on the card a frame:
//! `VICTORY_REC_HZB=0` leaves it out. `VICTORY_REC=0`: no key.
//!
//! Auto-catch mode (`VICTORY_REC_AUTO=1`, or `VICTORY_REC_AUTO=<min_parts>` to
//! set the tile threshold, default `6`): continuously watches a rolling 12-frame
//! ring in memory and, the instant a 1-frame flicker occurs (frame `B` diverges
//! from `B-1` and `B+1` while `B-1` and `B+1` agree), automatically saves a
//! compact 7-frame burst (`flash-f<B>-<time>`) plus an automated `diff.txt`
//! root-cause report (indirect draw/work drops, dropped executions, HZB depth
//! pyramid diff, events, and 48x27 ASCII flash heatmap) and `flash-f<B>-diff.png`
//! highlight image without pausing gameplay (`VICTORY_REC_AUTO_MAX` caps dumps
//! per session, default `10`; `VICTORY_REC_AUTO_COOLDOWN` sets frames between
//! dumps, default `45`). Manual F11 recordings also emit `diff.txt` and diff
//! PNGs whenever flashing frames are present.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, mpsc};

use windows::Win32::Graphics::Direct3D12::*;

/// Frames on their way back at most; one more is missed.
const WAITING_AT_MOST: u64 = 8;
/// Parts the picture is compared in.
const ACROSS: usize = 48;
const DOWN: usize = 27;
/// A part looks otherwise: by so much in a colour's mean; and the frames
/// around it agree: by at most this share of it.
const OTHERWISE: f32 = 14.0;
const AGREE: f32 = 0.34;
/// Frames a flash lasts at most.
const LASTS: usize = 3;
/// Rolling ring size (frames) kept in memory in `VICTORY_REC_AUTO` mode.
const AUTO_RING: usize = 12;
/// Default minimum flashing tiles (`48x27 = 1,296`) to trigger `VICTORY_REC_AUTO=1`.
const AUTO_DEFAULT_PARTS: usize = 6;
/// Default maximum auto-caught flash bundles per session.
const AUTO_DEFAULT_MAX: usize = 10;
/// Default cooldown in frames between auto-caught bundles.
const AUTO_DEFAULT_COOLDOWN: u64 = 45;

fn number(name: &str, otherwise: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(otherwise)
}

fn parse_auto_threshold(raw: Option<&str>) -> Option<usize> {
    let v = raw?.trim();
    if v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off") {
        return None;
    }
    if v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on") {
        return Some(AUTO_DEFAULT_PARTS);
    }
    v.parse::<usize>().ok().filter(|&n| n > 0)
}

/// Tile threshold for continuous auto-catch mode (`VICTORY_REC_AUTO=1` -> `Some(6)`,
/// `VICTORY_REC_AUTO=N` -> `Some(N)`), or `None` when off.
fn auto_threshold() -> Option<usize> {
    static THRESHOLD: OnceLock<Option<usize>> = OnceLock::new();
    *THRESHOLD.get_or_init(|| parse_auto_threshold(std::env::var("VICTORY_REC_AUTO").ok().as_deref()))
}

fn auto_max() -> usize {
    number("VICTORY_REC_AUTO_MAX", AUTO_DEFAULT_MAX)
}

fn auto_cooldown() -> u64 {
    number("VICTORY_REC_AUTO_COOLDOWN", AUTO_DEFAULT_COOLDOWN as usize) as u64
}

/// Nothing (0), recording, or saving.
static STATE: AtomicUsize = AtomicUsize::new(0);
const RECORDING: usize = 1;
const SAVING: usize = 2;

static AUTO_STARTED: AtomicBool = AtomicBool::new(false);
static AUTO_ACTIVE: AtomicBool = AtomicBool::new(false);
static AUTO_CAUGHT: AtomicUsize = AtomicUsize::new(0);
static AUTO_LAST_FRAME: AtomicU64 = AtomicU64::new(0);
static AUTO_LAST_PARTS: AtomicUsize = AtomicUsize::new(0);
static AUTO_LAST_MS: AtomicU64 = AtomicU64::new(0);
static AUTO_SAVING: AtomicUsize = AtomicUsize::new(0);

static WAITING: AtomicU64 = AtomicU64::new(0);
static MISSED: AtomicU64 = AtomicU64::new(0);
/// Frames kept (while recording: and how long they span, in ms), or saved and
/// to save.
static KEPT: AtomicUsize = AtomicUsize::new(0);
static SPAN: AtomicU64 = AtomicU64::new(0);
static SAVED: AtomicUsize = AtomicUsize::new(0);
/// When the last recording was saved (`now_ms`), and whether all of it was.
static DONE: AtomicU64 = AtomicU64::new(0);
static WHOLE: AtomicBool = AtomicBool::new(false);

/// A frame on its way back.
pub(crate) struct Taken {
    buffer: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    /// The title's texture it is of, for telling its buffers apart.
    texture: usize,
}

/// Read-back buffers not in use.
static FREE: Mutex<Vec<Taken>> = Mutex::new(Vec::new());

struct Job {
    taken: Taken,
    /// The submission that copies it (0: it has run).
    flown: u64,
    frame: u64,
    ms: u64,
    utc_ms: u64,
    causes: [u64; 4],
    phase: u32,
    /// What went to the card for the frame.
    went: Vec<Went>,
}

enum Told {
    Frame(Box<Job>),
    End,
}

/// What the mark on the screen says; `None`: no mark.
pub(crate) fn mark() -> Option<String> {
    match STATE.load(Relaxed) {
        RECORDING if AUTO_ACTIVE.load(Relaxed) => {
            let caught = AUTO_CAUGHT.load(Relaxed);
            let last_ms = AUTO_LAST_MS.load(Relaxed);
            if last_ms != 0 && crate::host::now_ms() < last_ms + 4000 {
                return Some(format!(
                    "FLASH CAUGHT f{} ({} parts, #{caught})",
                    AUTO_LAST_FRAME.load(Relaxed),
                    AUTO_LAST_PARTS.load(Relaxed)
                ));
            }
            let saving = AUTO_SAVING.load(Relaxed);
            if saving > 0 {
                Some(format!("AUTO-REC  saving #{caught}  (F11 stops)"))
            } else {
                Some(format!("AUTO-REC  caught {caught}  (F11 stops)"))
            }
        }
        RECORDING => Some(format!("REC  (F11 stops)  {} s", SPAN.load(Relaxed) / 1000)),
        SAVING => Some(format!("SAVING  {} %", SAVED.load(Relaxed) * 100 / KEPT.load(Relaxed).max(1))),
        _ => {
            let done = DONE.load(Relaxed);
            let shown = done != 0 && crate::host::now_ms() < done + 4000;
            shown.then(|| if WHOLE.load(Relaxed) { "SAVED" } else { "NOT SAVED (see the log)" }.to_owned())
        }
    }
}

/// Whether a key was pressed since the last look: `now` as `GetAsyncKeyState`
/// says it, `was` whether it was down then. (A tap between two looks counts;
/// its repeats while it is held do not.)
fn pressed(now: i16, was: bool) -> bool {
    !was && (now < 0 || now & 1 != 0)
}

fn begin_recording(auto: bool) {
    MISSED.store(0, Relaxed);
    KEPT.store(0, Relaxed);
    SPAN.store(0, Relaxed);
    NOTES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    WENT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    LISTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    AUTO_ACTIVE.store(auto, Relaxed);
    STATE.store(RECORDING, Relaxed);
}

/// Looks at the key, once a frame on the presenting thread.
fn look() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F11};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    if let Some(threshold) = auto_threshold()
        && !AUTO_STARTED.swap(true, Relaxed)
        && STATE.load(Relaxed) == 0
    {
        begin_recording(true);
        tracing::info!(
            frame = crate::frame::current(),
            threshold,
            max = auto_max(),
            cooldown = auto_cooldown(),
            "frame recording: auto-catch watching (VICTORY_REC_AUTO)"
        );
    }
    static WAS: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let now = unsafe { GetAsyncKeyState(i32::from(VK_F11)) };
    let was = WAS.swap(now < 0, Relaxed);
    if !pressed(now, was) {
        return;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    if process != std::process::id() || crate::overlay::captured() {
        return;
    }
    match STATE.load(Relaxed) {
        0 => {
            begin_recording(false);
            tracing::info!(frame = crate::frame::current(), "frame recording: begun (F11)");
        }
        RECORDING => {
            AUTO_ACTIVE.store(false, Relaxed);
            tracing::info!(frame = crate::frame::current(), "frame recording: ended (F11), saving");
            SAVED.store(0, Relaxed);
            STATE.store(SAVING, Relaxed);
            if !tell(Told::End) {
                STATE.store(0, Relaxed);
            }
        }
        _ => tracing::info!("frame recording: the last one is still being saved"),
    }
}

fn tell(what: Told) -> bool {
    static THREAD: OnceLock<Option<mpsc::Sender<Told>>> = OnceLock::new();
    THREAD
        .get_or_init(|| {
            let (to, from) = mpsc::channel();
            std::thread::Builder::new().name("frame rec".into()).spawn(move || keep(&from)).ok().map(|_| to)
        })
        .as_ref()
        .is_some_and(|to| to.send(what).is_ok())
}

/// How the bytes of a pixel are read.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pixel {
    Rgba,
    Bgra,
    Rgb10,
}

fn pixel(format: i32) -> Option<Pixel> {
    Some(match format {
        27..=32 => Pixel::Rgba,
        87 | 90 | 91 => Pixel::Bgra,
        23..=25 => Pixel::Rgb10,
        _ => return None,
    })
}

/// Looks at the key, and while recording records the read-back of `texture`
/// (in the copy-source state), which shows the title's texture `of`.
pub(crate) fn take(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    of: usize,
) -> Option<Taken> {
    static OFF: OnceLock<bool> = OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("VICTORY_REC").is_some_and(|v| v == "0")) {
        return None;
    }
    look();
    if STATE.load(Relaxed) != RECORDING {
        return None;
    }
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    if pixel(desc.Format.0).is_none() || WAITING.load(Relaxed) >= WAITING_AT_MOST {
        static ONCE: std::sync::Once = std::sync::Once::new();
        if pixel(desc.Format.0).is_none() {
            ONCE.call_once(|| tracing::warn!(format = desc.Format.0, "frame recording: not of this format"));
        }
        MISSED.fetch_add(1, Relaxed);
        return None;
    }
    let free = {
        let mut free = FREE.lock().unwrap_or_else(|e| e.into_inner());
        // (Another size or format than the buffers were made for.)
        free.retain(|t| {
            let f = &t.footprint.Footprint;
            (u64::from(f.Width), f.Height) == (desc.Width, desc.Height) && pixel(f.Format.0) == pixel(desc.Format.0)
        });
        free.pop()
    };
    let Some(mut taken) = free else {
        let (buffer, footprint) = crate::capture::read_back(device, list, texture)?;
        return Some(Taken { buffer, footprint, texture: of });
    };
    taken.texture = of;
    let to = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(&taken.buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: taken.footprint },
    };
    let from = D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    // SAFETY: an open list, live resources.
    unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    Some(taken)
}

/// The list with `taken` went to the card as submission `flown` (0: it has
/// run). `frame`: the frame it shows.
pub(crate) fn sent(taken: Taken, flown: u64, frame: u64) {
    WAITING.fetch_add(1, Relaxed);
    let utc = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let job = Box::new(Job {
        taken,
        flown,
        frame,
        ms: crate::host::now_ms(),
        utc_ms: utc.as_millis() as u64,
        causes: crate::descriptor::host::pop_causes(),
        phase: crate::ab::bits(),
        went: std::mem::take(&mut *WENT.lock().unwrap_or_else(|e| e.into_inner())),
    });
    if !tell(Told::Frame(job)) {
        WAITING.fetch_sub(1, Relaxed);
    }
}

#[derive(Clone)]
struct Picture {
    frame: u64,
    ms: u64,
    utc_ms: u64,
    causes: [u64; 4],
    phase: u32,
    texture: usize,
    width: usize,
    height: usize,
    rgb: Vec<u8>,
    parts: Vec<[f32; 3]>,
    /// What `lists.txt` says of it.
    lists: String,
    /// The depth pyramid ([`images`]); empty: none.
    pyramid: Vec<f32>,
}

/// How many pixels a side go into one.
fn step(width: usize, at_most: usize) -> usize {
    width.div_ceil(at_most.max(1)).max(1)
}

/// `width * height` pixels, each `step * step` of them their mean, as RGB.
fn shrink(rows: &[u8], width: usize, height: usize, pitch: usize, step: usize, pixel: Pixel) -> (usize, usize, Vec<u8>) {
    let (w, h) = (width / step, height / step);
    let mut out = Vec::with_capacity(w * h * 3);
    let mut sums = vec![[0u32; 3]; w];
    let n = (step * step) as u32;
    for y in 0..h {
        sums.fill([0; 3]);
        for row in 0..step {
            let line = &rows[(y * step + row) * pitch..][..w * step * 4];
            for (sum, pixels) in sums.iter_mut().zip(line.chunks_exact(step * 4)) {
                for p in pixels.chunks_exact(4) {
                    let c = match pixel {
                        Pixel::Rgba => [p[0], p[1], p[2]],
                        Pixel::Bgra => [p[2], p[1], p[0]],
                        Pixel::Rgb10 => {
                            let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                            [(v >> 2) as u8, (v >> 12) as u8, (v >> 22) as u8]
                        }
                    };
                    for (s, v) in sum.iter_mut().zip(c) {
                        *s += u32::from(v);
                    }
                }
            }
        }
        for s in &sums {
            out.extend(s.map(|s| (s / n) as u8));
        }
    }
    (w, h, out)
}

/// The mean colour of each part of a picture, of every other pixel each way.
fn parts(rgb: &[u8], width: usize, height: usize) -> Vec<[f32; 3]> {
    let mut sums = vec![([0u32; 3], 0u32); ACROSS * DOWN];
    for y in (0..height).step_by(2) {
        let row = y * DOWN / height * ACROSS;
        let line = &rgb[y * width * 3..][..width * 3];
        for x in (0..width).step_by(2) {
            let (sum, n) = &mut sums[row + x * ACROSS / width];
            for (s, v) in sum.iter_mut().zip(&line[x * 3..x * 3 + 3]) {
                *s += u32::from(*v);
            }
            *n += 1;
        }
    }
    sums.iter().map(|(s, n)| s.map(|s| s as f32 / (*n).max(1) as f32)).collect()
}

fn unlike(a: &[f32; 3], b: &[f32; 3]) -> f32 {
    (0..3).map(|i| (a[i] - b[i]).abs()).fold(0.0, f32::max)
}

/// Counts how many `48x27` tiles in `mid` flashed relative to both `before`
/// and `after` (while `before` and `after` agree with each other).
fn flash_parts_three(before: &[[f32; 3]], mid: &[[f32; 3]], after: &[[f32; 3]]) -> usize {
    if before.len() != mid.len() || mid.len() != after.len() {
        return 0;
    }
    (0..before.len())
        .filter(|&k| {
            let least = unlike(&mid[k], &before[k]).min(unlike(&mid[k], &after[k]));
            least > OTHERWISE && unlike(&before[k], &after[k]) < least * AGREE
        })
        .count()
}

/// Live 1-frame flash detector on the tail of a rolling ring: checks
/// `(ring[n-3], ring[n-2], ring[n-1])` when frames are contiguous and outside
/// cooldown, returning `Some((bad_frame, flashing_parts))` if `>= threshold`.
fn detect_live_flash(kept: &VecDeque<Picture>, threshold: usize, cooldown_until: u64) -> Option<(u64, usize)> {
    let n = kept.len();
    if n < 3 {
        return None;
    }
    let (a, b, c) = (&kept[n - 3], &kept[n - 2], &kept[n - 1]);
    if b.frame < cooldown_until || b.frame != a.frame + 1 || c.frame != b.frame + 1 {
        return None;
    }
    let count = flash_parts_three(&a.parts, &b.parts, &c.parts);
    (count >= threshold).then_some((b.frame, count))
}

/// Per picture: how many of its parts look otherwise than in the frame before
/// and in the one after the flash (of one to [`LASTS`] frames), which agree.
fn flashes(all: &[&[[f32; 3]]]) -> Vec<usize> {
    let mut found = vec![0; all.len()];
    for lasts in 1..=LASTS {
        for first in 1..all.len().saturating_sub(lasts) {
            let (before, after) = (all[first - 1], all[first + lasts]);
            let n = (0..before.len())
                .filter(|&k| {
                    let least = (first..first + lasts)
                        .map(|f| unlike(&all[f][k], &before[k]).min(unlike(&all[f][k], &after[k])))
                        .fold(f32::MAX, f32::min);
                    least > OTHERWISE && unlike(&before[k], &after[k]) < least * AGREE
                })
                .count();
            for f in &mut found[first..first + lasts] {
                *f = n.max(*f);
            }
        }
    }
    found
}

/// Whether the PC is short of memory.
fn short() -> bool {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a plain structure, filled in by the call.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: as above.
    unsafe { GlobalMemoryStatusEx(&mut status) != 0 && status.ullAvailPhys < 4 << 30 }
}

/// Takes the oldest pictures out until `room` bytes hold the rest; while the
/// PC is short of memory one more than comes in each time.
fn make_room(kept: &mut VecDeque<Picture>, room: usize, short: bool) {
    let mut bytes: usize = kept.iter().map(|p| p.rgb.len()).sum();
    let mut go = if short { 2usize } else { 0 };
    while kept.len() > 1 && (bytes > room || go > 0) {
        bytes -= kept.pop_front().map_or(0, |p| p.rgb.len());
        go = go.saturating_sub(1);
    }
}

fn read(job: Job, at_most: usize) -> Option<Picture> {
    while crate::host::submissions().1 < job.flown {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let mut pages = Pages::default();
    let lists = said(&job.went, job.frame, |at, out| pages.read(at, out, |at, page| crate::host::read_into(at as *const u8, page)));
    let (pyramid, said_of_it) = images(&job.went);
    let lists = lists + &said_of_it;
    let f = job.taken.footprint.Footprint;
    let (width, height, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy has run; the mapping spans the footprint's rows (the
    // last one without its padding).
    let (w, h, rgb) = unsafe {
        job.taken.buffer.Map(0, None, Some(&mut data)).ok()?;
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * (height - 1) + width * 4);
        let out = pixel(f.Format.0).map(|p| shrink(rows, width, height, pitch, step(width, at_most), p));
        job.taken.buffer.Unmap(0, None);
        out?
    };
    let parts = parts(&rgb, w, h);
    let texture = job.taken.texture;
    FREE.lock().unwrap_or_else(|e| e.into_inner()).push(job.taken);
    Some(Picture {
        frame: job.frame,
        ms: job.ms,
        utc_ms: job.utc_ms,
        causes: job.causes,
        phase: job.phase,
        texture,
        width: w,
        height: h,
        rgb,
        parts,
        lists,
        pyramid,
    })
}

fn keep(from: &mpsc::Receiver<Told>) {
    let at_most = number("VICTORY_REC_WIDE", 1920);
    let room = number("VICTORY_REC_GB", 4) << 30;
    let mut kept: VecDeque<Picture> = VecDeque::new();
    let mut pending_burst: Option<(u64, usize, usize)> = None;
    let mut cooldown_until = 0u64;
    let mut auto_saved = 0usize;
    while let Ok(told) = from.recv() {
        match told {
            Told::Frame(job) => {
                let picture = read(*job, at_most);
                WAITING.fetch_sub(1, Relaxed);
                let Some(picture) = picture else {
                    MISSED.fetch_add(1, Relaxed);
                    continue;
                };
                kept.push_back(picture);
                if AUTO_ACTIVE.load(Relaxed) {
                    while kept.len() > AUTO_RING {
                        kept.pop_front();
                    }
                    if let Some((bad_frame, count, left)) = pending_burst {
                        if left <= 1 {
                            pending_burst = None;
                            let burst: VecDeque<Picture> = kept
                                .iter()
                                .filter(|p| p.frame + 3 >= bad_frame && p.frame <= bad_frame + 3)
                                .cloned()
                                .collect();
                            if !burst.is_empty() {
                                let range = (burst.front().unwrap().frame, burst.back().unwrap().frame);
                                let notes_text = {
                                    let notes = NOTES.lock().unwrap_or_else(|e| e.into_inner());
                                    noted(&notes, range)
                                };
                                auto_saved += 1;
                                AUTO_CAUGHT.store(auto_saved, Relaxed);
                                AUTO_LAST_FRAME.store(bad_frame, Relaxed);
                                AUTO_LAST_PARTS.store(count, Relaxed);
                                AUTO_LAST_MS.store(crate::host::now_ms(), Relaxed);
                                AUTO_SAVING.fetch_add(1, Relaxed);
                                let _ = std::thread::Builder::new().name("flash save".into()).spawn(move || {
                                    let _ = save_bundle(burst, notes_text, Some((bad_frame, count)), false);
                                    AUTO_SAVING.fetch_sub(1, Relaxed);
                                });
                            }
                        } else {
                            pending_burst = Some((bad_frame, count, left - 1));
                        }
                    } else if let Some(threshold) = auto_threshold()
                        && auto_saved < auto_max()
                        && let Some((bad_frame, count)) = detect_live_flash(&kept, threshold, cooldown_until)
                    {
                        cooldown_until = bad_frame.saturating_add(auto_cooldown());
                        pending_burst = Some((bad_frame, count, 2));
                        tracing::info!(
                            frame = bad_frame,
                            parts = count,
                            "frame recording: 1-frame flash detected, capturing 7-frame burst"
                        );
                    }
                } else {
                    make_room(&mut kept, room, short());
                }
                KEPT.store(kept.len(), Relaxed);
                SPAN.store(kept.back().zip(kept.front()).map_or(0, |(b, a)| b.ms - a.ms), Relaxed);
            }
            Told::End => {
                pending_burst = None;
                FREE.lock().unwrap_or_else(|e| e.into_inner()).clear();
                WHOLE.store(save(std::mem::take(&mut kept)), Relaxed);
                DONE.store(crate::host::now_ms(), Relaxed);
                STATE.store(0, Relaxed);
            }
        }
    }
}

/// A time of day (UTC), as the log's lines have it.
fn clock(utc_ms: u64) -> String {
    let s = utc_ms / 1000;
    format!("{:02}:{:02}:{:02}.{:03}", s / 3600 % 24, s / 60 % 60, s % 60, utc_ms % 1000)
}

fn file_name(n: usize, p: &Picture) -> String {
    format!("{n:04}-f{}.png", p.frame)
}

/// What was noted while recording: the frame, the time (`now_ms`), the words.
static NOTES: Mutex<VecDeque<(u64, u64, String)>> = Mutex::new(VecDeque::new());
/// Notes kept at most.
const NOTES_AT_MOST: usize = 600_000;
/// Frames noted before the first picture kept, and behind the last.
const AROUND: u64 = 8;

/// Whether a recording is going on.
pub(crate) fn recording() -> bool {
    STATE.load(Relaxed) == RECORDING
}

/// Notes `what()` of the frame being made, while recording.
pub(crate) fn note(what: impl FnOnce() -> String) {
    if !recording() {
        return;
    }
    let what = what();
    let mut notes = NOTES.lock().unwrap_or_else(|e| e.into_inner());
    if notes.len() >= NOTES_AT_MOST {
        notes.pop_front();
    }
    notes.push_back((crate::frame::current(), crate::host::now_ms(), what));
}

/// The notes of frames `from` to `to` and some around them, a line each.
fn noted(notes: &VecDeque<(u64, u64, String)>, (from, to): (u64, u64)) -> String {
    let mut out = String::new();
    for (frame, ms, what) in notes.iter().filter(|n| n.0 + AROUND >= from && n.0 <= to + AROUND) {
        let _ = writeln!(out, "f{frame} {ms} {what}");
    }
    out
}

/// An indirect execution of a list: its host pipeline, kind and stride, the
/// records at most, and where the title's arguments and count are.
#[derive(Clone, Copy)]
pub(crate) struct Exec {
    pub(crate) pipeline: usize,
    pub(crate) kind: u32,
    pub(crate) stride: u32,
    pub(crate) max: u32,
    pub(crate) arguments: u64,
}

/// Of a list being recorded (by its D3D12 list): what it has so far.
#[derive(Default)]
struct OfList {
    execs: Vec<Exec>,
    texts: Vec<String>,
    images: Vec<Image>,
    watched: Vec<Watch>,
    /// Executions and draws left out, and why.
    dropped: std::collections::BTreeMap<String, u32>,
}

/// Levels of a texture on their way back.
pub(crate) struct Image {
    pub(crate) what: &'static str,
    pub(crate) back: crate::host::ReadBack,
    pub(crate) levels: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
}

/// Title memory a culling dispatch is given: which, where, the bytes looked
/// at, and what they were as its list went to the card.
pub(crate) struct Watch {
    what: String,
    at: u64,
    len: usize,
    went: String,
}

/// What `len` bytes at `at` hold, in short: a hash, and how many of the
/// dwords are zero.
fn held(at: u64, len: usize, mut read: impl FnMut(u64, &mut [u8]) -> bool) -> String {
    let mut bytes = vec![0u8; len & !3];
    if bytes.is_empty() || !read(at, &mut bytes) {
        return "not there".into();
    }
    let zeros = bytes.chunks_exact(4).filter(|c| **c == [0; 4]).count();
    format!("{:08x}/{zeros}", folded(&bytes))
}

/// The list's culling dispatch `what` is given `len` bytes at `at`.
pub(crate) fn watch(list: usize, what: String, at: u64, len: u64) {
    const MOST: u64 = 4096;
    let len = len.min(MOST) as usize;
    of_list(list, |l| l.watched.push(Watch { what, at, len, went: String::new() }));
}

/// The pyramid's picture in `hzb.bin`.
const HZB: (usize, usize) = (128, 64);

/// Whether the depth pyramid is kept.
pub(crate) fn keeps_pyramid() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    recording() && *ON.get_or_init(|| std::env::var_os("VICTORY_REC_HZB").is_none_or(|v| v != "0"))
}

/// The list copies a level of a texture out.
pub(crate) fn image(list: usize, image: Image) {
    of_list(list, |l| l.images.push(image));
}

/// The first channel of a texel, of the formats a depth pyramid has.
fn depth(format: i32, texel: &[u8]) -> Option<(usize, f32)> {
    let word = |n: usize| u32::from_le_bytes([texel[n], texel[n + 1], texel[n + 2], texel[n + 3]]);
    let half = |h: u16| {
        let (sign, exp, man) = (h >> 15, (h >> 10) & 31, h & 1023);
        let v = match exp {
            0 => f32::from(man) / 16_777_216.0,
            31 => f32::INFINITY,
            _ => (1.0 + f32::from(man) / 1024.0) * 2f32.powi(i32::from(exp) - 15),
        };
        if sign == 1 { -v } else { v }
    };
    Some(match format {
        39 | 41 => (4, f32::from_bits(word(0))),
        15 | 16 => (8, f32::from_bits(word(0))),
        53 | 54 => (2, half(u16::from_le_bytes([texel[0], texel[1]]))),
        33 | 34 => (4, half(u16::from_le_bytes([texel[0], texel[1]]))),
        _ => return None,
    })
}

/// The nearest and farthest (least and greatest) of each part of a picture of
/// `width * height` texels of `format`.
fn least_and_most(rows: &[u8], width: usize, height: usize, pitch: usize, format: i32) -> Option<Vec<f32>> {
    let (w, h) = HZB;
    let mut out = vec![f32::INFINITY; w * h];
    out.resize(2 * w * h, f32::NEG_INFINITY);
    let (mut width, mut height) = (width, height);
    if width > w * 32 || height > h * 32 {
        (width, height) = (width.min(w * 32), height.min(h * 32));
    }
    for y in 0..height {
        for x in 0..width {
            let size = depth(format, &[0; 8])?.0;
            let at = y * pitch + x * size;
            let mut texel = [0u8; 8];
            texel[..size].copy_from_slice(rows.get(at..at + size)?);
            let v = depth(format, &texel)?.1;
            let n = (y * h / height) * w + x * w / width;
            out[n] = out[n].min(v);
            out[w * h + n] = out[w * h + n].max(v);
        }
    }
    // (Parts a small level has no texel of.)
    for n in 0..w * h {
        if out[n] == f32::INFINITY {
            let at = (n / w * height / h) * h / height.max(1) * w + (n % w * width / w) * w / width.max(1);
            (out[n], out[w * h + n]) = (out[at], out[w * h + at]);
        }
    }
    Some(out)
}

/// What the images of `went` hold: the first as floats, and a line for each.
fn images(went: &[Went]) -> (Vec<f32>, String) {
    let (mut floats, mut text) = (Vec::new(), String::new());
    for image in went.iter().flat_map(|w| match w {
        Went::List(_, of) => of.images.as_slice(),
        Went::Text(_) => &[],
    }) {
        for level in &image.levels {
            let what = image.what;
            let f = level.Footprint;
            // (The last row is not padded.)
            let texel = depth(f.Format.0, &[0; 8]).map_or(4, |d| d.0);
            let len = f.RowPitch as usize * (f.Height as usize - 1) + f.Width as usize * texel;
            let mut data = std::ptr::null_mut();
            // SAFETY: the copy has run; the mapping spans the footprint's rows.
            let found = unsafe {
                if image.back.Map(0, None, Some(&mut data)).is_err() {
                    continue;
                }
                let rows = std::slice::from_raw_parts(data.cast::<u8>().add(level.Offset as usize), len);
                let found = least_and_most(rows, f.Width as usize, f.Height as usize, f.RowPitch as usize, f.Format.0);
                image.back.Unmap(0, None);
                found
            };
            let Some(found) = found else {
                let _ = writeln!(text, "{what} {}x{} format {}: not read", f.Width, f.Height, f.Format.0);
                continue;
            };
            let half = found.len() / 2;
            let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len() as f32;
            let zeros = found[..half].iter().filter(|&&v| v == 0.0).count();
            let (mut lsum, mut rsum, mut lzero, mut rzero) = (0.0f64, 0.0f64, 0usize, 0usize);
            for (idx, &v) in found[..half].iter().enumerate() {
                if (idx % HZB.0) < HZB.0 / 2 {
                    lsum += f64::from(v);
                    lzero += usize::from(v == 0.0);
                } else {
                    rsum += f64::from(v);
                    rzero += usize::from(v == 0.0);
                }
            }
            let side = (half / 2).max(1) as f64;
            let _ = writeln!(
                text,
                "{what} {}x{} format {}: least {} mean {} (L {:.4}/{lzero}z R {:.4}/{rzero}z), most {} mean {}, {zeros} of {half} parts with a zero",
                f.Width,
                f.Height,
                f.Format.0,
                found[..half].iter().copied().fold(f32::INFINITY, f32::min),
                mean(&found[..half]),
                lsum / side,
                rsum / side,
                found[half..].iter().copied().fold(f32::NEG_INFINITY, f32::max),
                mean(&found[half..]),
            );
            if floats.is_empty() {
                floats = found;
            }
        }
    }
    (floats, text)
}

/// What went to the card, in order.
enum Went {
    Text(String),
    List(String, OfList),
}

static LISTS: Mutex<std::collections::BTreeMap<usize, OfList>> = Mutex::new(std::collections::BTreeMap::new());
static WENT: Mutex<Vec<Went>> = Mutex::new(Vec::new());
/// The names of host pipelines seen.
static NAMES: Mutex<std::collections::BTreeMap<usize, String>> = Mutex::new(std::collections::BTreeMap::new());

fn of_list(list: usize, f: impl FnOnce(&mut OfList)) {
    f(LISTS.lock().unwrap_or_else(|e| e.into_inner()).entry(list).or_default());
}

/// The list gets an indirect execution.
pub(crate) fn executed(list: usize, name: &str, exec: Exec) {
    if !recording() {
        return;
    }
    {
        let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
        names.entry(exec.pipeline).or_insert_with(|| name.to_owned());
    }
    of_list(list, |l| l.execs.push(exec));
}

/// An execution of the list's was left out.
pub(crate) fn left_out(list: usize, why: impl FnOnce() -> String) {
    if recording() {
        let why = why();
        of_list(list, |l| *l.dropped.entry(why).or_default() += 1);
    }
}

/// The list gets something worth a line.
pub(crate) fn in_list(list: usize, what: impl FnOnce() -> String) {
    if recording() {
        let what = what();
        of_list(list, |l| l.texts.push(what));
    }
}

/// The list is begun anew.
pub(crate) fn reset(list: usize) {
    if recording() {
        LISTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&list);
    }
}

/// The list goes to the card; `what` it is.
pub(crate) fn list_goes(list: usize, what: impl FnOnce() -> String) {
    if recording() {
        let mut of = LISTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&list).unwrap_or_default();
        for w in &mut of.watched {
            w.went = held(w.at, w.len, |at, out| crate::host::read_into(at as *const u8, out));
        }
        WENT.lock().unwrap_or_else(|e| e.into_inner()).push(Went::List(what(), of));
    }
}

/// Something goes to the card, or comes back, at this place in the order.
pub(crate) fn goes(what: impl FnOnce() -> String) {
    if recording() {
        let what = what();
        WENT.lock().unwrap_or_else(|e| e.into_inner()).push(Went::Text(what));
    }
}

/// The work a record of arguments asks for: groups, or vertex instances.
fn work(kind: u32, record: &[u8]) -> u64 {
    let word = |i: usize| record.get(i * 4..i * 4 + 4).map_or(0, |b| u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
    match kind {
        0 | 1 => word(0).saturating_mul(word(1)),
        _ => word(0).saturating_mul(word(1)).saturating_mul(word(2)),
    }
}

/// Title memory read a page at a time (a frame's thousands of arguments lie
/// close together, and each read is a call of the system's).
#[derive(Default)]
struct Pages(std::collections::BTreeMap<u64, Option<Vec<u8>>>);

impl Pages {
    fn read(&mut self, at: u64, out: &mut [u8], page: impl Fn(u64, &mut [u8]) -> bool) -> bool {
        const PAGE: u64 = 4096;
        for (i, b) in out.iter_mut().enumerate() {
            let at = at + i as u64;
            let held = self.0.entry(at / PAGE).or_insert_with(|| {
                let mut bytes = vec![0; PAGE as usize];
                page(at / PAGE * PAGE, &mut bytes).then_some(bytes)
            });
            match held {
                Some(bytes) => *b = bytes[(at % PAGE) as usize],
                None => return false,
            }
        }
        true
    }
}

/// What went to the card for `frame`, as lines; `read` reads title memory.
fn said(went: &[Went], frame: u64, mut read: impl FnMut(u64, &mut [u8]) -> bool) -> String {
    let names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = format!("== f{frame}\n");
    for w in went {
        let (what, of) = match w {
            Went::Text(text) => {
                let _ = writeln!(out, "{text}");
                continue;
            }
            Went::List(what, of) => (what, of),
        };
        let _ = writeln!(out, "list {what}");
        for text in &of.texts {
            let _ = writeln!(out, "  {text}");
        }
        for w in &of.watched {
            let _ = writeln!(out, "  watch {} {:#x}+{:#x} {} then {}", w.what, w.at, w.len, w.went, held(w.at, w.len, &mut read));
        }
        for (why, n) in &of.dropped {
            let _ = writeln!(out, "  left out {n}: {why}");
        }
        // By pipeline: executions, not read, empty, work, from, to.
        let mut by: std::collections::BTreeMap<(usize, u32), (u32, u32, u32, u64, u64, u64)> = Default::default();
        for e in &of.execs {
            let mut bytes = vec![0u8; (e.stride * e.max.clamp(1, 64)) as usize];
            let there = read(e.arguments, &mut bytes);
            let work = bytes.chunks(e.stride.max(4) as usize).map(|r| work(e.kind, r)).fold(0u64, u64::saturating_add);
            let of = by.entry((e.pipeline, e.kind)).or_insert((0, 0, 0, 0, u64::MAX, 0));
            of.0 += 1;
            of.1 += u32::from(!there);
            of.2 += u32::from(there && work == 0);
            of.3 = of.3.saturating_add(if there { work } else { 0 });
            of.4 = of.4.min(e.arguments);
            of.5 = of.5.max(e.arguments);
        }
        for ((pipeline, kind), (n, unread, empty, work, from, to)) in by {
            let name = names.get(&pipeline).map_or("?", String::as_str);
            let _ = writeln!(out, "  indirect {kind} {n} unread {unread} empty {empty} work {work} at {from:#x}..{to:#x} {name}");
        }
    }
    out
}

/// The title's programs that cull what is drawn (by the hash of their code).
const CULLS: [(&str, &str); 9] = [
    ("55679a0547649d0b", "tree"),
    ("89d08e561897d4e5", "tree_imposter"),
    ("9209777e8face9dd", "grass"),
    ("17af15c4015cb4b6", "prop"),
    ("fdd56d97a806bcca", "prop_nocull"),
    ("42f717f1b4d18e94", "simple"),
    ("1c4b3c0547e3e6fa", "slod"),
    ("9146291b38ea9ce1", "meshlet_args"),
    ("42683eebec081520", "pyramid"),
];

/// What `hash` culls, if it does.
pub(crate) fn culls(hash: &str) -> Option<&'static str> {
    CULLS.iter().find(|c| c.0 == hash).map(|c| c.1)
}

/// A hash of bytes, for telling them apart.
fn folded(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |h, &b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

/// A table's first descriptors at `table`, and the constants they show, as
/// they are now.
pub(crate) fn table(table: u64) -> String {
    const SLOTS: usize = 8;
    let mut slots = [0u8; SLOTS * 32];
    if table == 0 || !crate::host::read_into(table as *const u8, &mut slots) {
        return "not there".into();
    }
    let mut out = format!("{:08x}", folded(&slots));
    for k in 0..SLOTS {
        if let Some(crate::descriptor::View::Constant(at, size)) = crate::descriptor::view(table + k as u64 * 32) {
            let _ = write!(out, " c{k}={}", constants(at, size as usize));
        }
    }
    out
}

/// Constants at `at`: a hash of them, and the first.
pub(crate) fn constants(at: u64, size: usize) -> String {
    let mut bytes = vec![0u8; size.min(1024)];
    if at == 0 || bytes.is_empty() || !crate::host::read_into(at as *const u8, &mut bytes) {
        return format!("{at:#x}:not there");
    }
    let first: Vec<String> = bytes
        .chunks_exact(4)
        .take(4)
        .map(|c| format!("{:08x}", u32::from_le_bytes([c[0], c[1], c[2], c[3]])))
        .collect();
    format!("{at:#x}+{size:#x}:{:08x}({})", folded(&bytes), first.join("."))
}

/// The list of the frames: a line each.
fn listed(kept: &VecDeque<Picture>, found: &[usize]) -> String {
    let mut csv = String::from(
        "file,frame,utc,ms since the start,ms since the one before,frames missed before it,parts that flash,\
         buffer,slots made null,slots kept,slots given neutral,slots made null as another's,A/B\n",
    );
    let mut before: Option<&Picture> = None;
    for (n, (p, &flash)) in kept.iter().zip(found).enumerate() {
        let causes = before.map_or([0; 4], |b| std::array::from_fn(|i| p.causes[i].saturating_sub(b.causes[i])));
        let _ = writeln!(
            csv,
            "{},{},{},{},{},{},{flash},{:#x},{},{},{},{},{}",
            file_name(n, p),
            p.frame,
            clock(p.utc_ms),
            p.ms,
            before.map_or(0, |b| p.ms.saturating_sub(b.ms)),
            before.map_or(0, |b| p.frame.saturating_sub(b.frame + 1)),
            p.texture,
            causes[0],
            causes[1],
            causes[2],
            causes[3],
            crate::ab::label(p.phase).replace(',', " ")
        );
        before = Some(p);
    }
    csv
}

fn folder_named(utc_ms: u64, prefix: &str) -> Option<PathBuf> {
    let base = std::env::var_os("VICTORY_REC_FOLDER").map(PathBuf::from).or_else(|| {
        Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("revictory").join("captures"))
    })?;
    // (Seconds since 1970: the folders' names sort by age.)
    let folder = base.join(format!("{prefix}-{}-{}", utc_ms / 1000, clock(utc_ms)[..8].replace(':', "")));
    std::fs::create_dir_all(&folder).ok()?;
    Some(folder)
}

#[derive(Default)]
struct ListSummary {
    runs: u32,
    lists: u32,
    dropped: std::collections::BTreeMap<String, u32>,
    /// `(pipeline_name, kind) -> (execs, unread, empty, total_work)`
    indirects: std::collections::BTreeMap<(String, u32), (u32, u32, u32, u64)>,
}

fn parse_list_summary(text: &str) -> ListSummary {
    let mut s = ListSummary::default();
    for line in text.lines() {
        if line.starts_with("run ") {
            s.runs += 1;
        } else if line.starts_with("list ") {
            s.lists += 1;
        } else if let Some(rest) = line.strip_prefix("  left out ")
            && let Some((n, why)) = rest.split_once(": ")
            && let Ok(n) = n.parse::<u32>()
        {
            *s.dropped.entry(why.to_owned()).or_default() += n;
        } else if let Some(rest) = line.strip_prefix("  indirect ") {
            // Format: `  indirect {kind} {n} unread {unread} empty {empty} work {work} at {from}..{to} {name}`
            let parts: Vec<&str> = rest.splitn(11, ' ').collect();
            if parts.len() == 11
                && parts[2] == "unread"
                && parts[4] == "empty"
                && parts[6] == "work"
                && parts[8] == "at"
                && let (Ok(kind), Ok(n), Ok(unread), Ok(empty), Ok(work)) = (
                    parts[0].parse::<u32>(),
                    parts[1].parse::<u32>(),
                    parts[3].parse::<u32>(),
                    parts[5].parse::<u32>(),
                    parts[7].parse::<u64>(),
                )
            {
                let e = s.indirects.entry((parts[10].to_owned(), kind)).or_default();
                e.0 = e.0.saturating_add(n);
                e.1 = e.1.saturating_add(unread);
                e.2 = e.2.saturating_add(empty);
                e.3 = e.3.saturating_add(work);
            }
        }
    }
    s
}

/// Picks peak flashing frame indices (bounded by `[1, kept.len()-2]`) for `diff.txt`.
fn flash_targets(kept: &VecDeque<Picture>, found: &[usize], trigger: Option<u64>) -> Vec<usize> {
    if let Some(frame) = trigger
        && let Some(idx) = kept.iter().position(|p| p.frame == frame)
        && idx > 0
        && idx + 1 < kept.len()
    {
        return vec![idx];
    }
    let mut ranked: Vec<(usize, usize)> = found
        .iter()
        .copied()
        .enumerate()
        .filter(|&(i, n)| n > 0 && i > 0 && i + 1 < kept.len())
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut chosen: Vec<usize> = Vec::new();
    for (i, _) in ranked {
        if chosen.iter().all(|&c| c.abs_diff(i) >= 3) {
            chosen.push(i);
            if chosen.len() >= 5 {
                break;
            }
        }
    }
    chosen.sort_unstable();
    chosen
}

fn diff_hzb(prev: &[f32], bad: &[f32], next: &[f32]) -> Option<String> {
    if prev.is_empty() || prev.len() != bad.len() || bad.len() != next.len() {
        return None;
    }
    let half = bad.len() / 2;
    let check = |a: &[f32], b: &[f32], c: &[f32]| -> (usize, f32, usize, usize, usize) {
        let mut jumped = 0usize;
        let mut max_jump = 0.0f32;
        let (mut z_a, mut z_b, mut z_c) = (0usize, 0usize, 0usize);
        for i in 0..a.len() {
            z_a += usize::from(a[i] == 0.0);
            z_b += usize::from(b[i] == 0.0);
            z_c += usize::from(c[i] == 0.0);
            let least = (b[i] - a[i]).abs().min((b[i] - c[i]).abs());
            if least > 0.01 && (a[i] - c[i]).abs() < least * AGREE {
                jumped += 1;
                max_jump = max_jump.max(least);
            }
        }
        (jumped, max_jump, z_a, z_b, z_c)
    };
    let near = check(&prev[..half], &bad[..half], &next[..half]);
    let far = check(&prev[half..], &bad[half..], &next[half..]);
    Some(format!(
        "HZB near ({half} tiles): {} jumped (max delta {:.4}), zeros prev={} bad={} next={}\n\
         HZB far  ({half} tiles): {} jumped (max delta {:.4}), zeros prev={} bad={} next={}",
        near.0, near.1, near.2, near.3, near.4, far.0, far.1, far.2, far.3, far.4
    ))
}

/// Builds a human-readable root-cause diff report comparing each flashing frame
/// against its immediate neighbors (`B-1` and `B+1`).
fn analyze_flashes(kept: &VecDeque<Picture>, found: &[usize], notes_text: &str, targets: &[usize]) -> String {
    let mut out = String::new();
    for &i in targets {
        let (prev, bad, next) = (&kept[i - 1], &kept[i], &kept[i + 1]);
        let parts_n = flash_parts_three(&prev.parts, &bad.parts, &next.parts).max(found[i]);
        let _ = writeln!(
            out,
            "========================================================================\n\
             FLASH FRAME f{} ({})  |  flashing tiles: {parts_n} / {}\n\
             bracketed by f{} ({}) and f{} ({})\n\
             ========================================================================",
            bad.frame,
            file_name(i, bad),
            ACROSS * DOWN,
            prev.frame,
            file_name(i - 1, prev),
            next.frame,
            file_name(i + 1, next),
        );
        let causes: [u64; 4] = std::array::from_fn(|k| bad.causes[k].saturating_sub(prev.causes[k]));
        let _ = writeln!(
            out,
            "A/B phase: prev='{}' bad='{}' next='{}'",
            crate::ab::label(prev.phase),
            crate::ab::label(bad.phase),
            crate::ab::label(next.phase),
        );
        let _ = writeln!(
            out,
            "Descriptor causes on bad frame: null={} kept={} neutral={} null_other={}  |  buffer={:#x}",
            causes[0], causes[1], causes[2], causes[3], bad.texture
        );

        // Tile bounding box + 48x27 ASCII heatmap.
        if prev.parts.len() == ACROSS * DOWN && bad.parts.len() == ACROSS * DOWN && next.parts.len() == ACROSS * DOWN {
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (ACROSS, 0usize, DOWN, 0usize);
            let mut max_delta = 0.0f32;
            let mut rows = Vec::with_capacity(DOWN);
            for ty in 0..DOWN {
                let mut row = String::with_capacity(ACROSS);
                for tx in 0..ACROSS {
                    let k = ty * ACROSS + tx;
                    let least = unlike(&bad.parts[k], &prev.parts[k]).min(unlike(&bad.parts[k], &next.parts[k]));
                    if least > OTHERWISE && unlike(&prev.parts[k], &next.parts[k]) < least * AGREE {
                        min_x = min_x.min(tx);
                        max_x = max_x.max(tx);
                        min_y = min_y.min(ty);
                        max_y = max_y.max(ty);
                        max_delta = max_delta.max(least);
                        row.push(if least >= 40.0 { '@' } else { '#' });
                    } else {
                        row.push('.');
                    }
                }
                rows.push(row);
            }
            if min_x <= max_x {
                let px0 = min_x * bad.width / ACROSS;
                let px1 = (max_x + 1) * bad.width / ACROSS;
                let py0 = min_y * bad.height / DOWN;
                let py1 = (max_y + 1) * bad.height / DOWN;
                let _ = writeln!(
                    out,
                    "Flash region: tiles ({min_x}..={max_x}, {min_y}..={max_y}) -> pixels ({px0}..{px1}, {py0}..{py1}) of {}x{} (max tile delta {:.1})",
                    bad.width, bad.height, max_delta
                );
                let _ = writeln!(out, "Heatmap (48x27; '#' > {OTHERWISE:.0}, '@' >= 40):");
                for r in rows {
                    let _ = writeln!(out, "  {r}");
                }
            }
        }

        // HZB depth pyramid diff.
        match diff_hzb(&prev.pyramid, &bad.pyramid, &next.pyramid) {
            Some(hzb) => {
                let _ = writeln!(out, "\n-- HZB Depth Pyramid --\n{hzb}");
            }
            None => {
                let _ = writeln!(out, "\n-- HZB Depth Pyramid --\nnot recorded or mismatched");
            }
        }

        // Indirect draw & list diff.
        let (sp, sb, sn) = (
            parse_list_summary(&prev.lists),
            parse_list_summary(&bad.lists),
            parse_list_summary(&next.lists),
        );
        let _ = writeln!(
            out,
            "\n-- Submissions & Lists --\nruns: prev={} bad={} next={}  |  lists: prev={} bad={} next={}",
            sp.runs, sb.runs, sn.runs, sp.lists, sb.lists, sn.lists
        );
        let mut dropped_keys: std::collections::BTreeSet<&String> = Default::default();
        dropped_keys.extend(sp.dropped.keys());
        dropped_keys.extend(sb.dropped.keys());
        dropped_keys.extend(sn.dropped.keys());
        let mut any_drop_diff = false;
        for why in dropped_keys {
            let (dp, db, dn) = (
                sp.dropped.get(why).copied().unwrap_or(0),
                sb.dropped.get(why).copied().unwrap_or(0),
                sn.dropped.get(why).copied().unwrap_or(0),
            );
            if db > dp.max(dn) {
                if !any_drop_diff {
                    let _ = writeln!(out, "Dropped executions spiked on bad frame:");
                    any_drop_diff = true;
                }
                let _ = writeln!(out, "  [DROPPED+] prev={dp} bad={db} next={dn} : {why}");
            }
        }
        let mut pipe_keys: std::collections::BTreeSet<&(String, u32)> = Default::default();
        pipe_keys.extend(sp.indirects.keys());
        pipe_keys.extend(sb.indirects.keys());
        pipe_keys.extend(sn.indirects.keys());
        let mut anomalies: Vec<(u8, u64, String)> = Vec::new();
        for key in pipe_keys {
            let (p, b, n) = (
                sp.indirects.get(key).copied().unwrap_or_default(),
                sb.indirects.get(key).copied().unwrap_or_default(),
                sn.indirects.get(key).copied().unwrap_or_default(),
            );
            let min_work = p.3.min(n.3);
            let zeroed = b.3 == 0 && min_work > 0;
            let dropped = !zeroed && min_work > 0 && b.3.saturating_mul(4) < min_work.saturating_mul(3);
            let count_change = b.0 != p.0 && p.0 == n.0;
            let empty_spike = b.2 > p.2.max(n.2);
            let unread_spike = b.1 > p.1.max(n.1);
            if zeroed || dropped || count_change || empty_spike || unread_spike {
                let tag = if zeroed {
                    "ZEROED"
                } else if dropped {
                    "WORK_DROP"
                } else if unread_spike {
                    "UNREAD+"
                } else if empty_spike {
                    "EMPTY+"
                } else {
                    "EXEC_DIFF"
                };
                let sev = if zeroed { 0 } else if dropped { 1 } else { 2 };
                let loss = min_work.saturating_sub(b.3);
                anomalies.push((
                    sev,
                    loss,
                    format!(
                        "  [{tag}] kind={} work prev={} bad={} next={} (execs {}/{}/{}, empty {}/{}/{}, unread {}/{}/{}) {}",
                        key.1, p.3, b.3, n.3, p.0, b.0, n.0, p.2, b.2, n.2, p.1, b.1, n.1, key.0
                    ),
                ));
            }
        }
        anomalies.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        if anomalies.is_empty() {
            let _ = writeln!(out, "Indirect draws: no pipeline work drops or count anomalies detected.");
        } else {
            let _ = writeln!(out, "Indirect draw anomalies ({} total, showing up to 30):", anomalies.len());
            for (_, _, line) in anomalies.into_iter().take(30) {
                let _ = writeln!(out, "{line}");
            }
        }

        // Events window `B-2 ..= B+1`.
        let lo = bad.frame.saturating_sub(2);
        let hi = bad.frame.saturating_add(1);
        let mut interesting = Vec::new();
        let mut all_win = 0usize;
        for line in notes_text.lines() {
            if let Some(rest) = line.strip_prefix('f')
                && let Some((fstr, _)) = rest.split_once(' ')
                && let Ok(f) = fstr.parse::<u64>()
                && (lo..=hi).contains(&f)
            {
                all_win += 1;
                if line.contains("torn") || line.contains("early") || line.contains("left out") || line.contains("cull") {
                    interesting.push(line);
                }
            }
        }
        let _ = writeln!(
            out,
            "\n-- Events (f{lo}..=f{hi}: {all_win} lines, {} key events) --",
            interesting.len()
        );
        for line in interesting.into_iter().take(60) {
            let _ = writeln!(out, "  {line}");
        }
        let _ = writeln!(out);
    }
    out
}

/// Produces an RGB highlight image of `bad`: unchanged pixels are dimmed to 40%
/// and pixels that flashed relative to both `prev` and `next` (while `prev` and
/// `next` agree) are painted bright magenta/red so vanished objects/shadows stand out.
fn flash_highlight_rgb(prev: &Picture, bad: &Picture, next: &Picture) -> Option<Vec<u8>> {
    let len = bad.width * bad.height * 3;
    if prev.rgb.len() != len || bad.rgb.len() != len || next.rgb.len() != len {
        return None;
    }
    let mut out = vec![0u8; len];
    for p in (0..len).step_by(3) {
        let diff = |a: &[u8], b: &[u8]| {
            a[p].abs_diff(b[p])
                .max(a[p + 1].abs_diff(b[p + 1]))
                .max(a[p + 2].abs_diff(b[p + 2]))
        };
        let least = diff(&bad.rgb, &prev.rgb).min(diff(&bad.rgb, &next.rgb));
        let ends = diff(&prev.rgb, &next.rgb);
        if least > 20 && u16::from(ends) * 3 < u16::from(least) {
            out[p] = 255;
            out[p + 1] = 40;
            out[p + 2] = 180;
        } else {
            out[p] = ((u16::from(bad.rgb[p]) * 2) / 5) as u8;
            out[p + 1] = ((u16::from(bad.rgb[p + 1]) * 2) / 5) as u8;
            out[p + 2] = ((u16::from(bad.rgb[p + 2]) * 2) / 5) as u8;
        }
    }
    Some(out)
}

/// Saves what was kept, on threads that stand back for the title's. Whether
/// all of it was saved.
fn save(kept: VecDeque<Picture>) -> bool {
    let Some(first) = kept.front() else {
        tracing::warn!(missed = MISSED.load(Relaxed), "frame recording: nothing was kept");
        return false;
    };
    let frames = (first.frame, kept.back().map_or(first.frame, |p| p.frame));
    let notes = std::mem::take(&mut *NOTES.lock().unwrap_or_else(|e| e.into_inner()));
    let notes_text = noted(&notes, frames);
    drop(notes);
    save_bundle(kept, notes_text, None, true)
}

fn save_bundle(
    kept: VecDeque<Picture>,
    notes_text: String,
    trigger: Option<(u64, usize)>,
    update_progress: bool,
) -> bool {
    let Some(first) = kept.front() else {
        tracing::warn!(missed = MISSED.load(Relaxed), "frame recording: nothing was kept");
        return false;
    };
    let prefix = match trigger {
        Some((bad_frame, _)) => format!("flash-f{bad_frame}"),
        None => "rec".to_owned(),
    };
    let Some(folder) = folder_named(first.utc_ms, &prefix) else {
        tracing::warn!("frame recording: no folder to save it in (VICTORY_REC_FOLDER)");
        return false;
    };
    let frames = (first.frame, kept.back().map_or(first.frame, |p| p.frame));
    let found = flashes(&kept.iter().map(|p| p.parts.as_slice()).collect::<Vec<_>>());
    let total = kept.len();
    if update_progress {
        KEPT.store(total, Relaxed);
    }
    let failed = AtomicUsize::new(0);
    if let Err(e) = std::fs::write(folder.join("frames.csv"), listed(&kept, &found)) {
        tracing::warn!(error = %e, "frame recording: the list of frames was not saved");
        failed.fetch_add(1, Relaxed);
    }
    if let Err(e) = std::fs::write(folder.join("events.txt"), &notes_text) {
        tracing::warn!(error = %e, "frame recording: what was noted was not saved");
        failed.fetch_add(1, Relaxed);
    }
    let lists: String = kept.iter().map(|p| p.lists.as_str()).collect();
    if let Err(e) = std::fs::write(folder.join("lists.txt"), lists) {
        tracing::warn!(error = %e, "frame recording: what ran was not saved");
        failed.fetch_add(1, Relaxed);
    }
    if kept.iter().any(|p| !p.pyramid.is_empty()) {
        let none = vec![0.0f32; 2 * HZB.0 * HZB.1];
        let floats = kept.iter().flat_map(|p| if p.pyramid.is_empty() { &none } else { &p.pyramid });
        let bytes: Vec<u8> = floats.flat_map(|v| v.to_le_bytes()).collect();
        if let Err(e) = std::fs::write(folder.join("hzb.bin"), bytes) {
            tracing::warn!(error = %e, "frame recording: the depth pyramids were not saved");
            failed.fetch_add(1, Relaxed);
        }
    }
    let targets = flash_targets(&kept, &found, trigger.map(|t| t.0));
    if !targets.is_empty() {
        let report = analyze_flashes(&kept, &found, &notes_text, &targets);
        if let Err(e) = std::fs::write(folder.join("diff.txt"), report) {
            tracing::warn!(error = %e, "frame recording: diff.txt was not saved");
            failed.fetch_add(1, Relaxed);
        }
        for &i in &targets {
            if let Some(rgb) = flash_highlight_rgb(&kept[i - 1], &kept[i], &kept[i + 1]) {
                let png = crate::capture::png(kept[i].width as u32, kept[i].height as u32, &rgb);
                if let Err(e) = std::fs::write(folder.join(format!("flash-f{}-diff.png", kept[i].frame)), png) {
                    tracing::warn!(error = %e, "frame recording: diff png was not saved");
                    failed.fetch_add(1, Relaxed);
                }
            }
        }
    }
    let pictures = Mutex::new(kept.into_iter().enumerate());
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
                // SAFETY: this thread's own priority.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
                loop {
                    let next = pictures.lock().unwrap_or_else(|e| e.into_inner()).next();
                    let Some((n, p)) = next else { return };
                    let png = crate::capture::png(p.width as u32, p.height as u32, &p.rgb);
                    if let Err(e) = std::fs::write(folder.join(file_name(n, &p)), png)
                        && failed.fetch_add(1, Relaxed) == 0
                    {
                        tracing::warn!(error = %e, "frame recording: a picture was not saved");
                    }
                    if update_progress {
                        SAVED.fetch_add(1, Relaxed);
                    }
                }
            });
        }
    });
    tracing::info!(
        ?frames,
        kept = total,
        flashes = targets.len(),
        missed = MISSED.load(Relaxed),
        not_saved = failed.load(Relaxed),
        folder = %folder.display(),
        "frame recording: saved"
    );
    failed.load(Relaxed) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(frame: u64, bytes: usize) -> Picture {
        Picture {
            frame,
            ms: frame * 33,
            utc_ms: frame * 33,
            causes: [frame; 4],
            phase: 0,
            texture: 16,
            width: bytes / 3,
            height: 1,
            rgb: vec![9; bytes],
            parts: Vec::new(),
            lists: String::new(),
            pyramid: Vec::new(),
        }
    }

    #[test]
    fn a_press_counts_once_and_a_tap_between_looks_too() {
        assert!(pressed(i16::MIN, false));
        assert!(pressed(i16::MIN | 1, false));
        assert!(pressed(1, false));
        // Held, its repeats, let go.
        assert!(!pressed(i16::MIN | 1, true));
        assert!(!pressed(1, true));
        assert!(!pressed(0, false));
    }

    #[test]
    fn pictures_are_made_smaller_by_whole_steps() {
        assert_eq!([step(3840, 1920), step(1920, 1920), step(5120, 1920), step(1280, 1920)], [2, 1, 3, 1]);
        // Four by two pixels, rows of 24 bytes; the last without its padding.
        let mut rows = vec![0u8; 24 + 16];
        for (n, at) in [0, 4, 24, 28].into_iter().enumerate() {
            rows[at..at + 4].copy_from_slice(&[n as u8 * 40, 8, 100, 255]);
        }
        assert_eq!(shrink(&rows, 4, 2, 24, 2, Pixel::Rgba), (2, 1, vec![60, 8, 100, 0, 0, 0]));
        assert_eq!(shrink(&rows, 4, 2, 24, 2, Pixel::Bgra), (2, 1, vec![100, 8, 60, 0, 0, 0]));
        let ten = (1023u32 | 512 << 10 | 4 << 20).to_le_bytes();
        assert_eq!(shrink(&ten, 1, 1, 4, 1, Pixel::Rgb10), (1, 1, vec![255, 128, 1]));
        assert_eq!([28, 87, 24, 10].map(pixel), [Some(Pixel::Rgba), Some(Pixel::Bgra), Some(Pixel::Rgb10), None]);
    }

    #[test]
    fn flashes_of_one_to_three_frames_are_found_and_lasting_changes_are_not() {
        let plain = vec![[100.0; 3]; ACROSS * DOWN];
        let mut lit = plain.clone();
        lit[7] = [200.0, 100.0, 100.0];
        let find = |which: &[bool]| {
            flashes(&which.iter().map(|&l| if l { lit.as_slice() } else { plain.as_slice() }).collect::<Vec<_>>())
        };
        assert_eq!(find(&[false, false, true, false, false]), [0, 0, 1, 0, 0]);
        assert_eq!(find(&[false, true, true, true, false]), [0, 1, 1, 1, 0]);
        // A cut, one too long, and recordings too short to say.
        assert_eq!(find(&[false, false, true, true, true]), [0; 5]);
        assert_eq!(find(&[false, true, true, true, true, false]), [0; 6]);
        assert_eq!(find(&[true]), [0]);
        assert!(find(&[]).is_empty());
        // The whole picture moving on steadily is none.
        let moving: Vec<Vec<[f32; 3]>> = (0..6).map(|n| vec![[n as f32 * 20.0; 3]; ACROSS * DOWN]).collect();
        assert_eq!(flashes(&moving.iter().map(Vec::as_slice).collect::<Vec<_>>()), [0; 6]);
    }

    #[test]
    fn every_part_of_a_picture_gets_its_own_mean() {
        let (w, h) = (192, 108);
        let mut rgb = vec![10u8; w * h * 3];
        for y in 4..8 {
            rgb[(y * w + 8) * 3..(y * w + 12) * 3].fill(250);
        }
        let all = parts(&rgb, w, h);
        assert_eq!(all.len(), ACROSS * DOWN);
        for (n, p) in all.iter().enumerate() {
            assert_eq!(p[0], if n == ACROSS + 2 { 250.0 } else { 10.0 }, "part {n}");
        }
    }

    #[test]
    fn the_oldest_go_when_there_is_no_room() {
        let mut kept: VecDeque<Picture> = (0..10).map(|n| picture(n, 30)).collect();
        make_room(&mut kept, 150, false);
        assert_eq!((kept.len(), kept[0].frame), (5, 5));
        make_room(&mut kept, 150, true);
        assert_eq!((kept.len(), kept[0].frame), (3, 7));
        make_room(&mut kept, 1, true);
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn the_list_of_a_recording_names_every_frame() {
        assert_eq!(clock(86_400_000 + 3_723_004), "01:02:03.004");
        let kept: VecDeque<Picture> = [5, 6, 9].into_iter().map(|n| picture(n, 30)).collect();
        let csv = listed(&kept, &[0, 3, 0]);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[2].starts_with("0001-f6.png,6,00:00:00.198,198,33,0,3,0x10,1,1,1,1,"), "{}", lines[2]);
        // Two frames are missing between 6 and 9.
        assert!(lines[3].starts_with("0002-f9.png,9,00:00:00.297,297,99,2,0,"), "{}", lines[3]);
        let columns = |l: &str| l.split(',').count();
        assert!(lines.iter().all(|l| columns(l) == columns(lines[0])));
    }

    #[test]
    fn the_notes_of_the_frames_kept_are_saved() {
        let notes: VecDeque<(u64, u64, String)> =
            [1, 20, 25, 30, 60].into_iter().map(|f| (f, f * 33, format!("n{f}"))).collect();
        assert_eq!(noted(&notes, (25, 28)), "f20 660 n20\nf25 825 n25\nf30 990 n30\n");
        assert_eq!(culls("55679a0547649d0b"), Some("tree"));
        assert_eq!(culls("0"), None);
        assert_ne!(folded(&[1, 2]), folded(&[2, 1]));
        // Memory that is not there is said, not read.
        assert_eq!(constants(0, 16), "0x0:not there");
        assert_eq!(table(0), "not there");
        let words = [1u32, 2, 3, 4, 5];
        assert!(constants(words.as_ptr() as u64, 20).ends_with("(00000001.00000002.00000003.00000004)"));
    }

    #[test]
    fn what_went_to_the_card_is_said_in_order() {
        let memory: Vec<u8> = [3u32, 2, 1, 0, 5, 5].iter().flat_map(|w| w.to_le_bytes()).collect();
        let read = |at: u64, out: &mut [u8]| match memory.get(at as usize..at as usize + out.len()) {
            Some(bytes) => {
                out.copy_from_slice(bytes);
                true
            }
            None => false,
        };
        let exec = |arguments, kind, stride| Exec { pipeline: 77, kind, stride, max: 1, arguments };
        let of = OfList {
            execs: vec![exec(0, 10, 12), exec(12, 10, 12), exec(4096, 10, 12)],
            texts: vec!["cull".into()],
            images: Vec::new(),
            watched: vec![Watch { what: "in".into(), at: 0, len: 8, went: "w".into() }],
            dropped: [("no pipeline".to_owned(), 2)].into(),
        };
        let went = [Went::Text("run 1".into()), Went::List("0x10".into(), of), Went::Text("up".into())];
        assert_eq!(
            said(&went, 9, read),
            "== f9\nrun 1\nlist 0x10\n  cull\n  watch in 0x0+0x8 w then 58ea5264/0\n  left out 2: no pipeline\n  \
             indirect 10 3 unread 1 empty 1 work 6 at 0x0..0x1000 ?\nup\n"
        );
        // A page is read once, across its end too, and none that is not there.
        let asked = std::cell::Cell::new(0);
        let page = |at: u64, out: &mut [u8]| {
            asked.set(asked.get() + 1);
            out.fill((at / 4096) as u8);
            at < 8192
        };
        let (mut pages, mut two) = (Pages::default(), [9; 2]);
        assert!(pages.read(4095, &mut two, page) && pages.read(4000, &mut [0; 8], page));
        assert_eq!((two, asked.get()), ([0, 1], 2));
        assert!(!pages.read(8191, &mut two, page));
        // Vertices by instances, whatever comes behind them.
        assert_eq!(work(0, &memory[..16]), 6);
        assert_eq!(work(1, &memory[..20]), 6);
        assert_eq!(work(2, &[]), 0);
    }

    #[test]
    fn a_pyramid_is_kept_as_its_nearest_and_farthest() {
        // 256x128 floats, two a part each way: 1, except one of the second part.
        let (w, h) = (256, 128);
        let mut floats = vec![1.0f32; w * h];
        floats[3] = 0.25;
        floats[2] = 7.0;
        let rows: Vec<u8> = floats.iter().flat_map(|v| v.to_le_bytes()).collect();
        let all = least_and_most(&rows, w, h, w * 4, 41).expect("a format known");
        assert_eq!(all.len(), 2 * 128 * 64);
        assert_eq!((all[0], all[1], all[128 * 64], all[128 * 64 + 1]), (1.0, 0.25, 1.0, 7.0));
        assert_eq!(depth(54, &[0, 0x3c, 0, 0, 0, 0, 0, 0]), Some((2, 1.0)));
        assert_eq!(depth(54, &[0, 0xc0, 0, 0, 0, 0, 0, 0]), Some((2, -2.0)));
        assert!(least_and_most(&rows, w, h, w * 4, 28).is_none());
        // Rows that are not all there are said, not read.
        assert!(least_and_most(&rows[..100], w, h, w * 4, 41).is_none());
    }

    #[test]
    fn auto_threshold_live_flash_detector_and_diff_report_work() {
        assert_eq!(parse_auto_threshold(None), None);
        assert_eq!(parse_auto_threshold(Some("0")), None);
        assert_eq!(parse_auto_threshold(Some("1")), Some(AUTO_DEFAULT_PARTS));
        assert_eq!(parse_auto_threshold(Some("4")), Some(4));

        let plain = vec![[100.0; 3]; ACROSS * DOWN];
        let mut lit = plain.clone();
        for k in 0..8 {
            lit[k] = [200.0, 100.0, 100.0];
        }
        let make = |frame: u64, flashed: bool| {
            let mut p = picture(frame, 12);
            p.width = 2;
            p.height = 2;
            p.rgb = if flashed {
                vec![240, 240, 240, 100, 100, 100, 100, 100, 100, 100, 100, 100]
            } else {
                vec![100; 12]
            };
            p.parts = if flashed { lit.clone() } else { plain.clone() };
            p.pyramid = if flashed { vec![0.0, 0.5, 0.0, 0.5] } else { vec![0.5, 0.5, 0.5, 0.5] };
            p.lists = if flashed {
                "== f11\nrun 1\nlist 0x1\n  left out 3: no pipeline\n  indirect 10 2 unread 0 empty 2 work 0 at 0x10..0x20 [mesh tree]\n".into()
            } else {
                format!("== f{frame}\nrun 1\nlist 0x1\n  indirect 10 2 unread 0 empty 0 work 420 at 0x10..0x20 [mesh tree]\n")
            };
            p
        };
        let ring: VecDeque<Picture> = [make(10, false), make(11, true), make(12, false)].into();
        assert_eq!(detect_live_flash(&ring, 6, 0), Some((11, 8)));
        assert_eq!(detect_live_flash(&ring, 9, 0), None);
        assert_eq!(detect_live_flash(&ring, 6, 12), None);

        let report = analyze_flashes(&ring, &[0, 8, 0], "f11 100 torn copy 1 piece 685\n", &[1]);
        assert!(report.contains("FLASH FRAME f11"));
        assert!(report.contains("[ZEROED]"));
        assert!(report.contains("[mesh tree]"));
        assert!(report.contains("[DROPPED+]"));
        assert!(report.contains("HZB near (2 tiles): 1 jumped"));
        assert!(report.contains("torn copy 1 piece 685"));

        let hl = flash_highlight_rgb(&ring[0], &ring[1], &ring[2]).unwrap();
        assert_eq!(&hl[0..3], &[255, 40, 180]);
        assert_eq!(&hl[3..6], &[40, 40, 40]);
    }

    /// How long a 4K frame takes the keeping thread and a saving one.
    #[test]
    #[ignore = "a measurement"]
    fn how_long_a_frame_takes() {
        let rows: Vec<u8> = (0..3840usize * 2160).flat_map(|n| ((n * n / 977) as u32).to_le_bytes()).collect();
        let began = std::time::Instant::now();
        let (w, h, rgb) = shrink(&rows, 3840, 2160, 3840 * 4, 2, Pixel::Rgba);
        let shrunk = began.elapsed();
        let _ = parts(&rgb, w, h);
        let compared = began.elapsed();
        let png = crate::capture::png(w as u32, h as u32, &rgb);
        println!("shrunk {shrunk:?}, compared {:?}, png {:?} of {} bytes", compared - shrunk, began.elapsed() - compared, png.len());
    }
}
