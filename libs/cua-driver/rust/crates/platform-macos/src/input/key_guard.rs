//! Keys for whatever has the keyboard, kept away from what macOS asks the
//! person.
//!
//! A key on the HID queue goes to whatever has the keyboard once it arrives.
//! That can be a question macOS put up a moment ago, and those start on
//! "Allow": one Return grants what is asked. A look before the key goes out
//! can't close that gap.
//!
//! So every key posted here is looked at once more by an event tap, at the point
//! where macOS has already chosen the program that gets it. It is dropped there
//! when that program is one macOS asks the person with.
//!
//! macOS shows a tap no keys while a program has secure input on, as for a
//! password. A key that could answer a question then goes out only while that
//! program is in front.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{mpsc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use core_foundation::{
    base::TCFType,
    dictionary::{CFDictionary, CFDictionaryRef},
    mach_port::{CFMachPort, CFMachPortRef},
    number::CFNumber,
    runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopRunResult},
    string::CFString,
};
use core_graphics::event::{CGEvent, CGEventTapLocation, CGEventType, EventField};

/// The programs macOS asks the person with: for a password, or whether an app
/// may control another, record the screen or read their files.
const ASKING_PROGRAMS: [&str; 5] = [
    "UserNotificationCenter",
    "SecurityAgent",
    "coreautha",
    "AuthorizationPromptService",
    "universalAccessAuthWarn",
];

/// How long macOS has to hand a key on. It takes about a millisecond.
const VERDICT_WAIT: Duration = Duration::from_millis(250);

/// How long the tap stays on after the last key, for one that comes late.
const LINGER: Duration = Duration::from_secs(2);

/// A key of ours carries this in its user data, then whether it could answer a
/// question, then its number.
const MARK: i64 = 0x5A55_0000;
const ANSWERS: i64 = 0x8000;
const NUMBER: i64 = 0x7FFF;

const ANNOTATED_SESSION_TAP: u32 = 2;
const TAIL_APPEND: u32 = 1;
const ACTIVE_TAP: u32 = 0;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

type TapCallback = extern "C" fn(*const c_void, u32, *const c_void, *const c_void) -> *const c_void;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events: u64,
        callback: TapCallback,
        user_info: *const c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: *const c_void, field: u32) -> i64;
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

struct Tap {
    port: CFMachPortRef,
    run_loop: CFRunLoop,
}

// The port lives as long as the tap's thread, and turning a tap on or off is
// allowed from any thread.
unsafe impl Send for Tap {}

struct State {
    tap: Option<Tap>,
    on: bool,
    /// Calls that are posting a key now.
    posting: u32,
    last_used: Option<Instant>,
    next: i64,
    /// Who got each key that went down, by its number: the program it was
    /// dropped for, if it was.
    verdicts: BTreeMap<i64, Option<String>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    tap: None,
    on: false,
    posting: 0,
    last_used: None,
    next: 0,
    verdicts: BTreeMap::new(),
});
static VERDICT: Condvar = Condvar::new();

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Put a key on the HID queue. Errors when macOS was about to give it to a
/// question of its own, and it was dropped. `answers`: whether it could press a
/// button, as a Return can.
pub(super) fn post(event: &CGEvent, answers: bool) -> Result<()> {
    let down = match event.get_type() {
        CGEventType::KeyDown => true,
        CGEventType::KeyUp => false,
        _ => {
            event.post(CGEventTapLocation::HID);
            return Ok(());
        }
    };
    let posting = Posting::begin()?;
    if down && answers {
        refuse_unwatched()?;
    }
    let mark = MARK | if answers { ANSWERS } else { 0 } | posting.number;
    event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, mark);
    event.post(CGEventTapLocation::HID);
    if !down || unsafe { IsSecureEventInputEnabled() } != 0 {
        return Ok(());
    }
    match posting.verdict() {
        Some(Some(program)) => Err(asking(&program)),
        // A key macOS hands on later is still looked at.
        Some(None) | None => Ok(()),
    }
}

fn asking(program: &str) -> anyhow::Error {
    anyhow!("macOS is asking the person something ({program}), which only they may answer, so the key was held back")
}

/// Errors when a key that could answer a question can't be watched, unless the
/// program that keeps it so is the one in front.
fn refuse_unwatched() -> Result<()> {
    if unsafe { IsSecureEventInputEnabled() } == 0 {
        return Ok(());
    }
    let owner = secure_input_owner();
    let name = owner.and_then(program);
    if let Some(name) = name.as_deref().filter(|name| asks(name)) {
        return Err(asking(name));
    }
    if owner.is_some_and(|pid| super::skylight::front_process_matches(pid, 0) == Some(true)) {
        return Ok(());
    }
    bail!(
        "{} has secure input on, as for a password, so nothing can keep this key from a question macOS may ask the person: nothing was sent. Click the button instead",
        name.as_deref().unwrap_or("a program")
    )
}

fn secure_input_owner() -> Option<i32> {
    let session = unsafe { CGSessionCopyCurrentDictionary() };
    if session.is_null() {
        return None;
    }
    let session: CFDictionary = unsafe { TCFType::wrap_under_create_rule(session) };
    let key = CFString::from_static_string("kCGSSessionSecureInputPID");
    let pid = *session.find(key.as_CFTypeRef())?;
    unsafe { CFNumber::wrap_under_get_rule(pid.cast()) }.to_i32()
}

/// A process's program, by the name of its file.
fn program(pid: i32) -> Option<String> {
    let path = crate::apps::path_of_pid(pid)?;
    path.rsplit('/').next().map(str::to_owned)
}

