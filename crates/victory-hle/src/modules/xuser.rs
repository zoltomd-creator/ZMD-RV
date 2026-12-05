//! XUser: one offline local user, signed in, never a guest, with every
//! privilege. Served as the user provider's objects from `QueryApiImpl`;
//! adding a user completes through `xasync` like any other async call. No
//! input device is associated with the user (there are none, `gameinput`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use super::xasync::{self, AsyncBlock, ProviderData};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, put_string, text, token,
};
use crate::{profiles, runtime};

/// The user provider.
pub const PROVIDER: Guid = Guid {
    data1: 0x01ac_d177,
    data2: 0x91f9,
    data3: 0x4763,
    data4: [0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0],
};

/// Its main interface.
pub const IID: Guid = Guid {
    data1: 0xeb9b_f948,
    data2: 0x18dc,
    data3: 0x4d82,
    data4: [0xbb, 0xcc, 0x40, 0xe0, 0xa8, 0x09, 0xc4, 0xc0],
};

/// The interface titles ask for to read a gamertag.
pub const GAMERTAG_IID: Guid = Guid {
    data1: 0xcef4_fac0,
    data2: 0x7676,
    data3: 0x4a94,
    data4: [0xa1, 0x19, 0x4c, 0x43, 0xf9, 0xeb, 0x5b, 0x74],
};

/// The user's devices and audio endpoints.
pub const DEVICE_PROVIDER: Guid = Guid::new(
    0x7d82_4997,
    0x10dc,
    0x45ab,
    [0x86, 0xb7, 0x27, 0x37, 0x76, 0x7c, 0x0b, 0xf1],
);

/// The device interface as Minecraft (2022) asks for it.
pub const DEVICE_IID: Guid = Guid::new(
    0x0cc6_a956,
    0xe7e1,
    0x4fdf,
    [0x93, 0x41, 0x9d, 0x5d, 0xa6, 0x49, 0xeb, 0xc8],
);

/// The documented "no such user" error.
pub const USER_NOT_FOUND: HRESULT = 0x8924_5104_u32 as i32;

pub const XUID: u64 = 0x0009_0000_0000_0001;
pub const LOCAL_ID: u64 = 1;
const GAMERTAG: &str = "Player";

/// `XUserAddOptions` flags from the Xbox GDK.
const ADD_DEFAULT_USER_SILENTLY: u32 = 1;
const ADD_DEFAULT_USER_ALLOWING_UI: u32 = 4;

/// An offline local user backed by a save profile (`"Default"` or a named
/// custom profile under `<data>/<TitleId>/save-profiles/<name>`). Handles are
/// stable `&'static User` pointers for the process's life, so duplicating and
/// closing are free and `XUserCompare` distinguishes different profiles.
pub struct User {
    name: String,
    gamertag: String,
    xuid: u64,
    local_id: u64,
    saves_dir: PathBuf,
}

type Handle = *const User;

struct Registry {
    users: Vec<&'static User>,
    active: usize,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| {
    let default: &'static User = Box::leak(Box::new(User {
        name: profiles::DEFAULT_NAME.to_owned(),
        gamertag: GAMERTAG.to_owned(),
        xuid: XUID,
        local_id: LOCAL_ID,
        saves_dir: PathBuf::new(),
    }));
    Mutex::new(Registry {
        users: vec![default],
        active: 0,
    })
});

fn leak_user(name: &str, saves_dir: PathBuf, local_id: u64) -> &'static User {
    Box::leak(Box::new(User {
        name: profiles::display_name(name),
        gamertag: profiles::gamertag_for(name),
        xuid: profiles::xuid_for(name),
        local_id,
        saves_dir,
    }))
}

