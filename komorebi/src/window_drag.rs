//! Hold a configurable set of modifier keys and drag with the left mouse button anywhere inside a
//! managed window to move it.
//!
//! A low-level mouse hook swallows the button press and moves the window along with the cursor
//! itself, since a window can only be asked to start its own move loop from its title bar. The
//! start and the end of the drag are reported with the same `MoveResizeStart` and `MoveResizeEnd`
//! events that a native move raises, so tiled windows are swapped or moved across monitors by the
//! existing logic.

use std::sync::OnceLock;
use std::time::Duration;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::POINT;
use windows::Win32::Foundation::RECT;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Input::KeyboardAndMouse::INPUT;
use windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0;
use windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD;
use windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS;
use windows::Win32::UI::Input::KeyboardAndMouse::KEYBDINPUT;
use windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
use windows::Win32::UI::Input::KeyboardAndMouse::SendInput;
use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_LWIN;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_MENU;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RWIN;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;
use windows::Win32::UI::WindowsAndMessaging::CallNextHookEx;
use windows::Win32::UI::WindowsAndMessaging::CreateCursor;
use windows::Win32::UI::WindowsAndMessaging::DispatchMessageW;
use windows::Win32::UI::WindowsAndMessaging::GA_ROOT;
use windows::Win32::UI::WindowsAndMessaging::GetAncestor;
use windows::Win32::UI::WindowsAndMessaging::GetMessageW;
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
use windows::Win32::UI::WindowsAndMessaging::HHOOK;
use windows::Win32::UI::WindowsAndMessaging::MSG;
use windows::Win32::UI::WindowsAndMessaging::MSLLHOOKSTRUCT;
use windows::Win32::UI::WindowsAndMessaging::OCR_CROSS;
use windows::Win32::UI::WindowsAndMessaging::OCR_HAND;
use windows::Win32::UI::WindowsAndMessaging::OCR_IBEAM;
use windows::Win32::UI::WindowsAndMessaging::OCR_NORMAL;
use windows::Win32::UI::WindowsAndMessaging::OCR_SIZEALL;
use windows::Win32::UI::WindowsAndMessaging::OCR_SIZENESW;
use windows::Win32::UI::WindowsAndMessaging::OCR_SIZENS;
use windows::Win32::UI::WindowsAndMessaging::OCR_SIZENWSE;
use windows::Win32::UI::WindowsAndMessaging::OCR_SIZEWE;
use windows::Win32::UI::WindowsAndMessaging::SPI_SETCURSORS;
use windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE;
use windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE;
use windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER;
use windows::Win32::UI::WindowsAndMessaging::SYSTEM_CURSOR_ID;
use windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS;
use windows::Win32::UI::WindowsAndMessaging::SetSystemCursor;
use windows::Win32::UI::WindowsAndMessaging::SetWindowPos;
use windows::Win32::UI::WindowsAndMessaging::SetWindowsHookExW;
use windows::Win32::UI::WindowsAndMessaging::SystemParametersInfoW;
use windows::Win32::UI::WindowsAndMessaging::TranslateMessage;
use windows::Win32::UI::WindowsAndMessaging::WH_MOUSE_LL;
use windows::Win32::UI::WindowsAndMessaging::WM_LBUTTONDOWN;
use windows::Win32::UI::WindowsAndMessaging::WM_LBUTTONUP;
use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
use windows::Win32::UI::WindowsAndMessaging::WindowFromPoint;

use crate::core::DragModifier;
use crate::reaper::HWNDS_CACHE;
use crate::window::Window;
use crate::window_manager_event::WindowManagerEvent;
use crate::windows_api::WindowsApi;
use crate::winevent::WinEvent;
use crate::winevent_listener::event_tx;

const WIN: u8 = 1;
const ALT: u8 = 1 << 1;
const CTRL: u8 = 1 << 2;
const SHIFT: u8 = 1 << 3;

