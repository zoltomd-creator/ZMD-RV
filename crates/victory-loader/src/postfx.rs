//! Live post-processing toggles in the title's PostFX subsystem:
//! **Vignette** (`VICTORY_VIGNETTE`) and **Depth of Field** (`VICTORY_DOF`),
//! both on by default and switchable live from the in-game F1 overlay.
//!
//! What the title does (`game_scarlett_master.exe` 1.0.2.1, image offsets):
//!
//! - **Vignette** (`+0x67e270`, `Vignette::PackParams(out, in)`):
//!   every vignette in the game — TimeCycle radial vignette (`+0x67e110` at 5
//!   PostFX CBV sites), script/effect vignette layers, and UI/overlay vignette
//!   (`+0x290d940`) — passes its `0x38`-byte input struct through `+0x67e270`
//!   to compute the shader CBV parameters (`intensity` at `in + 0x30`, RGBA
//!   color at `in + 0x34`). Redirecting `rdx` (`in`) to a 16-byte-aligned
//!   all-zero struct when vignette is off zeroes intensity and color across
//!   every pass cleanly (radii clamp to `1e-5`, so no NaN/Inf) and restores
//!   all vignette passes immediately when switched back on.
//! - **Depth of Field** (3 coordinated hooks):
//!   1. `+0x983660` (`DoF::Update(dof_obj, ctx)`): the heap-allocated DoF
//!      object (`+0x9e24e70`) stores its configured mode at `+0xa4`, active
//!      mode at `+0x1b8`, and per-frame prepared flag at `+0x278`. Every
//!      Bokeh/Adaptive/Simple DoF gate (`+0x983660`, `PostFX::Render` at
//!      `+0x17bde15`/`+0x17bdff2`/`+0x17be48a`, SRV fallback binder
//!      `+0x1fb3c60`, `+0x28fe780`, `+0x32a2cd0`, `+0x45129c0`) tests
//!      `*(i32*)(dof_obj + 0x1b8) != 0` and `+0x28ead60` also tests
//!      `*(u8*)(dof_obj + 0x278) == 1`. Clearing both when off (and restoring
//!      `+0x1b8` from `+0xa4` when on) skips all main DoF passes cleanly.
//!   2. `+0x1fb3ee0` (`DoF::ComputeFocusRange(in, ctx, out_near, out_far, out_active)`):
//!      computes thin-lens near/far focus planes independently of `+0x1b8`.
//!      When off, zeroes `*out_near`, `*out_far`, and `*out_active` and returns.
//!   3. `+0x9d8300` (`DoF::PushFocusPlanes(in, out_flag, state, ctx)`):
//!      pushes thin-lens focus planes to `DAT_149aae570` independently of
//!      `+0x1b8`. When off, clears `rcx` (`in = NULL`) so the title executes
//!      its own built-in reset-and-return path (`+0x9d8440`).
//!
//! Every site's instruction prefix is verified against expected bytes before
//! patching; another build of the title is left alone and logged.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub use crate::title_quality::Patched;

/// Live flags read directly by the installed x86-64 trampolines (`1` = on, `0` = off).
static VIGNETTE_ENABLED: AtomicBool = AtomicBool::new(true);
static DOF_ENABLED: AtomicBool = AtomicBool::new(true);

/// Whether each hook group was installed on the title image.
static VIGNETTE_HOOKED: AtomicBool = AtomicBool::new(false);
static DOF_HOOKED: AtomicBool = AtomicBool::new(false);

/// 16-byte-aligned all-zero vignette input struct (`+0x67e270` reads it with
/// `vmovaps`), producing `intensity = 0.0`, `color = 0`, and safe clamped radii.
#[repr(C, align(16))]
struct ZeroVignette([u8; 64]);

static ZERO_VIGNETTE: ZeroVignette = ZeroVignette([0u8; 64]);

/// Updates the live Vignette flag (takes effect on the next frame).
pub fn set_vignette(on: bool) {
    VIGNETTE_ENABLED.store(on, Relaxed);
}

