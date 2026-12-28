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
//! nothing else.

use std::collections::HashSet;
use std::ffi::{c_void, OsStr};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, TRUE, WPARAM};
use windows::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    VK_ESCAPE, VK_LBUTTON, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetGUIThreadInfo, GetPropW, GetShellWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, PostMessageW, RemovePropW, SendMessageW, SetPropW, SetWindowLongPtrW,
    SetWindowPos, GUITHREADINFO, GWL_EXSTYLE, HWND_NOTOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, WM_CANCELMODE, WM_KEYDOWN, WS_EX_NOACTIVATE,
};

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

/// The Driver may hold a mouse button or modifier keys down until this goes.
/// Noted on the desktop's own window: the one worked in can close meanwhile.
pub(crate) struct Holding(());

impl Holding {
    pub(crate) fn begin() -> Self {
        unsafe {
            let _ = SetPropW(GetShellWindow(), HOLDS, Some(HANDLE(1 as *mut c_void)));
        }
        Self(())
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        unsafe {
            let _ = RemovePropW(GetShellWindow(), HOLDS);
        }
    }
}

/// `cua-driver put-back`: before anything else this executable does, so that a
/// button isn't down any longer than that takes.
pub fn run_if_requested() -> Option<i32> {
    if std::env::args_os().nth(1).as_deref() != Some(OsStr::new(COMMAND)) {
        return None;
    }
    if unsafe { RemovePropW(GetShellWindow(), HOLDS) }.is_ok_and(|held| !held.0.is_null()) {
        let_go();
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
            return Some(1);
        }
    }
    Some(0)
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

fn put_back(window: HWND) {
    let changes = noted(window);
    let was = |change: Change| changes & change as usize != 0;
    unsafe {
        // First: the rest waits for that thread.
        if was(Change::Paused) {
            let thread = GetWindowThreadProcessId(window, None);
            if let Ok(thread) = OpenThread(THREAD_SUSPEND_RESUME, false, thread) {
                ResumeThread(thread);
                let _ = CloseHandle(thread);
            }
        }
        if was(Change::Disabled) {
            let _ = EnableWindow(window, true);
        }
        if was(Change::Topmost) {
            let _ = SetWindowPos(
                window,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        }
        if was(Change::NoActivate) {
            let style = GetWindowLongPtrW(window, GWL_EXSTYLE);
            SetWindowLongPtrW(window, GWL_EXSTYLE, style & !(WS_EX_NOACTIVATE.0 as isize));
        }
        if was(Change::Pressed) {
            // The gesture ends without what letting go would do.
            SendMessageW(window, WM_CANCELMODE, None, None);
        }
        let _ = RemovePropW(window, CHANGES);
    }
}

/// The mouse buttons and modifier keys the Driver can hold, where they're down.
fn let_go() {
    let down = |key: &VIRTUAL_KEY| unsafe { GetAsyncKeyState(key.0 as i32) } < 0;
    let button = |flags: MOUSE_EVENT_FLAGS| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let mut ups: Vec<INPUT> = [
        (VK_LBUTTON, MOUSEEVENTF_LEFTUP),
        (VK_RBUTTON, MOUSEEVENTF_RIGHTUP),
        (VK_MBUTTON, MOUSEEVENTF_MIDDLEUP),
    ]
    .into_iter()
    .filter(|(key, _)| down(key))
    .map(|(_, up)| button(up))
    .collect();
    if !ups.is_empty() {
        cancel_drops();
    }
    ups.extend(
        [VK_LWIN, VK_LMENU, VK_LSHIFT, VK_LCONTROL]
            .into_iter()
            .filter(down)
            .map(|key| crate::input::keyboard::key_input(key, true)),
    );
    if !ups.is_empty() {
        unsafe { SendInput(&ups, std::mem::size_of::<INPUT>() as i32) };
    }
}

/// Something dragged would be dropped wherever the pointer is as the button is
/// let go. Esc keeps it where it was, given to the program that drags it: the
/// key itself would go to the one in front.
fn cancel_drops() {
    let mut threads = HashSet::new();
    for window in windows() {
        let thread = unsafe { GetWindowThreadProcessId(at(window), None) };
        if !threads.insert(thread) {
            continue;
        }
        let Some(drag) = dragging(thread) else {
            continue;
        };
        let _ = unsafe {
            PostMessageW(
                Some(drag),
                WM_KEYDOWN,
                WPARAM(VK_ESCAPE.0 as usize),
                LPARAM(0x0001_0001),
            )
        };
        let end = Instant::now() + Duration::from_millis(300);
        while dragging(thread).is_some() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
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
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_TOPMOST, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };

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
