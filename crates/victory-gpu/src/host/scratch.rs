//! Scratch, shared-resident, and list-upload buffer pools.

use super::*;

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
pub(super) struct Counted {
    /// Not reset since it was made.
    pub(super) fresh: std::sync::atomic::AtomicBool,
    /// The list has a prelude of its own (counted in [`OWN_PRELUDES`]).
    pub(super) prelude: std::sync::atomic::AtomicBool,
}

/// Host lists alive that have a prelude of their own (an allocator and a
/// list: [`preludes`] off), for the memory line's command memory.
pub(crate) static OWN_PRELUDES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Counted {
    pub(super) fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
            prelude: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The list made a prelude of its own.
    pub(super) fn has_prelude(&self) {
        if !self.prelude.swap(true, Ordering::Relaxed) {
            OWN_PRELUDES.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The list is reset: it is in use.
    pub(super) fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        if *self.prelude.get_mut() {
            OWN_PRELUDES.fetch_sub(1, Ordering::Relaxed);
        }
        self.used();
    }
}

/// A chunk of upload memory for lists' scratch data: the buffer, its
/// mapping.
pub(super) struct Chunk {
    pub(super) buffer: ID3D12Resource,
    pub(super) data: usize,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Upload chunks handed out front to back: the chunks (each with its
/// bytes), the one in use and the bytes used in it.
#[derive(Default)]
pub(super) struct Scratch {
    pub(super) chunks: Vec<(Chunk, u64)>,
    pub(super) current: usize,
    pub(super) used: u64,
}

// SAFETY: the chunk pointers are persistent mappings of upload buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.chunks));
    }
}

pub(super) const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk when the chunks are shared ([`scratch_pool`]): most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
pub(super) const SCRATCH_FIRST: u64 = 256 << 10;
pub(super) const SPARE_MOST: u64 = 64 << 20;
pub(super) const SPARE_KEPT: u64 = 256 << 20;

/// Whether lists share their scratch chunks: a list takes a chunk when it
/// first needs one, a small one first, and gives all of them back when it
/// is reset or dropped, for the next list. Before, a list kept every chunk
/// it ever took (4 MiB each) for as long as it lived, used or not, and the
/// host lists of held submissions, which live for one submission, each
/// made theirs anew: some 57 upload buffers of 4 MiB made, zeroed and
/// freed per frame of gameplay (run 60).
/// `VICTORY_SCRATCH_POOL=0`: chunks of 4 MiB kept by their list, as before.
pub(super) const fn scratch_pool() -> bool {
    true
}

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
pub(super) struct Spare<T> {
    pub(super) kept: Vec<(T, u64)>,
    pub(super) bytes: u64,
}

impl<T> Spare<T> {
    pub(super) const fn new() -> Self {
        Spare { kept: Vec::new(), bytes: 0 }
    }

    /// A kept thing of `size` bytes, the one given last.
    pub(super) fn take(&mut self, size: u64) -> Option<T> {
        let at = self.kept.iter().rposition(|(_, s)| *s == size)?;
        self.bytes -= size;
        Some(self.kept.remove(at).0)
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    pub(super) fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }
}

/// Scratch chunks no list holds.
pub(super) static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// A scratch chunk of `size` bytes: one kept ([`SPARE`]) or a new one.
pub(super) fn take_chunk(host: &Host, size: u64) -> Option<Chunk> {
    if scratch_pool()
        && let Some(chunk) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size)
    {
        ALIVE[3].fetch_sub(1, Ordering::Relaxed);
        ALIVE[4].fetch_sub(size, Ordering::Relaxed);
        ALIVE[5].fetch_add(1, Ordering::Relaxed);
        return Some(chunk);
    }
    let (buffer, data) = host.upload_buffer(size)?;
    name(&buffer, || "list scratch".into());
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    Some(Chunk {
        buffer,
        data: data as usize,
    })
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`SPARE_MOST`] and
/// without the pool.
pub(super) fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    if chunks.is_empty() {
        return;
    }
    let mut freed = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, size) in chunks {
            let back = if scratch_pool() {
                // (Under the commit's low line, `crate::commit`, the fewer.)
                let keep = keep_freed() && !crate::residency::limited_host_ram() && !crate::commit::low();
                let limit = if keep { SPARE_KEPT } else { SPARE_MOST };
                spare.give(chunk, size, limit)
            } else {
                Some(chunk)
            };
            match back {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// Trims `spare` down to at most `keep` bytes, returning the evicted entries
/// so callers drop their D3D12 resources outside the lock.
fn trim_pool_to<T>(spare: &mut Spare<T>, keep: u64) -> Vec<(T, u64)> {
    if spare.bytes <= keep {
        return Vec::new();
    }
    if keep == 0 {
        spare.bytes = 0;
        return std::mem::take(&mut spare.kept);
    }
    let mut freed = Vec::new();
    while spare.bytes > keep {
        let Some((item, size)) = spare.kept.pop() else {
            spare.bytes = 0;
            break;
        };
        spare.bytes = spare.bytes.saturating_sub(size);
        freed.push((item, size));
    }
    freed
}

/// Lets go of the scratch chunks kept idle, when the system is short of
/// memory (`VICTORY_RESIDENCY=1`, [`crate::residency::pressured`]).
/// Retains `pressured_spare_limit()` (`VICTORY_PRESSURED_SPARE_MB`, default
/// 16 MiB; `0` in `critical_commit()`) so the 1 s residency sweep does not
/// wipe out hot list-upload/scratch pools and trigger `MakeResident` storms.
pub(super) fn trim_spare_chunks() {
    let keep = pressured_spare_limit();
    let freed: Vec<(Chunk, u64)> = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        trim_pool_to(&mut spare, keep)
    };
    if !freed.is_empty() {
        let count = freed.len() as u64;
        let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
        ALIVE[1].fetch_sub(count, Ordering::Relaxed);
        ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
        ALIVE[3].fetch_sub(count, Ordering::Relaxed);
        ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
        drop(freed);
    }
    let freed_shared = {
        let mut spare = SHARED_RESIDENT_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        trim_pool_to(&mut spare, keep)
    };
    drop(freed_shared);
    for pool in &LIST_UPLOAD_SPARE {
        let freed_up = {
            let mut spare = pool.lock().unwrap_or_else(|e| e.into_inner());
            trim_pool_to(&mut spare, keep)
        };
        drop(freed_up);
    }
}

pub(super) static SHARED_RESIDENT_SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());
pub(super) const SHARED_SPARE_MIN_BUCKET: u64 = 64 << 10;
pub(super) const SHARED_SPARE_MAX_ONE: u64 = 8 << 20;
pub(super) const SHARED_SPARE_MOST: u64 = 128 << 20;
pub(super) const SHARED_SPARE_MOST_LIMITED: u64 = 64 << 20;

