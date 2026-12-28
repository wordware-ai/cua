// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a Driver that was ended in the middle of an action left as it was.
//!
//! While it acts, the Driver holds a mouse button and modifier keys down, and
//! keeps the window it works in from coming to the front, on top of the others,
//! disabled, or its thread paused. Each guard undoes its own change, but not in
//! a process that is terminated: the button stays down, and the window never
//! again comes to the front when it's clicked. So every such change is noted
//! first, on a window, which outlives the Driver. Whoever ended the Driver runs
//! `cua-driver put-back` once it is gone, which undoes what is noted and
//! nothing else. It exits with 1 while something of that is left: run again,
//! it tries again. The notes don't say whose they are, so no other Driver may
//! be at work until then.

use std::cell::Cell;
use std::ffi::{c_void, OsStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, TRUE, WPARAM};
use windows::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetAsyncKeyState, IsWindowEnabled, SendInput, INPUT, INPUT_0, INPUT_MOUSE,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_LBUTTON, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetGUIThreadInfo, GetPropW, GetShellWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, PostMessageW, RemovePropW, SendMessageW, SetPropW, SetWindowLongPtrW,
    SetWindowPos, GUITHREADINFO, GWL_EXSTYLE, HWND_NOTOPMOST, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, WM_CANCELMODE, WM_KEYDOWN, WS_EX_NOACTIVATE,
};

use crate::input::keyboard::{key_input, modifier_vk};

/// The first argument that has this executable put things back.
const COMMAND: &str = "put-back";

const CHANGES: PCWSTR = w!("CuaDriverChanges");
const HOLDS: PCWSTR = w!("CuaDriverHolds");

/// What an action changes about a window for as long as it takes.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Change {
    /// It can't come to the front.
    NoActivate = 1,
    /// It stays on top of the others.
    Topmost = 2,
    /// It takes no input.
    Disabled = 4,
    /// It was told that a mouse button went down in it.
    Pressed = 8,
    /// Its thread doesn't run.
    Paused = 16,
}

fn noted(window: HWND) -> usize {
    unsafe { GetPropW(window, CHANGES) }.0 as usize
}

fn renote(window: HWND, change: impl FnOnce(usize) -> usize) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    match change(noted(window)) {
        0 => {
            let _ = unsafe { RemovePropW(window, CHANGES) };
        }
        now => {
            let _ = unsafe { SetPropW(window, CHANGES, Some(HANDLE(now as *mut c_void))) };
        }
    }
}

/// To be called right before the change is made.
pub(crate) fn note(window: HWND, change: Change) {
    renote(window, |now| now | change as usize);
}

/// The change is undone.
pub(crate) fn undone(window: HWND, change: Change) {
    renote(window, |now| now & !(change as usize));
}

/// The mouse buttons and the modifier keys an action can hold down, each a bit
/// of the note about that.
static BUTTONS: [(usize, VIRTUAL_KEY, MOUSE_EVENT_FLAGS); 3] = [
    (1, VK_LBUTTON, MOUSEEVENTF_LEFTUP),
    (2, VK_RBUTTON, MOUSEEVENTF_RIGHTUP),
    (4, VK_MBUTTON, MOUSEEVENTF_MIDDLEUP),
];
static KEYS: [(usize, VIRTUAL_KEY); 4] = [
    (8, VK_LWIN),
    (16, VK_MENU),
    (32, VK_SHIFT),
    (64, VK_CONTROL),
];

/// The bits of the button that `up` lets go of, and of these modifier keys.
fn bits(up: MOUSE_EVENT_FLAGS, modifiers: &[&str]) -> usize {
    let button = BUTTONS.iter().filter(|(_, _, of)| *of == up);
    let keys = modifiers.iter().filter_map(|name| modifier_vk(name));
    keys.flat_map(|key| KEYS.iter().filter(move |(_, of)| *of == key))
        .map(|(bit, _)| bit)
        .chain(button.map(|(bit, _, _)| bit))
        .fold(0, |all, bit| all | bit)
}

static HOLDING: AtomicBool = AtomicBool::new(false);

/// Whether this Driver holds a button or a key now.
pub(crate) fn holding() -> bool {
    HOLDING.load(Ordering::SeqCst)
}