fn ensure_profile_locked(reg: &mut Registry, title_data_dir: &Path, profile_name: &str) -> usize {
    let canonical = profiles::display_name(profile_name);
    let saves_dir = profiles::saves_dir_for(title_data_dir, &canonical);
    if profiles::is_default_name(&canonical) {
        if reg.users[0].saves_dir.as_os_str().is_empty() && !saves_dir.as_os_str().is_empty() {
            // Update slot 0 with the concrete `<title>/saves` path once the title is known.
            let updated: &'static User = Box::leak(Box::new(User {
                name: profiles::DEFAULT_NAME.to_owned(),
                gamertag: GAMERTAG.to_owned(),
                xuid: XUID,
                local_id: LOCAL_ID,
                saves_dir,
            }));
            reg.users[0] = updated;
        }
        return 0;
    }
    if let Some(pos) = reg
        .users
        .iter()
        .position(|u| u.name.eq_ignore_ascii_case(&canonical))
    {
        return pos;
    }
    let next_local_id = (reg.users.len() as u64) + 1;
    let user = leak_user(&canonical, saves_dir, next_local_id);
    reg.users.push(user);
    reg.users.len() - 1
}

/// Configures the active offline user for this run (called by `run.rs` after
/// setting `runtime::Title`). Existing `"Default"` saves remain in `<title>/saves`.
pub fn configure_active(title_data_dir: &Path, profile_name: &str) {
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let _ = ensure_profile_locked(&mut reg, title_data_dir, profiles::DEFAULT_NAME);
    let idx = ensure_profile_locked(&mut reg, title_data_dir, profile_name);
    reg.active = idx;
    let u = reg.users[idx];
    tracing::info!(
        profile = %u.name,
        gamertag = %u.gamertag,
        xuid = format_args!("{:#018x}", u.xuid),
        saves = %u.saves_dir.display(),
        "XUser active save profile configured"
    );
}

/// Returns the saves folder associated with `handle`, or `None` if `handle`
/// has no explicit saves folder configured yet (caller falls back to
/// `runtime::title().saves()`).
pub fn saves_dir_for(handle: *const c_void) -> Option<PathBuf> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let h = handle as Handle;
    let found = if h.is_null() {
        Some(reg.users[reg.active])
    } else {
        reg.users
            .iter()
            .copied()
            .find(|&u| std::ptr::eq(u, h))
            .or_else(|| Some(reg.users[reg.active]))
    };
    found.and_then(|u| (!u.saves_dir.as_os_str().is_empty()).then(|| u.saves_dir.clone()))
}

fn active_user() -> &'static User {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.users[reg.active]
}

fn user_of(handle: Handle) -> &'static User {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    if !handle.is_null()
        && let Some(&u) = reg.users.iter().find(|&&u| std::ptr::eq(u, handle))
    {
        return u;
    }
    reg.users[reg.active]
}

fn user() -> Handle {
    active_user() as Handle
}

fn activate_profile(title_data_dir: &Path, profile_name: &str) -> Handle {
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let idx = ensure_profile_locked(&mut reg, title_data_dir, profile_name);
    reg.active = idx;
    let chosen = reg.users[idx];
    let saves_dir = chosen.saves_dir.clone();
    let name = chosen.name.clone();
    drop(reg);
    let mut cur = runtime::title();
    if !saves_dir.as_os_str().is_empty() {
        cur.saves_dir = saves_dir;
    }
    cur.save_profile = name.clone();
    runtime::set_title(cur);
    profiles::persist_active_to_launcher(&name);
    tracing::info!(
        profile = %chosen.name,
        gamertag = %chosen.gamertag,
        xuid = format_args!("{:#018x}", chosen.xuid),
        "XUser switched active save profile"
    );
    chosen as Handle
}

pub static OBJECT: Object = Object::new("user", &VTABLE);
pub static GAMERTAG_OBJECT: Object = Object::new("user gamertag", &GAMERTAG_VTABLE);
pub static DEVICE_OBJECT: Object = Object::new("user devices", &DEVICE_VTABLE);

