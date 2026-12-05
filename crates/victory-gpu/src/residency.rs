//! Host-memory admission for speculative texture work and reusable upload storage.
//!
//! From codec-d/cool_fox (641835a4, fabb872a, c64fc9b4, 08e4574d, e94d277a; the
//! values of the last). Only with `VICTORY_RESIDENCY=1` ([`on`]): the memory
//! of the system is then asked once a second; below 3 GiB of free RAM or 4 GiB
//! of commit (out again above 5 / 6) texture prefetch is limited to 64 MiB a
//! frame and idle scratch and staging blocks are let go; below 1.5 GiB of
//! commit to 16 MiB; the texture pass stops below 512 MiB of commit, new
//! staging blocks for textures picked by index below 1 GiB. With 32 GiB of RAM
//! or less (or `VICTORY_RESIDENCY_LIMITED=1`) the budgets of a smaller PC.
//! Off, nothing here changes anything, except that for 500 ms after the card
//! refused memory (E_OUTOFMEMORY) the texture pass stops ([`upload_refused`]).
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;

/// `VICTORY_RESIDENCY=1`: the memory budgets of this module (off by default).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RESIDENCY").is_some_and(|v| v == "1"))
}
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(status.ullAvailPageFile, Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    if !on() {
        return true;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    if !on() {
        return true;
    }
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| {
        on() && (std::env::var_os("VICTORY_RESIDENCY_LIMITED").is_some_and(|v| v == "1")
            || memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB))
    })
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    if !on() {
        return;
    }
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, status.ullAvailPageFile);
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    governor(physical);
    let was = pressured();
    let pressure = next_pressure(was, physical, commit);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetProcessWorkingSetSizeEx(process: *mut core::ffi::c_void, min: usize, max: usize, flags: u32) -> i32;
    fn GetProcessWorkingSetSizeEx(process: *mut core::ffi::c_void, min: *mut usize, max: *mut usize, flags: *mut u32) -> i32;
    fn GetCurrentProcess() -> *mut core::ffi::c_void;
}
const HARDWS_MIN_DISABLE: u32 = 0x2;
const HARDWS_MAX_ENABLE: u32 = 0x4;
const HARDWS_MAX_DISABLE: u32 = 0x8;

/// The next hard cap of our working set, or `None` to lift it: below the
/// target of free RAM the cap is the working set less the shortfall (at
/// most 512 MiB a step, never under `floor`); it is lifted again once
/// free RAM is 1 GiB above the target.
fn next_cap(capped: bool, working: u64, physical: u64, target: u64, floor: u64) -> Option<Option<u64>> {
    if physical < target {
        let step = (target - physical).min(512 * MIB);
        let cap = working.saturating_sub(step).max(floor);
        return (cap < working).then_some(Some(cap));
    }
    if capped && physical > target + GIB {
        return Some(None);
    }
    None
}

/// This process's working set in bytes (0 if the system will not say).
fn working_set() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    // SAFETY: plain data, sized for the call; our own process.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess().cast(), &mut c, c.cb) } != 0;
    if ok { c.WorkingSetSize as u64 } else { 0 }
}

/// `VICTORY_WS_GOVERNOR_SOFT=1` (off unless set): the governor's cap is a
/// soft maximum (`QUOTA_LIMITS_HARDWS_MAX_DISABLE`): Windows' working-set
/// manager trims us toward it by page age in its own passes instead of
/// evicting a page in-line on every touching thread at the hard cap.
fn soft_cap() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WS_GOVERNOR_SOFT").is_some_and(|v| v == "1"))
}

fn cap_flags(soft: bool) -> u32 {
    HARDWS_MIN_DISABLE | if soft { HARDWS_MAX_DISABLE } else { HARDWS_MAX_ENABLE }
}