pub(super) fn shared_spare_limit(limited: bool) -> u64 {
    if limited { SHARED_SPARE_MOST_LIMITED } else { SHARED_SPARE_MOST }
}

/// `VICTORY_SHARED_POW2` (on unless `=0`): spare shared buffers are kept in
/// power-of-two buckets on every vendor, not only in NVIDIA mode. With exact
/// sizes a spare is reused only by a request of the very same size, so on AMD
/// nearly every request made a new buffer, each made resident and waited for
/// (play-20261204-083549 on an RX 6700 XT, 16 GB: this site waited 18,318
/// times, 6.3 s, the longest 40.8 ms; MakeResident overall 87,000 times,
/// 162 s, the longest 498 ms in a 27-minute run: the stutters).
fn pow2_everywhere() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHARED_POW2").is_none_or(|v| v != "0"))
}

/// `VICTORY_SHARED_POW2_MAX_KB` (default `512` KiB on non-NVIDIA; `0` disables):
/// caps power-of-two rounding for `VICTORY_SHARED_POW2` to small/medium shared
/// buffers so frequent small allocations get bucket reuse without rounding
/// 4–5 MiB shared windows up to 8 MiB and overflowing the 50% DXGI shared cap
/// on 16 GB PCs.
const SHARED_POW2_DEFAULT_MAX_KB: u64 = 512;