pub const INTERFACES: &[Interface] = &[
    (PROVIDER, IID, &OBJECT),
    // The title (2026) asks with the provider's id; its thunks call
    // the same slots with the same arguments (0x108/0x110 change events).
    (PROVIDER, PROVIDER, &OBJECT),
    (PROVIDER, GAMERTAG_IID, &GAMERTAG_OBJECT),
    (DEVICE_PROVIDER, DEVICE_IID, &DEVICE_OBJECT),
];

type This = *const Object;
extern "system" fn duplicate(_: This, handle: Handle, out: *mut Handle) -> HRESULT {
    put(out, user_of(handle) as Handle)
}
extern "system" fn close(_: This, _: Handle) {}
extern "system" fn compare(_: This, a: Handle, b: Handle) -> i32 {
    i32::from(a != b)
}

/// Shared state for an in-flight `XUserAddAsync` call so the background picker
/// thread and `OP_CLEANUP` can never race on freeing the context.
struct AddContext {
    options: u32,
    chosen: AtomicUsize,
    cancelled: AtomicBool,
}

#[cfg(windows)]
fn spawn_picker_pad_poller() {
    use std::time::{Duration, Instant};
    use victory_gpu::overlay::picker::{self, PadNav};
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_UP,
        XINPUT_STATE, XInputGetState,
    };

    std::thread::spawn(move || {
        // Wait briefly for `picker::open` to flip `is_open()` on.
        let started = Instant::now();
        while !picker::is_open() {
            if started.elapsed() > Duration::from_secs(2) {
                return;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        // Brief guard so the Y button press that opened Account Picker (or any
        // held stick/button) cannot trigger immediately on frame 0.
        std::thread::sleep(Duration::from_millis(180));
        let mut prev_up = false;
        let mut prev_down = false;
        let mut prev_a = false;
        let mut prev_b = false;
        while picker::is_open() {
            let (mut up, mut down, mut a, mut b) = (false, false, false, false);
            for slot in 0..4u32 {
                let mut state = XINPUT_STATE::default();
                // SAFETY: plain XInput poll into a zeroed stack struct.
                if unsafe { XInputGetState(slot, &mut state) } == 0 {
                    let btns = state.Gamepad.wButtons;
                    let ly = state.Gamepad.sThumbLY;
                    if (btns & XINPUT_GAMEPAD_DPAD_UP) != 0 || ly > 18_000 {
                        up = true;
                    }
                    if (btns & XINPUT_GAMEPAD_DPAD_DOWN) != 0 || ly < -18_000 {
                        down = true;
                    }
                    if (btns & XINPUT_GAMEPAD_A) != 0 {
                        a = true;
                    }
                    if (btns & XINPUT_GAMEPAD_B) != 0 {
                        b = true;
                    }
                }
            }
            if up && !prev_up {
                picker::push_nav(PadNav::Up);
            }
            if down && !prev_down {
                picker::push_nav(PadNav::Down);
            }
            if a && !prev_a {
                picker::push_nav(PadNav::Confirm);
            }
            if b && !prev_b {
                picker::push_nav(PadNav::Cancel);
            }
            (prev_up, prev_down, prev_a, prev_b) = (up, down, a, b);
            std::thread::sleep(Duration::from_millis(16));
        }
    });
}

#[cfg(not(windows))]
fn spawn_picker_pad_poller() {}

/// The async provider for adding a user: silent/default options return the
/// active profile immediately; interactive Account Picker (`options == 0`,
/// e.g. pressing Y on the title screen) opens the in-game Account Picker overlay.
extern "system" fn add_provider(op: u32, data: *const ProviderData) -> HRESULT {
    const BEGIN: u32 = 0;
    const GET_RESULT: u32 = 2;
    const CANCEL: u32 = 3;
    const CLEANUP: u32 = 4;
    // SAFETY: the async runtime passes valid provider data and our `Arc<AddContext>` raw pointer.
    let data = unsafe { &*data };
    let ctx_ptr = data.context.cast::<AddContext>();
    match op {
        BEGIN => {
            // SAFETY: owned by `XAsyncBegin` until `CLEANUP`.
            let ctx = unsafe { &*ctx_ptr };
            let silent = (ctx.options & (ADD_DEFAULT_USER_SILENTLY | ADD_DEFAULT_USER_ALLOWING_UI)) != 0;
            let title_data = runtime::title().data_dir();
            if silent || !victory_gpu::overlay::is_enabled() || title_data.is_none() {
                ctx.chosen.store(user() as usize, Ordering::Release);
                xasync::XAsyncComplete(data.block, S_OK, size_of::<Handle>());
                return S_OK;
            }
            let title_data = title_data.unwrap();
            let block_addr = data.block as usize;
            // Increment Arc refcount for the worker thread.
            // SAFETY: `ctx_ptr` came from `Arc::into_raw`.
            unsafe { Arc::increment_strong_count(ctx_ptr) };
            let worker_ctx = unsafe { Arc::from_raw(ctx_ptr) };
            std::thread::spawn(move || {
                let active_name = active_user().name.clone();
                let entries: Vec<victory_gpu::overlay::picker::PickerEntry> =
                    profiles::list(&title_data)
                        .into_iter()
                        .map(|p| victory_gpu::overlay::picker::PickerEntry {
                            name: p.name,
                            gamertag: p.gamertag,
                            is_default: p.is_default,
                            size_text: profiles::format_size(p.bytes),
                            files: p.files,
                        })
                        .collect();
                spawn_picker_pad_poller();
                let outcome = victory_gpu::overlay::picker::open(entries, &active_name);
                if worker_ctx.cancelled.load(Ordering::Acquire) {
                    xasync::XAsyncComplete(block_addr as *mut AsyncBlock, xasync::E_ABORT, 0);
                    return;
                }
                match outcome {
                    victory_gpu::overlay::picker::PickerResult::Selected(name) => {
                        let handle = activate_profile(&title_data, &name);
                        worker_ctx.chosen.store(handle as usize, Ordering::Release);
                        xasync::XAsyncComplete(
                            block_addr as *mut AsyncBlock,
                            S_OK,
                            size_of::<Handle>(),
                        );
                    }
                    victory_gpu::overlay::picker::PickerResult::Create { name, copy_from } => {
                        match profiles::create(&title_data, &name, copy_from.as_deref()) {
                            Ok(created) => {
                                let handle = activate_profile(&title_data, &created.name);
                                worker_ctx.chosen.store(handle as usize, Ordering::Release);
                                xasync::XAsyncComplete(
                                    block_addr as *mut AsyncBlock,
                                    S_OK,
                                    size_of::<Handle>(),
                                );
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "XUser account picker failed to create profile");
                                xasync::XAsyncComplete(
                                    block_addr as *mut AsyncBlock,
                                    xasync::E_ABORT,
                                    0,
                                );
                            }
                        }
                    }
                    victory_gpu::overlay::picker::PickerResult::Rename { old_name, new_name } => {
                        match profiles::rename(&title_data, &old_name, &new_name) {
                            Ok(renamed) => {
                                let handle = activate_profile(&title_data, &renamed.name);
                                worker_ctx.chosen.store(handle as usize, Ordering::Release);
                                xasync::XAsyncComplete(
                                    block_addr as *mut AsyncBlock,
                                    S_OK,
                                    size_of::<Handle>(),
                                );
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "XUser account picker failed to rename profile");
                                xasync::XAsyncComplete(
                                    block_addr as *mut AsyncBlock,
                                    xasync::E_ABORT,
                                    0,
                                );
                            }
                        }
                    }
                    victory_gpu::overlay::picker::PickerResult::Cancelled => {
                        xasync::XAsyncComplete(block_addr as *mut AsyncBlock, xasync::E_ABORT, 0);
                    }
                }
            });
        }
        GET_RESULT => {
            // SAFETY: valid until `CLEANUP`.
            let ctx = unsafe { &*ctx_ptr };
            let handle = ctx.chosen.load(Ordering::Acquire) as Handle;
            let handle = if handle.is_null() { user() } else { handle };
            return put(data.buffer.cast::<Handle>(), handle);
        }
        CANCEL => {
            if !ctx_ptr.is_null() {
                // SAFETY: valid until `CLEANUP`.
                unsafe { &*ctx_ptr }.cancelled.store(true, Ordering::Release);
                victory_gpu::overlay::picker::cancel();
            }
        }
        CLEANUP => {
            if !ctx_ptr.is_null() {
                // SAFETY: matches `Arc::into_raw` in `add_async`.
                drop(unsafe { Arc::from_raw(ctx_ptr) });
            }
        }
        _ => {}
    }
    S_OK
}