/// `MSLLHOOKSTRUCT.flags` bit set on events that were injected by `SendInput` and friends
const LLMHF_INJECTED: u32 = 0x1;

/// A virtual key code that is not assigned to anything
const VK_UNASSIGNED: u16 = 0xE8;

/// The configured modifiers as a bitmask; zero means the feature is off
static MODIFIERS: AtomicU8 = AtomicU8::new(0);
static HOOK_THREAD: OnceLock<()> = OnceLock::new();

fn mask(modifiers: &[DragModifier]) -> u8 {
    modifiers.iter().fold(0, |mask, modifier| {
        mask | match modifier {
            DragModifier::Win => WIN,
            DragModifier::Alt => ALT,
            DragModifier::Ctrl => CTRL,
            DragModifier::Shift => SHIFT,
        }
    })
}

/// A drag starts only when exactly the configured modifiers are held, so that combinations such as
/// Ctrl+Alt+click are left alone when only Alt is configured.
fn should_start_drag(configured: u8, held: u8) -> bool {
    configured != 0 && configured == held
}

/// Apply the configured modifiers, installing the mouse hook the first time any are set
pub fn set_modifiers(modifiers: &[DragModifier]) {
    let mask = mask(modifiers);
    MODIFIERS.store(mask, Ordering::SeqCst);

    if mask != 0 {
        HOOK_THREAD.get_or_init(|| {
            std::thread::spawn(listen);
        });
    }
}

fn is_down(vk: VIRTUAL_KEY) -> bool {
    let state = unsafe { GetAsyncKeyState(i32::from(vk.0)) };
    state < 0
}

fn held_modifiers() -> u8 {
    let mut held = 0;
    if is_down(VK_LWIN) || is_down(VK_RWIN) {
        held |= WIN;
    }
    if is_down(VK_MENU) {
        held |= ALT;
    }
    if is_down(VK_CONTROL) {
        held |= CTRL;
    }
    if is_down(VK_SHIFT) {
        held |= SHIFT;
    }
    held
}

/// The managed top-level window under the point, if there is one that can be moved
fn managed_window_at(point: POINT) -> Option<isize> {
    let child = unsafe { WindowFromPoint(point) };
    if child.0.is_null() {
        return None;
    }

    let root = unsafe { GetAncestor(child, GA_ROOT) };
    let hwnd = root.0 as isize;
    if root.0.is_null() || WindowsApi::is_zoomed(hwnd) {
        return None;
    }

    HWNDS_CACHE.try_lock()?.contains_key(&hwnd).then_some(hwnd)
}

/// Releasing Win or Alt after a click would otherwise open the Start menu or focus the menu bar,
/// so type an unassigned key to mark the modifier as used
fn cancel_menu_activation() {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(VK_UNASSIGNED),
                dwFlags: flags,
                ..Default::default()
            },
        },
    };

    let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
}

/// Whether a drag is in progress
static DRAGGING: AtomicBool = AtomicBool::new(false);
/// The latest cursor position, with x in the high half and y in the low half
static CURSOR: AtomicU64 = AtomicU64::new(0);

/// How long to wait for a focus change to be seen by the window manager
const FOCUS_SETTLE: Duration = Duration::from_millis(40);

/// How often the dragged window is moved to follow the cursor
const MOVE_INTERVAL: Duration = Duration::from_millis(8);

fn pack(point: POINT) -> u64 {
    (u64::from(point.x as u32) << 32) | u64::from(point.y as u32)
}

fn unpack(packed: u64) -> POINT {
    POINT {
        x: (packed >> 32) as u32 as i32,
        y: packed as u32 as i32,
    }
}

fn send_event(event: WindowManagerEvent) {
    if let Err(error) = event_tx().send(event) {
        tracing::error!("could not report the window drag: {error}");
    }
}