fn pow2_max_kb() -> Option<u64> {
    static OVERRIDE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_SHARED_POW2_MAX_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    })
}

pub(super) fn shared_bucket_with_cap(size: u64, nvidia_mode: bool, pow2_on: bool, override_kb: Option<u64>) -> u64 {
    let cap = if nvidia_mode {
        override_kb.map_or(SHARED_SPARE_MAX_ONE, |kb| kb.saturating_mul(1 << 10).min(SHARED_SPARE_MAX_ONE))
    } else if pow2_on {
        override_kb
            .unwrap_or(SHARED_POW2_DEFAULT_MAX_KB)
            .saturating_mul(1 << 10)
            .min(SHARED_SPARE_MAX_ONE)
    } else {
        0
    };
    if size > 0 && size <= cap {
        size.max(SHARED_SPARE_MIN_BUCKET).next_power_of_two().min(SHARED_SPARE_MAX_ONE)
    } else {
        size
    }
}

pub(super) fn shared_bucket_for(size: u64, nvidia_mode: bool) -> u64 {
    shared_bucket_with_cap(size, nvidia_mode, pow2_everywhere(), pow2_max_kb())
}

pub(crate) fn take_shared_buffer(host: &Host, size: u64, zero: bool) -> Option<(ID3D12Resource, *mut u8)> {
    let alloc = shared_bucket_for(size, victory_shader::emit::nvidia_mode());
    if alloc <= SHARED_SPARE_MAX_ONE
        && let Some(chunk) = SHARED_RESIDENT_SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(alloc)
    {
        let data = chunk.data as *mut u8;
        if zero && size > 0 {
            // SAFETY: persistent mapping of `alloc >= size` bytes owned exclusively here.
            unsafe { std::ptr::write_bytes(data, 0, size as usize) };
        }
        return Some((chunk.buffer, data));
    }
    host.shared_buffer(alloc)
}

/// Spare-pool ceiling (in bytes) retained under `residency::pressured() ||
/// commit::low()` (`VICTORY_PRESSURED_SPARE_MB`, default 16 MiB; `0`: drop
/// spares under pressure as before). Dropping the pool to 0 on 16 GB PCs
/// forced every command list to recreate upload buffers via
/// `CreateCommittedResource` + `MakeResident` (`refresh.rs:1608`: 29,927
/// calls / 56.2 s / max 904 ms in a 10-minute RT run).
pub(super) fn pressured_spare_limit_for(override_mb: Option<u64>, critical: bool) -> u64 {
    if critical {
        return 0;
    }
    override_mb.unwrap_or(16).saturating_mul(1 << 20)
}

fn pressured_spare_limit() -> u64 {
    static OVERRIDE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let override_mb = *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_PRESSURED_SPARE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    });
    pressured_spare_limit_for(override_mb, crate::residency::critical_commit())
}

pub(crate) fn give_shared_buffer(buffer: ID3D12Resource, data: *mut u8, size: u64) {
    let alloc = shared_bucket_for(size, victory_shader::emit::nvidia_mode());
    if alloc == 0 || alloc > SHARED_SPARE_MAX_ONE {
        return;
    }
    let pressured = crate::residency::pressured() || crate::commit::low();
    let limit = if pressured {
        pressured_spare_limit()
    } else {
        shared_spare_limit(crate::residency::limited_host_ram())
    };
    if limit == 0 || alloc > limit {
        return;
    }
    let chunk = Chunk { buffer, data: data as usize };
    let back = SHARED_RESIDENT_SPARE.lock().unwrap_or_else(|e| e.into_inner()).give(chunk, alloc, limit);
    drop(back);
}

/// Pooled list upload buffers (`HostList::upload`), indexed by `[0]` upload
/// heap (`Host::upload_buffer`) and `[1]` later shared buffer
/// (`Host::later_shared_buffer`).
pub(super) static LIST_UPLOAD_SPARE: [Mutex<Spare<Chunk>>; 2] = [Mutex::new(Spare::new()), Mutex::new(Spare::new())];
pub(super) const LIST_UPLOAD_MAX_ONE: u64 = 4 << 20;
pub(super) const LIST_UPLOAD_MOST: u64 = 64 << 20;
pub(super) const LIST_UPLOAD_MOST_LIMITED: u64 = 32 << 20;

