//! Native Win32 modal prompt for creating or duplicating a save profile from
//! the launcher's Game & Tools tab.

use std::ptr::{null, null_mut};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{EM_SETCUEBANNER, EM_SETLIMITTEXT, EM_SETSEL};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::wide;

const ID_EDIT: i32 = 201;
const ID_COPY: i32 = 202;
const ID_OK: i32 = 203;
const ID_CANCEL: i32 = 204;

const BG_RGB: u32 = 0x1c122a;
const FIELD_RGB: u32 = 0x2a1c3f;
const INK_RGB: u32 = 0xf6f2fa;
const SUB_RGB: u32 = 0xc8bbd9;

fn colour(rgb: u32) -> COLORREF {
    (rgb & 0xff) << 16 | rgb & 0xff00 | rgb >> 16
}

/// Outcome of the profile-name prompt dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PromptResult {
    pub name: String,
    pub copy_current: bool,
}

struct DialogState {
    existing: Vec<String>,
    show_copy: bool,
    result: Option<PromptResult>,
    done: bool,
}

static DIALOG: Mutex<Option<DialogState>> = Mutex::new(None);

fn edit_text(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 256];
    // SAFETY: child EDIT control of our modal dialog.
    let n = unsafe { GetWindowTextW(GetDlgItem(hwnd, ID_EDIT), buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn try_submit(hwnd: HWND) {
    let raw = edit_text(hwnd);
    let check = {
        let guard = DIALOG.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_ref() else { return };
        match victory_hle::profiles::validate_name(&raw) {
            Err(e) => Err(e),
            Ok(clean) => {
                if state.existing.iter().any(|p| p.eq_ignore_ascii_case(&clean)) {
                    Err(format!("A profile named \"{clean}\" already exists."))
                } else {
                    Ok((clean, state.show_copy))
                }
            }
        }
    };
    match check {
        Ok((clean, show_copy)) => {
            // SAFETY: BM_GETCHECK on our own checkbox child control.
            let copy_current = if show_copy {
                unsafe { SendMessageW(GetDlgItem(hwnd, ID_COPY), BM_GETCHECK, 0, 0) == 1 }
            } else {
                false
            };
            if let Some(state) = DIALOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                state.result = Some(PromptResult { name: clean, copy_current });
                state.done = true;
            }
            // SAFETY: closes our modal window cleanly.
            unsafe { DestroyWindow(hwnd) };
        }
        Err(msg) => {
            // SAFETY: NUL-terminated warning message over our modal dialog.
            unsafe {
                MessageBoxW(hwnd, wide(&msg).as_ptr(), wide("Save Profile").as_ptr(), MB_OK | MB_ICONWARNING);
                SetFocus(GetDlgItem(hwnd, ID_EDIT));
            }
        }
    }
}

unsafe extern "system" fn dlg_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            static BG_BRUSH: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            // SAFETY: GDI DC provided by Windows for painting our dialog controls.
            unsafe {
                SetTextColor(w as HDC, colour(if msg == WM_CTLCOLORSTATIC { SUB_RGB } else { INK_RGB }));
                SetBkColor(w as HDC, colour(BG_RGB));
                *BG_BRUSH.get_or_init(|| CreateSolidBrush(colour(BG_RGB)) as usize) as LRESULT
            }
        }
        WM_CTLCOLOREDIT => {
            static EDIT_BRUSH: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            // SAFETY: GDI DC provided by Windows for painting the EDIT control.
            unsafe {
                SetTextColor(w as HDC, colour(INK_RGB));
                SetBkColor(w as HDC, colour(FIELD_RGB));
                *EDIT_BRUSH.get_or_init(|| CreateSolidBrush(colour(FIELD_RGB)) as usize) as LRESULT
            }
        }
        WM_COMMAND => {
            let id = (w & 0xffff) as i32;
            let code = ((w >> 16) & 0xffff) as u32;
            if id == ID_OK && code == BN_CLICKED {
                try_submit(hwnd);
                return 0;
            }
            if id == ID_CANCEL && code == BN_CLICKED {
                if let Some(state) = DIALOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    state.done = true;
                }
                // SAFETY: closes our modal window cleanly.
                unsafe { DestroyWindow(hwnd) };
                return 0;
            }
            0
        }
        WM_CLOSE => {
            if let Some(state) = DIALOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                state.done = true;
            }
            // SAFETY: closes our modal window cleanly.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        _ => {
            // SAFETY: standard default window procedure.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
    }
}