/// Current live Vignette state.
pub fn vignette_enabled() -> bool {
    VIGNETTE_ENABLED.load(Relaxed)
}

/// Whether the Vignette hook is active.
pub fn vignette_hooked() -> bool {
    VIGNETTE_HOOKED.load(Relaxed)
}

/// Updates the live Depth of Field flag (takes effect on the next frame).
pub fn set_dof(on: bool) {
    DOF_ENABLED.store(on, Relaxed);
}

/// Current live Depth of Field state.
pub fn dof_enabled() -> bool {
    DOF_ENABLED.load(Relaxed)
}

/// Whether the Depth of Field hook is active.
pub fn dof_hooked() -> bool {
    DOF_HOOKED.load(Relaxed)
}

/// Where the PostFX sites live and their expected bytes.
pub struct Layout {
    pub vignette_at: usize,
    pub vignette_head: &'static [u8],
    pub dof_at: usize,
    pub dof_head: &'static [u8],
    pub dof_range_at: usize,
    pub dof_range_head: &'static [u8],
    pub dof_focus_at: usize,
    pub dof_focus_head: &'static [u8],
}

/// First 7 bytes of `+0x67e270`: `push rsi ; push rdi ; push rbx ; sub rsp, 0x60`.
pub const VIGNETTE_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x60];

/// First 7 bytes of `+0x983660`: `push rsi ; push rdi ; push rbx ; sub rsp, 0x20`.
pub const DOF_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];

/// First 7 bytes of `+0x1fb3ee0`: `push r15 ; push r14 ; push rsi ; push rdi ; push rbx`.
pub const DOF_RANGE_PROLOGUE: [u8; 7] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53];

/// First 5 bytes of `+0x9d8300`: `push r14 ; push rsi ; push rdi ; push rbx`.
pub const DOF_FOCUS_PROLOGUE: [u8; 5] = [0x41, 0x56, 0x56, 0x57, 0x53];

/// `game_scarlett_master.exe` 1.0.2.1.
pub const TITLE: Layout = Layout {
    // push rsi ; push rdi ; push rbx ; sub rsp, 60h ; vmovaps [rsp+50h], xmm9 ; vmovaps ...
    vignette_at: 0x67_e270,
    vignette_head: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x60, 0xc5, 0x78, 0x29, 0x4c, 0x24, 0x50, 0xc5, 0x78, 0x29,
    ],
    // push rsi ; push rdi ; push rbx ; sub rsp, 20h ; mov ebx, [rcx+1b8h] ;
    // mov rsi, rcx ; mov rdi, rdx ; mov ecx, ebx ; call +0x6170 ; test al, al ; jz +0x1f
    dof_at: 0x98_3660,
    dof_head: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x8b, 0x99, 0xb8, 0x01, 0x00, 0x00, 0x48, 0x89, 0xce, 0x48, 0x89,
        0xd7, 0x89, 0xd9, 0xe8, 0xf6, 0x2a, 0x68, 0xff, 0x84, 0xc0, 0x74, 0x1f,
    ],
    // push r15 ; push r14 ; push rsi ; push rdi ; push rbx ; sub rsp, 20h ; mov rax, [rip+...]
    dof_range_at: 0x1fb_3ee0,
    dof_range_head: &[
        0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x05, 0x7e, 0x86,
    ],
    // push r14 ; push rsi ; push rdi ; push rbx ; sub rsp, 78h ; vmovaps [rsp+60h], xmm7 ; ...
    dof_focus_at: 0x9d_8300,
    dof_focus_head: &[
        0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x78, 0xc5, 0xf8, 0x29, 0x7c, 0x24, 0x60, 0xc5,
    ],
};

fn rel(end: usize, to: usize) -> Option<[u8; 4]> {
    Some(i32::try_from(to as i64 - end as i64).ok()?.to_le_bytes())
}

