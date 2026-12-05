//! Scales the title's streaming pool budget AND all ten per-category
//! streaming budgets proportionally before the streaming pager initializes
//! (`VICTORY_STREAM_BUDGET_MB=<mb>`; off without it).
//!
//! Unlike `VICTORY_TITLE_TEX_POOL_MB`, which lowers only the top-level pool
//! cap and leaves the ten category caps at their Series X sizes (causing
//! categories to request past the pool cap and retry-storm), this hooks
//! `xmem_pager_init` (`+0x1e6c110`, called immediately after
//! `xmem_set_stream_budgets` writes `+0x9c3e060` and `+0x98d26e0` and before
//! any streaming hand-out) and scales all ten category budgets proportionally
//! alongside the pool budget.
//!
//! Layout for `game_scarlett_master.exe` 1.0.2.1 (`b99f876b...`):
//! - `xmem_pager_init`: `+0x1e6c110`, prologue `push r15 ; push r14 ; push r13 ; push r12` (8 bytes)
//! - `g_mem_stream_pool_budget`: `+0x9c3e060` (`u64` bytes, 6,236 MB on Series X)
//! - `g_mem_stream_category_budgets`: `+0x98d26e0` (`[u64; 10]` bytes)

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

pub use crate::title_quality::Patched;

/// Number of per-category streaming budgets at `CATEGORIES_AT`.
pub const CATEGORIES: usize = 10;
/// `xmem_pager_init` RVA in `game_scarlett_master.exe` 1.0.2.1.
pub const PAGER_INIT_AT: usize = 0x1e6_c110;
/// `push r15 ; push r14 ; push r13 ; push r12`.
pub const PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
/// `g_mem_stream_pool_budget` (`u64` bytes) RVA.
pub const POOL_BUDGET_AT: usize = 0x9c3_e060;
/// `g_mem_stream_category_budgets` (`[u64; 10]` bytes) RVA.
pub const CATEGORIES_AT: usize = 0x98d_26e0;

static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static ASKED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Parses `VICTORY_STREAM_BUDGET_MB` (1024..=6236 MiB) into 64 KiB-aligned bytes.
pub fn asked_bytes() -> Option<u64> {
    let mb: u64 = std::env::var("VICTORY_STREAM_BUDGET_MB")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if mb == 0 {
        return None;
    }
    let clamped = mb.clamp(1024, 6236);
    Some((clamped << 20) & !0xFFFF)
}

/// Scales a category budget `cat` by `asked / own`, rounded down to 64 KiB.
pub fn scale_budget(cat: u64, own: u64, asked: u64) -> u64 {
    if own == 0 || asked >= own {
        return cat;
    }
    ((u128::from(cat) * u128::from(asked) / u128::from(own)) as u64) & !0xFFFF
}

fn rel(end: usize, to: usize) -> Option<[u8; 4]> {
    Some(i32::try_from(to as i64 - end as i64).ok()?.to_le_bytes())
}

/// Trampoline at `stub`: saves `rcx, rdx, r8, r9`, calls `callback()`,
/// restores arg registers, runs the original 8-byte `PROLOGUE`, and jumps to
/// `target + PROLOGUE.len()`.
///
/// Stack alignment: at function entry `rsp = 16k + 8`; four pushes bring it to
/// `16k - 24`; `sub rsp, 0x28` aligns to `16k - 64` (16-byte aligned + 32-byte
/// Win64 shadow space).
fn stub(stub_at: usize, target: usize, callback: usize) -> Option<Vec<u8>> {
    let mut code = vec![
        0x51, // push rcx
        0x52, // push rdx
        0x41, 0x50, // push r8
        0x41, 0x51, // push r9
        0x48, 0x83, 0xec, 0x28, // sub rsp, 0x28
        0x48, 0xb8, // mov rax, imm64
    ];
    code.extend((callback as u64).to_le_bytes());
    code.extend([
        0xff, 0xd0, // call rax
        0x48, 0x83, 0xc4, 0x28, // add rsp, 0x28
        0x41, 0x59, // pop r9
        0x41, 0x58, // pop r8
        0x5a, // pop rdx
        0x59, // pop rcx
    ]);
    code.extend(PROLOGUE);
    code.push(0xe9); // jmp rel32
    let end = stub_at + code.len() + 4;
    code.extend(rel(end, target + PROLOGUE.len())?);
    Some(code)
}