fn asks(program: &str) -> bool {
    ASKING_PROGRAMS.contains(&program)
}

/// The program a key is dropped for, if it is. One that can't be named gets no
/// key that could answer.
fn dropped_for(program: Option<String>, answers: bool) -> Option<String> {
    match program {
        Some(name) => asks(&name).then_some(name),
        None => answers.then(|| "a program that can't be named".to_owned()),
    }
}

/// One key on its way, with the tap on.
struct Posting {
    number: i64,
}

impl Posting {
    fn begin() -> Result<Self> {
        let mut state = state();
        if state.tap.is_none() {
            state.tap = Some(start_tap()?);
        }
        state.posting += 1;
        state.next = (state.next + 1) & NUMBER;
        let number = state.next;
        state.verdicts.remove(&number);
        if !state.on {
            state.on = true;
            if let Some(tap) = &state.tap {
                unsafe { CGEventTapEnable(tap.port, true) };
                tap.run_loop.stop();
            }
        }
        Ok(Self { number })
    }

    /// What became of the key that went down, once macOS has handed it on.
    fn verdict(&self) -> Option<Option<String>> {
        let (mut state, _) = VERDICT
            .wait_timeout_while(state(), VERDICT_WAIT, |state| {
                !state.verdicts.contains_key(&self.number)
            })
            .unwrap_or_else(PoisonError::into_inner);
        state.verdicts.remove(&self.number)
    }
}

impl Drop for Posting {
    fn drop(&mut self) {
        let mut state = state();
        state.posting -= 1;
        state.last_used = Some(Instant::now());
    }
}

/// The tap and its thread, which stays for as long as the driver runs. The tap
/// is only on around the driver's own keys: the person's pass through it too.
fn start_tap() -> Result<Tap> {
    let (started, tap) = mpsc::channel();
    std::thread::Builder::new()
        .name("key-guard".into())
        .spawn(move || {
            let port = unsafe {
                CGEventTapCreate(
                    ANNOTATED_SESSION_TAP,
                    TAIL_APPEND,
                    ACTIVE_TAP,
                    1 << KEY_DOWN | 1 << KEY_UP,
                    on_key,
                    std::ptr::null(),
                )
            };
            if port.is_null() {
                return;
            }
            let port = unsafe { CFMachPort::wrap_under_create_rule(port) };
            let Ok(source) = port.create_runloop_source(0) else {
                return;
            };
            let run_loop = CFRunLoop::get_current();
            run_loop.add_source(&source, unsafe { kCFRunLoopDefaultMode });
            unsafe { CGEventTapEnable(port.as_concrete_TypeRef(), false) };
            let tap = Tap {
                port: port.as_concrete_TypeRef(),
                run_loop,
            };
            if started.send(tap).is_ok() {
                run_tap();
            }
            // Before the port goes.
            let mut state = state();
            state.tap = None;
            state.on = false;
        })?;
    tap.recv().map_err(|_| {
        anyhow!("macOS doesn't let this program watch the keys it sends, which keeps them from what macOS asks the person: nothing was sent")
    })
}

fn run_tap() {
    loop {
        let on = turn_off_when_idle();
        let wait = Duration::from_millis(if on { 200 } else { 60_000 });
        let ended = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, wait, true);
        if ended == CFRunLoopRunResult::Finished {
            return;
        }
    }
}

/// Whether the tap is still on.
fn turn_off_when_idle() -> bool {
    let mut state = state();
    let idle = state.posting == 0 && state.last_used.is_none_or(|at| at.elapsed() > LINGER);
    if state.on && idle {
        state.on = false;
        state.verdicts.clear();
        if let Some(tap) = &state.tap {
            unsafe { CGEventTapEnable(tap.port, false) };
        }
    }
    state.on
}

extern "C" fn on_key(
    _proxy: *const c_void,
    kind: u32,
    event: *const c_void,
    _user_info: *const c_void,
) -> *const c_void {
    if matches!(kind, TAP_DISABLED_BY_TIMEOUT | TAP_DISABLED_BY_USER_INPUT) {
        let state = state();
        if let Some(tap) = state.tap.as_ref().filter(|_| state.on) {
            unsafe { CGEventTapEnable(tap.port, true) };
        }
        return event;
    }
    let mark = unsafe { CGEventGetIntegerValueField(event, EventField::EVENT_SOURCE_USER_DATA) };
    if mark & !(ANSWERS | NUMBER) != MARK {
        return event;
    }
    let pid =
        unsafe { CGEventGetIntegerValueField(event, EventField::EVENT_TARGET_UNIX_PROCESS_ID) };
    let program = i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .and_then(program);
    let dropped = dropped_for(program, mark & ANSWERS != 0);
    let gets_it = dropped.is_none();
    if kind == KEY_DOWN {
        state().verdicts.insert(mark & NUMBER, dropped);
        VERDICT.notify_all();
    }
    if gets_it {
        event
    } else {
        std::ptr::null()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_macos_asks_with_gets_no_key() {
        for answers in [true, false] {
            assert_eq!(
                dropped_for(Some("UserNotificationCenter".into()), answers).as_deref(),
                Some("UserNotificationCenter")
            );
            assert_eq!(dropped_for(Some("TextEdit".into()), answers), None);
        }
    }

    #[test]
    fn one_that_cant_be_named_gets_none_that_could_answer() {
        assert!(dropped_for(None, true).is_some());
        assert_eq!(dropped_for(None, false), None);
    }

    #[test]
    fn a_mark_keeps_its_parts_apart() {
        assert_eq!(MARK & (ANSWERS | NUMBER), 0);
        assert_eq!(ANSWERS & NUMBER, 0);
    }
}