/// Tells our add calls apart from other async calls on the same block.
static ADD: u8 = 0;

/// Silent options return the active save-profile user immediately; interactive
/// options (`XUserAddOptions::None`, e.g. pressing Y — Account Picker) open the
/// in-game Account Picker overlay so players can switch or create profiles.
extern "system" fn add_async(_: This, options: u32, block: *mut AsyncBlock) -> HRESULT {
    tracing::info!(
        options,
        active = %active_user().name,
        "XUserAddAsync: offline local user / account picker"
    );
    let ctx = Arc::new(AddContext {
        options,
        chosen: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    });
    let raw = Arc::into_raw(ctx) as *mut c_void;
    let hr = xasync::XAsyncBegin(
        block,
        raw,
        (&raw const ADD).cast(),
        std::ptr::null(),
        Some(add_provider),
    );
    if hr < 0 {
        // `XAsyncBegin` rejected the call before taking ownership of `raw`.
        // SAFETY: matches `Arc::into_raw` above.
        drop(unsafe { Arc::from_raw(raw.cast::<AddContext>()) });
    }
    hr
}
extern "system" fn add_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::XAsyncGetResult(
        block,
        (&raw const ADD).cast(),
        size_of::<Handle>(),
        out.cast(),
        std::ptr::null_mut(),
    )
}
extern "system" fn get_local_id(_: This, handle: Handle, out: *mut u64) -> HRESULT {
    put(out, user_of(handle).local_id)
}
extern "system" fn find_by_local_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    match reg.users.iter().copied().find(|u| u.local_id == id) {
        Some(u) => put(out, u as Handle),
        None => USER_NOT_FOUND,
    }
}
extern "system" fn get_id(_: This, handle: Handle, out: *mut u64) -> HRESULT {
    put(out, user_of(handle).xuid)
}
extern "system" fn find_by_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    match reg.users.iter().copied().find(|u| u.xuid == id) {
        Some(u) => put(out, u as Handle),
        None => USER_NOT_FOUND,
    }
}
extern "system" fn get_is_guest(_: This, _: Handle, out: *mut bool) -> HRESULT {
    put(out, false)
}
/// 0: signed in.
extern "system" fn get_state(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 0)
}
/// The user's gamertag as the component asked for (`XUserGamertagComponent`):
/// it has no suffix, so the modern suffix is empty and every other component
/// (classic, modern, unique modern) is the active profile's gamertag (`"Player"`
/// for `"Default"`, or the custom profile name).
extern "system" fn get_gamertag(
    _: This,
    handle: Handle,
    component: u32,
    size: usize,
    buffer: *mut u8,
    used: *mut usize,
) -> HRESULT {
    const MODERN_SUFFIX: u32 = 2;
    let u = user_of(handle);
    let text = match component {
        MODERN_SUFFIX => "",
        _ => u.gamertag.as_str(),
    };
    put_string(text, size, buffer, used)
}
/// Granted; deny reason 0 (none).
extern "system" fn check_privilege(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    has: *mut bool,
    reason: *mut u32,
) -> HRESULT {
    if !reason.is_null() {
        // SAFETY: checked non-null.
        unsafe { reason.write(0) };
    }
    put(has, true)
}