extern "system" fn lower_stream_budgets_hook() {
    let base = IMAGE_BASE.load(Relaxed);
    let asked = ASKED_BYTES.load(Relaxed) & !0xFFFF;
    if base == 0 || asked == 0 {
        return;
    }
    let budget_ptr = (base + POOL_BUDGET_AT) as *mut u64;
    // SAFETY: mapped title image globals; `xmem_pager_init` runs single-threaded
    // right after `xmem_set_stream_budgets` and before any streaming hand-out.
    let own = unsafe { budget_ptr.read_volatile() };
    if own == 0 || asked >= own {
        tracing::info!(
            asked_mb = asked >> 20,
            title_mb = own >> 20,
            "stream budget (VICTORY_STREAM_BUDGET_MB): not below title's own; keeping title's"
        );
        return;
    }
    let mut cats = [[0u64; 2]; CATEGORIES];
    for (i, c) in cats.iter_mut().enumerate() {
        let ptr = (base + CATEGORIES_AT + i * 8) as *mut u64;
        // SAFETY: 10 contiguous `u64` category budgets in the mapped title image.
        unsafe {
            c[0] = ptr.read_volatile();
            c[1] = scale_budget(c[0], own, asked);
            ptr.write_volatile(c[1]);
        }
    }
    // SAFETY: pool budget global in the mapped title image.
    unsafe { budget_ptr.write_volatile(asked) };
    let fmt = |idx: usize| {
        cats.iter()
            .map(|c| format!("{:.0}", c[idx] as f64 / 1_048_576.0))
            .collect::<Vec<_>>()
            .join(",")
    };
    tracing::info!(
        from_mb = own >> 20,
        to_mb = asked >> 20,
        cats_from_mb = %fmt(0),
        cats_to_mb = %fmt(1),
        "stream budget lowered proportionally across pool + 10 categories (VICTORY_STREAM_BUDGET_MB)"
    );
}

/// Installs the `xmem_pager_init` budget-scaling hook if `VICTORY_STREAM_BUDGET_MB` is set.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize) {
    let Some(bytes) = asked_bytes() else {
        return;
    };
    use crate::constant_ring::{matches, write_code};
    // SAFETY: caller guarantees mapped image.
    match unsafe { matches(base, size, PAGER_INIT_AT, &PROLOGUE) } {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                site = format_args!("{:#x}", PAGER_INIT_AT),
                "stream budget (VICTORY_STREAM_BUDGET_MB): xmem_pager_init bytes differ (another build?); skipped"
            );
            return;
        }
        Err(why) => {
            tracing::warn!(why, "stream budget (VICTORY_STREAM_BUDGET_MB): check failed; skipped");
            return;
        }
    }
    if POOL_BUDGET_AT + 8 > size || CATEGORIES_AT + CATEGORIES * 8 > size {
        tracing::warn!("stream budget (VICTORY_STREAM_BUDGET_MB): globals outside image; skipped");
        return;
    }
    let target = base + PAGER_INIT_AT;
    let Some(stub_at) = crate::console_insn::near(target) else {
        tracing::warn!("stream budget (VICTORY_STREAM_BUDGET_MB): no code room near target; skipped");
        return;
    };
    let cb = lower_stream_budgets_hook as *const () as usize;
    let (Some(code), Some(to_stub)) = (stub(stub_at, target, cb), rel(target + 5, stub_at)) else {
        tracing::warn!("stream budget (VICTORY_STREAM_BUDGET_MB): stub out of reach; skipped");
        return;
    };
    IMAGE_BASE.store(base, Relaxed);
    ASKED_BYTES.store(bytes, Relaxed);
    let mut jump = vec![0xe9];
    jump.extend(to_stub);
    jump.extend([0x90, 0x90, 0x90]); // pad rest of 8-byte prologue
    // SAFETY: fresh executable stub near target; verified 8-byte prologue written before code runs.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub_at as *mut u8, code.len());
        if let Err(why) = write_code(target, &jump) {
            tracing::warn!(why, "stream budget (VICTORY_STREAM_BUDGET_MB): patch write failed");
            return;
        }
    }
    tracing::info!(
        target_mb = bytes >> 20,
        site = format_args!("{:#x}", PAGER_INIT_AT),
        "stream budget hook installed on xmem_pager_init (VICTORY_STREAM_BUDGET_MB)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_budget_proportional_and_64k_aligned() {
        let own = 6236u64 << 20;
        let asked = 4096u64 << 20;
        let scaled = scale_budget(1024u64 << 20, own, asked);
        assert_eq!(scaled & 0xFFFF, 0);
        assert!(scaled > (670 << 20) && scaled < (675 << 20));
        assert_eq!(scale_budget(512 << 20, own, own), 512 << 20);
    }

    #[test]
    fn stub_preserves_prologue_and_jumps_past_it() {
        let code = stub(0x1000, 0x5000, 0x1122_3344_5566_7788).unwrap();
        let p_off = code.len() - 5 - PROLOGUE.len();
        assert_eq!(&code[p_off..p_off + PROLOGUE.len()], &PROLOGUE);
        assert_eq!(code[code.len() - 5], 0xe9);
        let disp = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        assert_eq!((0x1000 + code.len()) as i64 + i64::from(disp), 0x5008);
    }
}