/// The Driver may hold this button and these keys down until this goes. Noted
/// on the desktop's own window: the one worked in can close meanwhile.
pub(crate) struct Holding(Cell<bool>);

impl Holding {
    pub(crate) fn begin(up: MOUSE_EVENT_FLAGS, modifiers: &[&str]) -> Self {
        HOLDING.store(true, Ordering::SeqCst);
        let held = HANDLE(bits(up, modifiers) as *mut c_void);
        if let Err(error) = unsafe { SetPropW(GetShellWindow(), HOLDS, Some(held)) } {
            tracing::warn!("what is held down can't be noted: {error}");
        }
        Self(Cell::new(true))
    }

    /// Windows didn't take it that something was let go: the note stays.
    pub(crate) fn stays(&self) {
        self.0.set(false);
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        HOLDING.store(false, Ordering::SeqCst);
        if self.0.get() {
            let _ = unsafe { RemovePropW(GetShellWindow(), HOLDS) };
        }
    }
}

/// `cua-driver put-back`: before anything else this executable does, so that a
/// button isn't down any longer than that takes.
pub fn run_if_requested() -> Option<i32> {
    if std::env::args_os().nth(1).as_deref() != Some(OsStr::new(COMMAND)) {
        return None;
    }
    let held = unsafe { GetPropW(GetShellWindow(), HOLDS) }.0 as usize;
    let mut done_all = let_go(held);
    if done_all && held != 0 {
        let _ = unsafe { RemovePropW(GetShellWindow(), HOLDS) };
    }
    // A program that hangs answers nothing, and must not keep the others waiting.
    let (done, finished) = mpsc::channel();
    let changed: Vec<isize> = windows()
        .into_iter()
        .filter(|window| noted(at(*window)) != 0)
        .collect();
    for window in &changed {
        let (window, done) = (*window, done.clone());
        std::thread::spawn(move || {
            put_back(at(window));
            let _ = done.send(());
        });
    }
    let end = Instant::now() + Duration::from_secs(2);
    for _ in &changed {
        let left = end.saturating_duration_since(Instant::now());
        if finished.recv_timeout(left).is_err() {
            break;
        }
    }
    done_all &= changed.iter().all(|window| noted(at(*window)) == 0);
    Some(i32::from(!done_all))
}

fn at(window: isize) -> HWND {
    HWND(window as *mut c_void)
}

/// Every window, those within others too.
fn windows() -> Vec<isize> {
    unsafe extern "system" fn child(window: HWND, found: LPARAM) -> BOOL {
        (*(found.0 as *mut Vec<isize>)).push(window.0 as isize);
        TRUE
    }
    unsafe extern "system" fn top(window: HWND, found: LPARAM) -> BOOL {
        let _ = child(window, found);
        let _ = EnumChildWindows(Some(window), Some(child), found);
        TRUE
    }
    let mut found: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(top), LPARAM(&mut found as *mut Vec<isize> as isize));
    }
    found
}