/// `VICTORY_WS_GOVERNOR_MB=<n>`: keep about n MB of the PC's memory free by
/// capping this process's working set, so Windows moves the pages we used
/// least lately out of RAM a little at a time, before memory runs out and it
/// trims everything at once. Never below `VICTORY_WS_GOVERNOR_FLOOR_MB`
/// (4096); a step at most every 5 s; lifting restores the limits we started
/// with. Unset: off.
fn governor(physical: u64) {
    static TARGET: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    let Some((target, floor)) = *TARGET.get_or_init(|| {
        let mb = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        let target = mb("VICTORY_WS_GOVERNOR_MB")?;
        Some((target * MIB, mb("VICTORY_WS_GOVERNOR_FLOOR_MB").unwrap_or(4096) * MIB))
    }) else {
        return;
    };
    static CAPPED: AtomicBool = AtomicBool::new(false);
    static TIMES: AtomicU64 = AtomicU64::new(0);
    static ORIGINAL: OnceLock<(usize, usize, u32)> = OnceLock::new();
    static LAST_CHANGE: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    if now < LAST_CHANGE.load(Ordering::Relaxed) + 5_000 {
        return;
    }
    let working = working_set();
    let capped = CAPPED.load(Ordering::Relaxed);
    let Some(next) = next_cap(capped, working, physical, target, floor) else { return };
    let original = *ORIGINAL.get_or_init(|| {
        let (mut min, mut max, mut flags) = (0usize, 0usize, 0u32);
        // SAFETY: our own process's pseudo handle and three out-parameters.
        let ok = unsafe { GetProcessWorkingSetSizeEx(GetCurrentProcess(), &mut min, &mut max, &mut flags) } != 0;
        if ok { (min, max, flags) } else { (200 << 10, 1380 << 10, 0) }
    });
    let (min, max, flags) = match next {
        Some(cap) => (original.0.min(cap as usize), cap as usize, cap_flags(soft_cap())),
        None => (original.0, original.1, HARDWS_MIN_DISABLE | HARDWS_MAX_DISABLE),
    };
    // SAFETY: our own process's pseudo handle; sizes only.
    let ok = unsafe { SetProcessWorkingSetSizeEx(GetCurrentProcess(), min, max, flags) } != 0;
    LAST_CHANGE.store(now, Ordering::Relaxed);
    if !ok {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let error = std::io::Error::last_os_error();
        ONCE.call_once(|| tracing::warn!("working set governor: the cap was refused: {error}"));
        return;
    }
    CAPPED.store(next.is_some(), Ordering::Relaxed);
    let times = TIMES.fetch_add(1, Ordering::Relaxed) + 1;
    match next {
        Some(cap) => tracing::info!(
            physical_free_mib = physical >> 20,
            working_set_mib = working >> 20,
            cap_mib = cap >> 20,
            times,
            soft = soft_cap(),
            "working set governor: capped"
        ),
        None => tracing::info!(
            physical_free_mib = physical >> 20,
            working_set_mib = working >> 20,
            times,
            "working set governor: cap lifted"
        ),
    }
}

/// True when OS commit headroom is critically low (< 1.5 GiB) or an allocation
/// just failed with `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    if !on() {
        return false;
    }
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < 1536 * MIB
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn the_governor_caps_by_the_shortfall_and_lifts_with_room() {
        use super::next_cap;
        let (target, floor) = (1536 * MIB, 4608 * MIB);
        assert_eq!(next_cap(false, 8 * GIB, 1024 * MIB, target, floor), Some(Some(8 * GIB - 512 * MIB)));
        assert_eq!(next_cap(true, 4700 * MIB, 512 * MIB, target, floor), Some(Some(floor)));
        assert_eq!(next_cap(true, floor, 512 * MIB, target, floor), None);
        assert_eq!(next_cap(true, 6 * GIB, target + 512 * MIB, target, floor), None);
        assert_eq!(next_cap(true, 6 * GIB, target + GIB + MIB, target, floor), Some(None));
        assert_eq!(next_cap(false, 6 * GIB, target + GIB + MIB, target, floor), None);
    }

    #[test]
    fn soft_cap_uses_hardws_max_disable() {
        use super::{HARDWS_MAX_DISABLE, HARDWS_MAX_ENABLE, HARDWS_MIN_DISABLE, cap_flags};
        assert_eq!(cap_flags(false), HARDWS_MIN_DISABLE | HARDWS_MAX_ENABLE);
        assert_eq!(cap_flags(true), HARDWS_MIN_DISABLE | HARDWS_MAX_DISABLE);
    }
}