/// Trampoline for `Vignette::PackParams` (`+0x67e270`):
/// checks `*flag_ptr`; if 0 (vignette off), points `rdx` at `zero_ptr`
/// (`&ZERO_VIGNETTE`, 16-byte aligned all-zero input); then runs the displaced
/// 7-byte prologue and jumps to `site + 7`.
fn vignette_stub(stub_at: usize, site: usize, flag_ptr: usize, zero_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(37);
    // 0..10: mov rax, imm64 (flag_ptr)
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (+10 -> offset 25)
    code.extend([0x75, 0x0a]);
    // 15..25: mov rdx, imm64 (zero_ptr)
    code.extend([0x48, 0xba]);
    code.extend((zero_ptr as u64).to_le_bytes());
    // 25..32 (.orig): push rsi ; push rdi ; push rbx ; sub rsp, 0x60
    code.extend(VIGNETTE_PROLOGUE);
    // 32..37: jmp site + 7
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + VIGNETTE_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 37);
    Some(code)
}

/// Trampoline for `DoF::Update` (`+0x983660`):
/// reads `*flag_ptr`; when off, clears `[rcx + 0x278]` (prepared flag) and
/// writes `0` to `[rcx + 0x1b8]` (active mode); when on, restores `[rcx + 0x1b8]`
/// from `[rcx + 0xa4]` (configured mode); then runs the displaced 7-byte
/// prologue and jumps to `site + 7`.
fn dof_stub(stub_at: usize, site: usize, flag_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(53);
    // 0..10: mov rax, imm64
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: xor r10d, r10d
    code.extend([0x45, 0x31, 0xd2]);
    // 13..16: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 16..18: jne .on (+9 -> offset 27)
    code.extend([0x75, 0x09]);
    // 18..25: mov byte ptr [rcx + 0x278], 0
    code.extend([0xc6, 0x81, 0x78, 0x02, 0x00, 0x00, 0x00]);
    // 25..27: jmp .store (+7 -> offset 34)
    code.extend([0xeb, 0x07]);
    // 27..34 (.on): mov r10d, dword ptr [rcx + 0xa4]
    code.extend([0x44, 0x8b, 0x91, 0xa4, 0x00, 0x00, 0x00]);
    // 34..41 (.store): mov dword ptr [rcx + 0x1b8], r10d
    code.extend([0x44, 0x89, 0x91, 0xb8, 0x01, 0x00, 0x00]);
    // 41..48: push rsi ; push rdi ; push rbx ; sub rsp, 0x20
    code.extend(DOF_PROLOGUE);
    // 48..53: jmp site + 7
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + DOF_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 53);
    Some(code)
}

/// Trampoline for `DoF::ComputeFocusRange` (`+0x1fb3ee0`):
/// when `*flag_ptr == 0`, clears `*r8 = 0`, `*r9 = 0`, and `*(u8*)[rsp + 0x28] = 0`
/// and returns immediately; otherwise runs the displaced 7-byte prologue and
/// jumps to `site + 7`.
fn dof_range_stub(stub_at: usize, site: usize, flag_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(65);
    // 0..10: mov rax, imm64
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (+38 -> offset 53)
    code.extend([0x75, 0x26]);
    // 15..18: test r8, r8
    code.extend([0x4d, 0x85, 0xc0]);
    // 18..20: jz +7 -> offset 27
    code.extend([0x74, 0x07]);
    // 20..27: mov dword ptr [r8], 0
    code.extend([0x41, 0xc7, 0x00, 0x00, 0x00, 0x00, 0x00]);
    // 27..30: test r9, r9
    code.extend([0x4d, 0x85, 0xc9]);
    // 30..32: jz +7 -> offset 39
    code.extend([0x74, 0x07]);
    // 32..39: mov dword ptr [r9], 0
    code.extend([0x41, 0xc7, 0x01, 0x00, 0x00, 0x00, 0x00]);
    // 39..44: mov rax, qword ptr [rsp + 0x28]
    code.extend([0x48, 0x8b, 0x44, 0x24, 0x28]);
    // 44..47: test rax, rax
    code.extend([0x48, 0x85, 0xc0]);
    // 47..49: jz +3 -> offset 52
    code.extend([0x74, 0x03]);
    // 49..52: mov byte ptr [rax], 0
    code.extend([0xc6, 0x00, 0x00]);
    // 52..53: ret
    code.push(0xc3);
    // 53..60 (.orig): push r15 ; push r14 ; push rsi ; push rdi ; push rbx
    code.extend(DOF_RANGE_PROLOGUE);
    // 60..65: jmp site + 7
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + DOF_RANGE_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 65);
    Some(code)
}