/// Each note goes as soon as what it says is undone, and stays when that fails.
fn put_back(window: HWND) {
    let changes = noted(window);
    let was = |change: Change| changes & change as usize != 0;
    unsafe {
        // First: the rest waits for that thread.
        if was(Change::Paused) {
            let thread = GetWindowThreadProcessId(window, None);
            if let Ok(thread) = OpenThread(THREAD_SUSPEND_RESUME, false, thread) {
                if ResumeThread(thread) != u32::MAX {
                    undone(window, Change::Paused);
                }
                let _ = CloseHandle(thread);
            }
        }
        if was(Change::Topmost) {
            let moved = SetWindowPos(
                window,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            if moved.is_ok() {
                undone(window, Change::Topmost);
            }
        }
        if was(Change::NoActivate) {
            let style = || GetWindowLongPtrW(window, GWL_EXSTYLE);
            let noactivate = WS_EX_NOACTIVATE.0 as isize;
            SetWindowLongPtrW(window, GWL_EXSTYLE, style() & !noactivate);
            if style() & noactivate == 0 {
                undone(window, Change::NoActivate);
            }
        }
        if was(Change::Disabled) {
            let _ = EnableWindow(window, true);
            if IsWindowEnabled(window).as_bool() {
                undone(window, Change::Disabled);
            }
        }
        if was(Change::Pressed) {
            // The gesture ends without what letting go would do.
            SendMessageW(window, WM_CANCELMODE, None, None);
            undone(window, Change::Pressed);
        }
    }
}

/// Lets go of what's noted and still down. False when some of it stays down:
/// Windows takes no input while it shows a question of its own.
fn let_go(held: usize) -> bool {
    let down = |bit: usize, key: VIRTUAL_KEY| {
        held & bit != 0 && unsafe { GetAsyncKeyState(key.0 as i32) } < 0
    };
    if BUTTONS.iter().any(|(bit, key, _)| down(*bit, *key)) {
        cancel_drop();
    }
    for _ in 0..20 {
        let buttons = BUTTONS.iter().filter(|(bit, key, _)| down(*bit, *key));
        let keys = KEYS.iter().filter(|(bit, key)| down(*bit, *key));
        let ups: Vec<INPUT> = buttons
            .map(|(_, _, up)| button(*up))
            .chain(keys.map(|(_, key)| key_input(*key, true)))
            .collect();
        if ups.is_empty() {
            return true;
        }
        unsafe { SendInput(&ups, std::mem::size_of::<INPUT>() as i32) };
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn button(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// Something dragged would be dropped wherever the pointer is as the button is
/// let go. Esc keeps it where it was, given to the program that drags it: the
/// key itself would go to the one in front. There's one pointer, so one drag.
fn cancel_drop() {
    let find = || {
        windows().into_iter().find_map(|window| {
            let thread = unsafe { GetWindowThreadProcessId(at(window), None) };
            dragging(thread).map(|drag| (thread, drag))
        })
    };
    let wait = |ms: u64, done: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_millis(ms);
        while !done() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // A program that has only just been told of the drag may not have begun it.
    let mut found = None;
    wait(100, &mut || {
        found = find();
        found.is_some()
    });
    let Some((thread, drag)) = found else {
        return;
    };
    let _ = unsafe {
        PostMessageW(
            Some(drag),
            WM_KEYDOWN,
            WPARAM(VK_ESCAPE.0 as usize),
            LPARAM(0x0001_0001),
        )
    };
    wait(300, &mut || dragging(thread).is_none());
}

/// The window OLE holds the mouse with for as long as a thread drags something.
fn dragging(thread: u32) -> Option<HWND> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    let holder = info.hwndCapture;
    (!holder.0.is_null()
        && crate::input::delivery::read_class_name(holder.0 as u64) == "CLIPBRDWNDCLASS")
        .then_some(holder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_TOPMOST, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };

    #[test]
    fn only_what_the_driver_holds_is_noted() {
        assert_eq!(bits(MOUSEEVENTF_LEFTUP, &[]), 1);
        assert_eq!(bits(MOUSEEVENTF_RIGHTUP, &["Ctrl", "shift"]), 2 | 64 | 32);
        assert_eq!(bits(MOUSEEVENTF_MIDDLEUP, &["cmd", "alt", "none"]), 4 | 8 | 16);
        // Nothing noted, nothing to let go of, whoever holds what.
        assert!(let_go(0));
    }

    #[test]
    fn a_window_an_ended_driver_left_changed_is_as_it_was() {
        unsafe {
            let window = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("left as it was"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                200,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let style = || GetWindowLongPtrW(window, GWL_EXSTYLE);
            let before = style();
            // As the guards do, with nobody there to end them.
            std::mem::forget(crate::input::NoActivateGuard::arm(window));
            note(window, Change::Topmost);
            SetWindowPos(
                window,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
            .unwrap();
            std::mem::forget(crate::uia::fg_bypass::DisabledHwndGuard::disable(window));
            assert_ne!(style() & WS_EX_TOPMOST.0 as isize, 0);
            assert!(!IsWindowEnabled(window).as_bool());
            assert!(windows().contains(&(window.0 as isize)));

            put_back(window);

            assert_eq!(style(), before);
            assert!(IsWindowEnabled(window).as_bool());
            assert_eq!(noted(window), 0);

            // Undone by the guard itself, nothing is left to put back.
            drop(crate::input::NoActivateGuard::arm(window));
            assert_eq!(noted(window), 0);
            DestroyWindow(window).unwrap();
        }
    }
}