/// 3: adult.
extern "system" fn get_age_group(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 3)
}

static RESOLVE: u8 = 0;
static TOKEN: u8 = 0;

/// Every privilege is granted, so there is nothing to resolve.
extern "system" fn resolve_privilege_async(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    xasync::finished(block, (&raw const RESOLVE).cast(), S_OK)
}
extern "system" fn resolve_privilege_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const RESOLVE).cast(), 0, none, none.cast())
}

/// The documented "failed to get token": tokens come from the service.
pub const FAILED_TO_GET_TOKEN: HRESULT = 0x8924_5111_u32 as i32;

#[allow(clippy::too_many_arguments)]
extern "system" fn token_async(
    _: This,
    _: Handle,
    _options: u32,
    _method: *const c_char,
    url: *const c_char,
    _header_count: usize,
    _headers: *const c_void,
    _body_size: usize,
    _body: *const c_void,
    block: *mut AsyncBlock,
) -> HRESULT {
    tracing::info!(
        url = text(url).unwrap_or_default(),
        "token and signature: offline"
    );
    xasync::finished(block, (&raw const TOKEN).cast(), FAILED_TO_GET_TOKEN)
}
extern "system" fn token_size(_: This, block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    xasync::XAsyncGetResultSize(block, out)
}
extern "system" fn token_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    buffer: *mut c_void,
    _data: *mut *const c_void,
    used: *mut usize,
) -> HRESULT {
    xasync::XAsyncGetResult(block, (&raw const TOKEN).cast(), size, buffer, used)
}