pub(super) fn list_upload_limit(limited: bool) -> u64 {
    if limited { LIST_UPLOAD_MOST_LIMITED } else { LIST_UPLOAD_MOST }
}

pub(super) fn take_list_upload(host: &Host, size: u64, shared: bool) -> Option<(ID3D12Resource, *mut u8, u64, bool)> {
    if size <= LIST_UPLOAD_MAX_ONE {
        let alloc = size.max(4096).next_power_of_two();
        if let Some(chunk) = LIST_UPLOAD_SPARE[usize::from(shared)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(alloc)
        {
            return Some((chunk.buffer, chunk.data as *mut u8, alloc, true));
        }
        let (buffer, data) = if shared {
            host.later_shared_buffer(alloc)?
        } else {
            host.upload_buffer(alloc)?
        };
        return Some((buffer, data, alloc, true));
    }
    let (buffer, data) = if shared {
        host.later_shared_buffer(size)?
    } else {
        host.upload_buffer(size)?
    };
    Some((buffer, data, size, false))
}

pub(super) fn give_list_uploads(uploads: &mut Vec<HeldUpload>) {
    if uploads.is_empty() {
        return;
    }
    let pressured = crate::residency::pressured() || crate::commit::low();
    let limit = if pressured {
        pressured_spare_limit()
    } else {
        list_upload_limit(crate::residency::limited_host_ram())
    };
    let can_keep = limit > 0;
    let mut freed: Vec<ID3D12Resource> = Vec::new();
    let mut by_kind: [Vec<(Chunk, u64)>; 2] = [Vec::new(), Vec::new()];
    for u in uploads.drain(..) {
        if can_keep
            && let Some(shared) = u.pool
            && u.size <= LIST_UPLOAD_MAX_ONE
            && u.size <= limit
            && references(&u.buffer) == 1
        {
            by_kind[usize::from(shared)].push((Chunk { buffer: u.buffer, data: u.data }, u.size));
        } else {
            freed.push(u.buffer);
        }
    }
    for (kind, items) in by_kind.into_iter().enumerate() {
        if items.is_empty() {
            continue;
        }
        let mut spare = LIST_UPLOAD_SPARE[kind].lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, size) in items {
            if let Some(rejected) = spare.give(chunk, size, limit) {
                freed.push(rejected.buffer);
            }
        }
    }
    drop(freed);
}

#[cfg(test)]
mod pressured_spare_tests {
    use super::{SHARED_SPARE_MAX_ONE, pressured_spare_limit_for, shared_bucket_with_cap};

    #[test]
    fn pressured_spare_keeps_small_floor_except_in_critical_commit() {
        assert_eq!(pressured_spare_limit_for(None, false), 16 << 20);
        assert_eq!(pressured_spare_limit_for(Some(32), false), 32 << 20);
        assert_eq!(pressured_spare_limit_for(Some(0), false), 0);
        assert_eq!(pressured_spare_limit_for(None, true), 0);
    }

    #[test]
    fn shared_bucket_caps_non_nvidia_pow2_to_small_buffers() {
        assert_eq!(shared_bucket_with_cap(12 << 10, false, true, None), 64 << 10);
        assert_eq!(shared_bucket_with_cap(180 << 10, false, true, None), 256 << 10);
        assert_eq!(shared_bucket_with_cap(512 << 10, false, true, None), 512 << 10);
        assert_eq!(shared_bucket_with_cap(5 << 20, false, true, None), 5 << 20);
        assert_eq!(shared_bucket_with_cap(180 << 10, false, false, None), 180 << 10);
        assert_eq!(shared_bucket_with_cap(180 << 10, false, true, Some(0)), 180 << 10);
        assert_eq!(shared_bucket_with_cap(5 << 20, true, false, None), SHARED_SPARE_MAX_ONE);
    }
}