/// Trampoline for `DoF::PushFocusPlanes` (`+0x9d8300`):
/// when `*flag_ptr == 0`, clears `rcx` (`param_1 = NULL`) so the function takes
/// its built-in reset-and-return path without pushing focus planes; then runs
/// the displaced 5-byte prologue and jumps to `site + 5`.
fn dof_focus_stub(stub_at: usize, site: usize, flag_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(27);
    // 0..10: mov rax, imm64
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (+2 -> offset 17)
    code.extend([0x75, 0x02]);
    // 15..17: xor ecx, ecx
    code.extend([0x31, 0xc9]);
    // 17..22 (.orig): push r14 ; push rsi ; push rdi ; push rbx
    code.extend(DOF_FOCUS_PROLOGUE);
    // 22..27: jmp site + 5
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + DOF_FOCUS_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 27);
    Some(code)
}

#[cfg(windows)]
unsafe fn install_one(
    base: usize,
    size: usize,
    at: usize,
    head: &[u8],
    prologue: &[u8],
    build: impl FnOnce(usize, usize) -> Option<Vec<u8>>,
) -> Patched {
    use crate::constant_ring::{matches, write_code};
    if prologue.len() < 5 || !head.starts_with(prologue) {
        return Patched::Failed("the layout's prologue does not match");
    }
    // SAFETY: caller guarantees the image is mapped and idle.
    match unsafe { matches(base, size, at, head) } {
        Err(why) => return Patched::Failed(why),
        Ok(false) => return Patched::Differs,
        Ok(true) => {}
    }
    let site = base + at;
    let Some(stub_at) = crate::console_insn::near(site) else {
        return Patched::Failed("no room for code near the title's");
    };
    let (Some(code), Some(to_stub)) = (build(stub_at, site), rel(site + 5, stub_at)) else {
        return Patched::Failed("out of reach");
    };
    let mut jump = vec![0x90u8; prologue.len()];
    jump[0] = 0xe9;
    jump[1..5].copy_from_slice(&to_stub);
    // SAFETY: fresh executable stub memory, then overwriting the verified prologue.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub_at as *mut u8, code.len());
        if let Err(why) = write_code(site, &jump) {
            return Patched::Failed(why);
        }
    }
    Patched::Done
}

/// Installs the PostFX live toggle hooks on the image at `base`, with initial
/// states `vignette` and `dof`.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn install(base: usize, size: usize, layout: &Layout, vignette: bool, dof: bool) -> (Patched, Patched) {
    VIGNETTE_ENABLED.store(vignette, Relaxed);
    DOF_ENABLED.store(dof, Relaxed);
    let vig_ptr = (&VIGNETTE_ENABLED as *const AtomicBool) as usize;
    let zero_ptr = (&ZERO_VIGNETTE as *const ZeroVignette) as usize;
    let dof_ptr = (&DOF_ENABLED as *const AtomicBool) as usize;
    // SAFETY: as documented.
    let v = unsafe {
        install_one(base, size, layout.vignette_at, layout.vignette_head, &VIGNETTE_PROLOGUE, |stub, site| {
            vignette_stub(stub, site, vig_ptr, zero_ptr)
        })
    };
    let d_main = unsafe {
        install_one(base, size, layout.dof_at, layout.dof_head, &DOF_PROLOGUE, |stub, site| {
            dof_stub(stub, site, dof_ptr)
        })
    };
    let d_range = unsafe {
        install_one(base, size, layout.dof_range_at, layout.dof_range_head, &DOF_RANGE_PROLOGUE, |stub, site| {
            dof_range_stub(stub, site, dof_ptr)
        })
    };
    let d_focus = unsafe {
        install_one(base, size, layout.dof_focus_at, layout.dof_focus_head, &DOF_FOCUS_PROLOGUE, |stub, site| {
            dof_focus_stub(stub, site, dof_ptr)
        })
    };
    if v == Patched::Done {
        VIGNETTE_HOOKED.store(true, Relaxed);
    }
    let d = if d_main == Patched::Done && d_range == Patched::Done && d_focus == Patched::Done {
        DOF_HOOKED.store(true, Relaxed);
        Patched::Done
    } else if d_main == Patched::Done {
        DOF_HOOKED.store(true, Relaxed);
        tracing::warn!(?d_range, ?d_focus, "postfx: secondary DoF hooks did not all install");
        Patched::Done
    } else {
        d_main
    };
    (v, d)
}