/// The user never changes and no device is ever associated, so these
/// callbacks are never called.
extern "system" fn register(
    _: This,
    _queue: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    put(out, token())
}
extern "system" fn unregister(_: This, _token: u64, _wait: bool) -> bool {
    true
}

/// No input device belongs to a user.
extern "system" fn find_for_device(_: This, _device: *const c_void, _: *mut Handle) -> HRESULT {
    USER_NOT_FOUND
}

// Unset slots (no title seen calls them): maximum users, gamer pictures,
// the UTF-16 token calls, issue resolution.
static VTABLE: Methods<35> = Methods([
    missing::<0> as *const (),             // 0x00 QueryInterface
    add_ref as *const (),                  // 0x08 AddRef
    add_ref as *const (),                  // 0x10 Release: the object is static
    duplicate as *const (),                // 0x18
    close as *const (),                    // 0x20
    compare as *const (),                  // 0x28
    missing::<6> as *const (),             // 0x30 maximum users
    add_async as *const (),                // 0x38
    add_result as *const (),               // 0x40
    get_local_id as *const (),             // 0x48
    find_by_local_id as *const (),         // 0x50
    get_id as *const (),                   // 0x58
    find_by_id as *const (),               // 0x60
    get_is_guest as *const (),             // 0x68
    get_state as *const (),                // 0x70
    get_gamertag as *const (),             // 0x78 older gamertag slot
    missing::<16> as *const (),            // 0x80 gamer picture: begin
    missing::<17> as *const (),            // 0x88 result size
    missing::<18> as *const (),            // 0x90 result
    get_age_group as *const (),            // 0x98
    check_privilege as *const (),          // 0xa0
    resolve_privilege_async as *const (),  // 0xa8 with UI
    resolve_privilege_result as *const (), // 0xb0
    token_async as *const (),              // 0xb8 token and signature
    token_size as *const (),               // 0xc0
    token_result as *const (),             // 0xc8
    missing::<26> as *const (),            // 0xd0 the same, UTF-16: begin
    missing::<27> as *const (),            // 0xd8 result size
    missing::<28> as *const (),            // 0xe0 result
    missing::<29> as *const (),            // 0xe8 resolve issue with UI: begin
    missing::<30> as *const (),            // 0xf0 result
    missing::<31> as *const (),            // 0xf8 the same, UTF-16: begin
    missing::<32> as *const (),            // 0x100 result
    register as *const (),                 // 0x108 change event
    unregister as *const (),               // 0x110
]);