/// Shows a modal Win32 dialog asking for a new profile name.
///
/// When `copy_label` is `Some(text)`, displays a checkbox (initially checked if
/// `copy_default` is true) letting the user clone the current profile's saves.
#[allow(clippy::too_many_arguments)]
pub(super) fn prompt(
    parent: HWND,
    title: &str,
    subtitle: &str,
    initial: &str,
    existing: Vec<String>,
    copy_label: Option<&str>,
    copy_default: bool,
    ok_label: &str,
) -> Option<PromptResult> {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    let class = wide("ReVIctoryProfilePrompt");
    // SAFETY: standard Win32 class registration and modal window message loop.
    unsafe {
        let instance = GetModuleHandleW(null());
        REGISTERED.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(dlg_proc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: CreateSolidBrush(colour(BG_RGB)),
                lpszClassName: class.as_ptr(),
                ..Default::default()
            };
            RegisterClassExW(&wc);
        });

        *DIALOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(DialogState {
            existing,
            show_copy: copy_label.is_some(),
            result: None,
            done: false,
        });

        let w = 420;
        let h = if copy_label.is_some() { 210 } else { 180 };
        let mut pr = RECT::default();
        GetWindowRect(parent, &mut pr);
        let x = pr.left + ((pr.right - pr.left) - w) / 2;
        let y = pr.top + ((pr.bottom - pr.top) - h) / 2;

        EnableWindow(parent, 0);
        let hwnd = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            class.as_ptr(),
            wide(title).as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            w,
            h,
            parent,
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            EnableWindow(parent, 1);
            *DIALOG.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return None;
        }

        let font = CreateFontW(-15, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
        let font_bold = CreateFontW(-14, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());

        let lbl = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide(subtitle).as_ptr(),
            WS_CHILD | WS_VISIBLE,
            20,
            16,
            w - 52,
            34,
            hwnd,
            null_mut(),
            instance,
            null(),
        );
        SendMessageW(lbl, WM_SETFONT, font as usize, 1);

        let edit = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            wide("EDIT").as_ptr(),
            wide(initial).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            20,
            56,
            w - 56,
            28,
            hwnd,
            ID_EDIT as usize as _,
            instance,
            null(),
        );
        SendMessageW(edit, WM_SETFONT, font as usize, 1);
        SendMessageW(edit, EM_SETLIMITTEXT, victory_hle::profiles::MAX_NAME_LEN, 0);
        SendMessageW(edit, EM_SETCUEBANNER, 1, wide("e.g. Testing, Story, Modded").as_ptr() as isize);

        let btn_y = if let Some(label) = copy_label {
            let chk = CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                wide(label).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX as u32,
                20,
                94,
                w - 56,
                24,
                hwnd,
                ID_COPY as usize as _,
                instance,
                null(),
            );
            SendMessageW(chk, WM_SETFONT, font as usize, 1);
            if copy_default {
                SendMessageW(chk, BM_SETCHECK, 1, 0);
            }
            130
        } else {
            100
        };

        let ok_btn = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(ok_label).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            w - 220,
            btn_y,
            92,
            30,
            hwnd,
            ID_OK as usize as _,
            instance,
            null(),
        );
        SendMessageW(ok_btn, WM_SETFONT, font_bold as usize, 1);

        let cancel_btn = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide("Cancel").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            w - 120,
            btn_y,
            84,
            30,
            hwnd,
            ID_CANCEL as usize as _,
            instance,
            null(),
        );
        SendMessageW(cancel_btn, WM_SETFONT, font as usize, 1);

        SetFocus(edit);
        SendMessageW(edit, EM_SETSEL, 0, -1);

        let mut msg = MSG::default();
        while !DIALOG
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(|s| s.done)
        {
            let got = GetMessageW(&mut msg, null_mut(), 0, 0);
            if got <= 0 {
                break;
            }
            if msg.message == WM_KEYDOWN && msg.wParam == usize::from(VK_RETURN) {
                try_submit(hwnd);
                continue;
            }
            if msg.message == WM_KEYDOWN && msg.wParam == usize::from(VK_ESCAPE) {
                if let Some(state) = DIALOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    state.done = true;
                }
                DestroyWindow(hwnd);
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        DeleteObject(font);
        DeleteObject(font_bold);
        EnableWindow(parent, 1);
        SetForegroundWindow(parent);

        DIALOG
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .and_then(|s| s.result)
    }
}