/// Installs the Vignette and Depth of Field hooks on the title image and logs
/// the result.
///
/// # Safety
/// Same as [`install`].
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize, vignette: bool, dof: bool) {
    // SAFETY: caller guarantees the image is mapped and idle.
    let (v, d) = unsafe { install(base, size, &TITLE, vignette, dof) };
    let report = |name: &str, site: usize, on: bool, res: Patched| match res {
        Patched::Done => {
            tracing::info!(
                site = format_args!("{site:#x}"),
                enabled = on,
                "postfx: {name} live toggle hook installed"
            );
        }
        Patched::Differs => {
            tracing::warn!(
                site = format_args!("{site:#x}"),
                "postfx: {name} not patched, bytes differ (another build?)"
            );
        }
        Patched::Failed(why) => {
            tracing::warn!(site = format_args!("{site:#x}"), why, "postfx: {name} not patched");
        }
    };
    report("vignette", TITLE.vignette_at, vignette, v);
    report("depth of field", TITLE.dof_at, dof, d);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_layout_matches_prologues() {
        assert!(TITLE.vignette_head.starts_with(&VIGNETTE_PROLOGUE));
        assert!(TITLE.dof_head.starts_with(&DOF_PROLOGUE));
        assert!(TITLE.dof_range_head.starts_with(&DOF_RANGE_PROLOGUE));
        assert!(TITLE.dof_focus_head.starts_with(&DOF_FOCUS_PROLOGUE));
        // Confirm DoF's call target in DOF_HEAD resolves to +0x6170 (`IsDofActive`).
        let rel_call = i32::from_le_bytes(TITLE.dof_head[22..26].try_into().unwrap());
        assert_eq!((TITLE.dof_at + 26) as i64 + i64::from(rel_call), 0x6170);
        // Confirm ZERO_VIGNETTE is 16-byte aligned for VMOVAPS.
        assert_eq!((&ZERO_VIGNETTE as *const ZeroVignette as usize) % 16, 0);
    }

    #[test]
    fn stubs_encode_expected_targets() {
        let v = vignette_stub(0x1000, 0x2000, 0x1234_5678, 0x2222_3333).unwrap();
        assert_eq!(v.len(), 37);
        assert_eq!(&v[2..10], &0x1234_5678u64.to_le_bytes());
        assert_eq!(&v[17..25], &0x2222_3333u64.to_le_bytes());
        let v_rel = i32::from_le_bytes(v[33..37].try_into().unwrap());
        assert_eq!(0x1000 + 37 + i64::from(v_rel), 0x2007);

        let d = dof_stub(0x3000, 0x4000, 0x8765_4321).unwrap();
        assert_eq!(d.len(), 53);
        assert_eq!(&d[2..10], &0x8765_4321u64.to_le_bytes());
        let d_rel = i32::from_le_bytes(d[49..53].try_into().unwrap());
        assert_eq!(0x3000 + 53 + i64::from(d_rel), 0x4007);

        let r = dof_range_stub(0x5000, 0x6000, 0x1111_2222).unwrap();
        assert_eq!(r.len(), 65);
        assert_eq!(&r[2..10], &0x1111_2222u64.to_le_bytes());
        let r_rel = i32::from_le_bytes(r[61..65].try_into().unwrap());
        assert_eq!(0x5000 + 65 + i64::from(r_rel), 0x6007);

        let f = dof_focus_stub(0x7000, 0x8000, 0x3333_4444).unwrap();
        assert_eq!(f.len(), 27);
        assert_eq!(&f[2..10], &0x3333_4444u64.to_le_bytes());
        let f_rel = i32::from_le_bytes(f[23..27].try_into().unwrap());
        assert_eq!(0x7000 + 27 + i64::from(f_rel), 0x8005);
    }

    /// Executes all four patched hooks live inside an RWX page to confirm both
    /// toggling off and toggling back on work cleanly with zero stack/register corruption.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn patched_postfx_hooks_toggle_live() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // Fake `Vignette::PackParams(out, in)`: copies `[rdx+0x30]` (intensity) to `[rcx]`.
        let mut fake_vig = VIGNETTE_PROLOGUE.to_vec();
        // mov eax, [rdx + 0x30] ; mov [rcx], eax ; add rsp, 0x60 ; pop rbx ; pop rdi ; pop rsi ; ret
        fake_vig.extend([0x8b, 0x42, 0x30, 0x89, 0x01, 0x48, 0x83, 0xc4, 0x60, 0x5b, 0x5f, 0x5e, 0xc3]);

        // Fake `DoF::Update(dof_obj, out_seen)`: writes `[rcx + 0x1b8]` to `[rdx]`.
        let mut fake_dof = DOF_PROLOGUE.to_vec();
        // mov eax, [rcx + 0x1b8] ; mov [rdx], eax ; add rsp, 0x20 ; pop rbx ; pop rdi ; pop rsi ; ret
        fake_dof.extend([0x8b, 0x81, 0xb8, 0x01, 0x00, 0x00, 0x89, 0x02, 0x48, 0x83, 0xc4, 0x20, 0x5b, 0x5f, 0x5e, 0xc3]);

        // Fake `DoF::ComputeFocusRange(in, ctx, out_near, out_far, out_active)`: writes 11, 22, 1.
        let mut fake_range = DOF_RANGE_PROLOGUE.to_vec();
        // mov dword [r8], 11 ; mov dword [r9], 22 ; mov rax, [rsp + 0x28 + 0x28] ; mov byte [rax], 1 ; pops ; ret
        fake_range.extend([
            0x41, 0xc7, 0x00, 11, 0, 0, 0, 0x41, 0xc7, 0x01, 22, 0, 0, 0, 0x48, 0x8b, 0x44, 0x24, 0x50, 0xc6, 0x00,
            0x01, 0x5b, 0x5f, 0x5e, 0x41, 0x5e, 0x41, 0x5f, 0xc3,
        ]);

        // Fake `DoF::PushFocusPlanes(in, out_seen)`: writes 1 to `[rdx]` if `rcx != 0`, else 0.
        let mut fake_focus = DOF_FOCUS_PROLOGUE.to_vec();
        // xor eax, eax ; test rcx, rcx ; setnz al ; mov [rdx], al ; pop rbx ; pop rdi ; pop rsi ; pop r14 ; ret
        fake_focus.extend([0x31, 0xc0, 0x48, 0x85, 0xc9, 0x0f, 0x95, 0xc0, 0x88, 0x02, 0x5b, 0x5f, 0x5e, 0x41, 0x5e, 0xc3]);

        // SAFETY: self-owned RWX test page.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 0x4000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(page, 0);
            let (vig_at, dof_at, range_at, focus_at) = (0x100, 0x200, 0x300, 0x400);
            std::ptr::copy_nonoverlapping(fake_vig.as_ptr(), (page + vig_at) as *mut u8, fake_vig.len());
            std::ptr::copy_nonoverlapping(fake_dof.as_ptr(), (page + dof_at) as *mut u8, fake_dof.len());
            std::ptr::copy_nonoverlapping(fake_range.as_ptr(), (page + range_at) as *mut u8, fake_range.len());
            std::ptr::copy_nonoverlapping(fake_focus.as_ptr(), (page + focus_at) as *mut u8, fake_focus.len());

            let vig_head = std::slice::from_raw_parts((page + vig_at) as *const u8, fake_vig.len());
            let dof_head = std::slice::from_raw_parts((page + dof_at) as *const u8, fake_dof.len());
            let range_head = std::slice::from_raw_parts((page + range_at) as *const u8, fake_range.len());
            let focus_head = std::slice::from_raw_parts((page + focus_at) as *const u8, fake_focus.len());
            let layout = Layout {
                vignette_at: vig_at,
                vignette_head: vig_head,
                dof_at,
                dof_head,
                dof_range_at: range_at,
                dof_range_head: range_head,
                dof_focus_at: focus_at,
                dof_focus_head: focus_head,
            };
            assert_eq!(install(page, 0x4000, &layout, true, true), (Patched::Done, Patched::Done));

            // 1) Vignette live toggle
            let vig_fn: extern "system" fn(*mut u32, *const u8) = std::mem::transmute(page + vig_at);
            let mut in_vig = [0u8; 64];
            in_vig[0x30..0x34].copy_from_slice(&0x3f80_0000u32.to_le_bytes()); // 1.0f
            let mut out_vig = 99u32;
            vig_fn(&mut out_vig, in_vig.as_ptr());
            assert_eq!(out_vig, 0x3f80_0000);
            set_vignette(false);
            vig_fn(&mut out_vig, in_vig.as_ptr());
            assert_eq!(out_vig, 0);
            set_vignette(true);
            vig_fn(&mut out_vig, in_vig.as_ptr());
            assert_eq!(out_vig, 0x3f80_0000);

            // 2) DoF::Update live toggle (including +0x278 prepared flag)
            let dof_fn: extern "system" fn(*mut u8, *mut u32) = std::mem::transmute(page + dof_at);
            let mut dof_obj = [0u8; 0x2a0];
            dof_obj[0xa4..0xa8].copy_from_slice(&2u32.to_le_bytes());
            dof_obj[0x1b8..0x1bc].copy_from_slice(&2u32.to_le_bytes());
            dof_obj[0x278] = 1;
            let mut seen = 99u32;
            dof_fn(dof_obj.as_mut_ptr(), &mut seen);
            assert_eq!((seen, dof_obj[0x278]), (2, 1));
            set_dof(false);
            dof_fn(dof_obj.as_mut_ptr(), &mut seen);
            assert_eq!((seen, dof_obj[0x278]), (0, 0));
            set_dof(true);
            dof_fn(dof_obj.as_mut_ptr(), &mut seen);
            assert_eq!(seen, 2);

            // 3) DoF::ComputeFocusRange live toggle
            let range_fn: extern "system" fn(usize, usize, *mut u32, *mut u32, *mut u8) =
                std::mem::transmute(page + range_at);
            let (mut near, mut far, mut active) = (0u32, 0u32, 0u8);
            range_fn(1, 2, &mut near, &mut far, &mut active);
            assert_eq!((near, far, active), (11, 22, 1));
            set_dof(false);
            range_fn(1, 2, &mut near, &mut far, &mut active);
            assert_eq!((near, far, active), (0, 0, 0));
            set_dof(true);
            range_fn(1, 2, &mut near, &mut far, &mut active);
            assert_eq!((near, far, active), (11, 22, 1));

            // 4) DoF::PushFocusPlanes live toggle
            let focus_fn: extern "system" fn(usize, *mut u8) = std::mem::transmute(page + focus_at);
            let mut pushed = 99u8;
            focus_fn(0x1234, &mut pushed);
            assert_eq!(pushed, 1);
            set_dof(false);
            focus_fn(0x1234, &mut pushed);
            assert_eq!(pushed, 0);
            set_dof(true);
            focus_fn(0x1234, &mut pushed);
            assert_eq!(pushed, 1);

            VirtualFree(page as *mut _, 0, MEM_RELEASE);
        }
    }
}