static GAMERTAG_VTABLE: Methods<4> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    get_gamertag as *const (), // 0x18
]);

static DEVICE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    find_for_device as *const (), // 0x18
    register as *const (),        // 0x20 device association changed
    unregister as *const (),      // 0x28
]);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::xasync::E_NOT_SUFFICIENT_BUFFER;
    use crate::modules::xgameruntime::method as slot;

    #[test]
    fn a_gamertag_without_a_suffix_has_an_empty_modern_suffix() {
        type Gamertag =
            extern "system" fn(This, Handle, u32, usize, *mut u8, *mut usize) -> HRESULT;
        let this: This = &OBJECT;
        let user = std::ptr::null();
        // Classic, modern, modern suffix, unique modern; through both slots.
        let expected: [&[u8]; 4] = [b"Player\0", b"Player\0", b"\0", b"Player\0"];
        for (object, at) in [(&GAMERTAG_OBJECT, 0x18), (&OBJECT, 0x78)] {
            let get = slot::<Gamertag>(object, at);
            for (component, expected) in (0..).zip(expected) {
                let (mut name, mut used) = ([0xff_u8; 16], 0);
                let hr = get(this, user, component, 16, name.as_mut_ptr(), &mut used);
                assert_eq!(hr, S_OK);
                assert_eq!(&name[..used], expected, "component {component}");
            }
        }
    }

    #[test]
    fn startup_adds_the_user_and_reads_its_id() {
        type Add = extern "system" fn(This, u32, *mut AsyncBlock) -> HRESULT;
        type AddResult = extern "system" fn(This, *mut AsyncBlock, *mut Handle) -> HRESULT;
        type GetId = extern "system" fn(This, Handle, *mut u64) -> HRESULT;
        type Gamertag =
            extern "system" fn(This, Handle, u32, usize, *mut u8, *mut usize) -> HRESULT;
        let this: This = &OBJECT;
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        assert_eq!(slot::<Add>(&OBJECT, 0x38)(this, 1, &mut block), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut block, true), S_OK);
        let mut handle = std::ptr::null();
        assert_eq!(
            slot::<AddResult>(&OBJECT, 0x40)(this, &mut block, &mut handle),
            S_OK
        );
        assert!(!handle.is_null());
        let mut xuid = 0;
        assert_eq!(slot::<GetId>(&OBJECT, 0x58)(this, handle, &mut xuid), S_OK);
        assert_eq!(xuid, XUID);

        let mut name = [0u8; 16];
        let mut used = 0;
        let get = slot::<Gamertag>(&GAMERTAG_OBJECT, 0x18);
        assert_eq!(get(this, handle, 0, 16, name.as_mut_ptr(), &mut used), S_OK);
        assert_eq!(&name[..used], b"Player\0");
        assert_eq!(
            get(this, handle, 0, 2, name.as_mut_ptr(), &mut used),
            E_NOT_SUFFICIENT_BUFFER
        );

        type Age = extern "system" fn(This, Handle, *mut u32) -> HRESULT;
        let mut age = 0;
        assert_eq!(slot::<Age>(&OBJECT, 0x98)(this, handle, &mut age), S_OK);
        assert_eq!(age, 3, "adult");
        type Token = extern "system" fn(
            This,
            Handle,
            u32,
            *const c_char,
            *const c_char,
            usize,
            *const c_void,
            usize,
            *const c_void,
            *mut AsyncBlock,
        ) -> HRESULT;
        let (null, url) = (std::ptr::null(), c"https://example.invalid/");
        let token = slot::<Token>(&OBJECT, 0xb8);
        assert_eq!(
            token(
                this,
                handle,
                0,
                c"GET".as_ptr(),
                url.as_ptr(),
                0,
                null,
                0,
                null,
                &mut block
            ),
            S_OK
        );
        assert_eq!(
            xasync::XAsyncGetStatus(&mut block, true),
            FAILED_TO_GET_TOKEN
        );
    }
}