fn move_window(hwnd: isize, x: i32, y: i32) {
    let _ = unsafe {
        SetWindowPos(
            HWND(hwnd as *mut _),
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// A closed hand, 32 by 32 and monochrome: set bits of the AND mask are see-through, and set bits of
/// the XOR mask are white where the AND mask is clear (the rest is black)
const GRAB_AND: [u8; 128] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x80, 0x00, 0x3F, 0xFF, 0x00, 0x00, 0x1F, 0xFF, 0x00, 0x00, 0x1F,
    0xFF, 0x00, 0x00, 0x1F, 0xFF, 0x00, 0x00, 0x1F, 0xFE, 0x00, 0x00, 0x1F, 0xFC, 0x00, 0x00, 0x1F,
    0xFC, 0x00, 0x00, 0x1F, 0xF8, 0x00, 0x00, 0x1F, 0xF8, 0x00, 0x00, 0x1F, 0xF8, 0x00, 0x00, 0x1F,
    0xF8, 0x00, 0x00, 0x1F, 0xFC, 0x00, 0x00, 0x1F, 0xFC, 0x00, 0x00, 0x1F, 0xFE, 0x00, 0x00, 0x1F,
    0xFF, 0x00, 0x00, 0x1F, 0xFF, 0x00, 0x00, 0x3F, 0xFF, 0x00, 0x00, 0x3F, 0xFF, 0x80, 0x00, 0x7F,
    0xFF, 0xE0, 0x00, 0xFF, 0xFF, 0xE0, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
];
const GRAB_XOR: [u8; 128] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3B, 0xBB, 0x80, 0x00, 0x7B, 0xBB, 0xC0,
    0x00, 0x7B, 0xBB, 0xC0, 0x00, 0x7B, 0xBB, 0xC0, 0x00, 0x7B, 0xBB, 0xC0, 0x00, 0xFB, 0xBB, 0xC0,
    0x01, 0xFB, 0xBB, 0xC0, 0x01, 0xFB, 0xBB, 0xC0, 0x03, 0xFF, 0xFF, 0xC0, 0x03, 0xFF, 0xFF, 0xC0,
    0x01, 0xFF, 0xFF, 0xC0, 0x01, 0xFF, 0xFF, 0xC0, 0x00, 0xFF, 0xFF, 0xC0, 0x00, 0x7F, 0xFF, 0xC0,
    0x00, 0x7F, 0xFF, 0x80, 0x00, 0x7F, 0xFF, 0x80, 0x00, 0x3F, 0xFF, 0x00, 0x00, 0x0F, 0xFE, 0x00,
    0x00, 0x0F, 0xFE, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// The cursors an app can show over its window, all of which become the grab hand while dragging
const CURSORS: [SYSTEM_CURSOR_ID; 9] = [
    OCR_NORMAL,
    OCR_IBEAM,
    OCR_CROSS,
    OCR_HAND,
    OCR_SIZEALL,
    OCR_SIZENESW,
    OCR_SIZENS,
    OCR_SIZENWSE,
    OCR_SIZEWE,
];

/// Show a closed hand wherever the cursor goes, whatever cursor the window under it asks for
fn show_grab_cursor() {
    for id in CURSORS {
        // the system takes ownership of the cursor it is given, so each one needs its own
        let grab = unsafe {
            CreateCursor(
                None,
                16,
                16,
                32,
                32,
                GRAB_AND.as_ptr().cast(),
                GRAB_XOR.as_ptr().cast(),
            )
        };

        if let Ok(grab) = grab {
            let _ = unsafe { SetSystemCursor(grab, id) };
        }
    }
}

/// Put the cursors from the user's settings back
fn restore_cursors() {
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
}

/// Move the window along with the cursor until the button is released
///
/// This runs off the hook thread, which only records where the cursor is, so that neither the mouse
/// nor the hook is ever held up by the window being moved or by the window manager.
fn follow_cursor(hwnd: isize, start: POINT) {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect) }.is_err() {
        DRAGGING.store(false, Ordering::SeqCst);
        return;
    }

    // Done off the hook thread, where injecting input is reliable. Releasing Win or Alt after a
    // drag must not open the Start menu or the menu bar, while a tap of the key still does.
    cancel_menu_activation();
    show_grab_cursor();

    let window = Window::from(hwnd);

    // Dragging a window focuses it, and the focus change is given time to reach the window manager
    // so that the drag starts from the monitor and workspace the window is on
    if let Err(error) = window.focus(false) {
        tracing::warn!("could not focus the dragged window: {error}");
    }
    std::thread::sleep(FOCUS_SETTLE);

    send_event(WindowManagerEvent::MoveResizeStart(
        WinEvent::SystemMoveSizeStart,
        window,
    ));

    let mut last = start;
    loop {
        let dragging = DRAGGING.load(Ordering::SeqCst);
        let cursor = unpack(CURSOR.load(Ordering::SeqCst));
        if cursor.x != last.x || cursor.y != last.y || !dragging {
            move_window(
                hwnd,
                rect.left + cursor.x - start.x,
                rect.top + cursor.y - start.y,
            );
            last = cursor;
        }

        if !dragging {
            break;
        }

        std::thread::sleep(MOVE_INTERVAL);
    }

    restore_cursors();

    // The modifier may have been pressed again or released since the drag began
    cancel_menu_activation();

    send_event(WindowManagerEvent::MoveResizeEnd(
        WinEvent::SystemMoveSizeEnd,
        window,
    ));
}

fn begin_drag(hwnd: isize, cursor: POINT) {
    CURSOR.store(pack(cursor), Ordering::SeqCst);
    DRAGGING.store(true, Ordering::SeqCst);
    std::thread::spawn(move || follow_cursor(hwnd, cursor));
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let event = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };

        if event.flags & LLMHF_INJECTED == 0 {
            match wparam.0 as u32 {
                WM_LBUTTONDOWN => {
                    if !DRAGGING.load(Ordering::SeqCst)
                        && should_start_drag(MODIFIERS.load(Ordering::SeqCst), held_modifiers())
                        && let Some(hwnd) = managed_window_at(event.pt)
                    {
                        begin_drag(hwnd, event.pt);
                        // The drag is ours now, so the app under the cursor must not see the click
                        return LRESULT(1);
                    }
                }
                WM_MOUSEMOVE if DRAGGING.load(Ordering::SeqCst) => {
                    CURSOR.store(pack(event.pt), Ordering::SeqCst);
                }
                WM_LBUTTONUP if DRAGGING.load(Ordering::SeqCst) => {
                    CURSOR.store(pack(event.pt), Ordering::SeqCst);
                    DRAGGING.store(false, Ordering::SeqCst);
                    return LRESULT(1);
                }
                _ => {}
            }
        }
    }

    unsafe { CallNextHookEx(None::<HHOOK>, code, wparam, lparam) }
}

#[tracing::instrument]
fn listen() {
    let hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0) };
    if let Err(error) = hook {
        tracing::error!("could not install the window drag mouse hook: {error}");
        return;
    }

    // A low-level hook is only called while its thread pumps messages
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_combines_modifiers() {
        assert_eq!(mask(&[]), 0);
        assert_eq!(mask(&[DragModifier::Win]), WIN);
        assert_eq!(mask(&[DragModifier::Alt, DragModifier::Shift]), ALT | SHIFT);
        assert_eq!(mask(&[DragModifier::Ctrl, DragModifier::Ctrl]), CTRL);
    }

    #[test]
    fn disabled_never_starts_a_drag() {
        assert!(!should_start_drag(0, 0));
        assert!(!should_start_drag(0, WIN | ALT));
    }

    #[test]
    fn only_the_exact_modifiers_start_a_drag() {
        assert!(should_start_drag(ALT, ALT));
        assert!(should_start_drag(WIN | SHIFT, WIN | SHIFT));
        assert!(!should_start_drag(ALT, 0));
        assert!(!should_start_drag(ALT, ALT | CTRL));
        assert!(!should_start_drag(WIN | SHIFT, WIN));
        assert!(!should_start_drag(WIN, ALT));
    }
}
