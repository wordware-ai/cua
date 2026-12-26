// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What GNOME Shell and Cinnamon ask the person themselves: whether an app may
//! do something, or for a password. They draw it inside the compositor, so it
//! is in no window list, and it has the keyboard while it is up. A Return, a
//! Space or a Tab meant for something else would answer it, or move it to the
//! button that says yes.
//!
//! Input goes to whatever has the keyboard when it arrives, so a look at the
//! shell's accessibility tree before such a key isn't enough: a question can
//! come up while the key is on its way. The shell's buttons act when a key is
//! let go, and only if it went down on them, so [`tap`] looks again while the
//! key is down.

use std::collections::HashMap;
use std::sync::{MutexGuard, Once, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Mutex;
use zbus::{names::BusName, zvariant::OwnedObjectPath};

use super::native::{runtime, shared_connection};
use crate::wayland::with_line_feeds;

/// The desktops that draw their own questions, by their process. Sauna looks for
/// the same ones, by the same rule (SHELLS in its src/lib/cua-guard-linux.ts).
const SHELLS: [&str; 2] = ["gnome-shell", "cinnamon"];

/// How long a shell has to answer one look.
const LOOK_BUDGET: Duration = Duration::from_millis(1500);

/// How long a key can take to reach what has the keyboard once the compositor
/// has it: the shell hands keys out when it draws, so a few frames.
const ARRIVES: Duration = Duration::from_millis(50);

/// How long a key may stay down for the looks. Held for longer, it repeats: from
/// 500 ms on in GNOME, unless the person set it shorter.
const HELD: Duration = Duration::from_millis(250);

/// What the looks at one key add to the time a text may take. Most take a few
/// milliseconds.
const LOOK_ALLOWANCE: Duration = Duration::from_millis(100);

/// The most such keys one text may have. Whoever calls the driver stops waiting
/// after 150 s, and each takes about 115 ms.
const MOST_KEYS: usize = 900;

/// Whether this desktop draws its own questions.
pub(crate) fn draws_questions() -> bool {
    session_shell().is_some()
}

/// Errors while the session's shell asks the person something, and when that
/// can't be told. Always fine on a desktop whose questions are windows.
pub(crate) fn refuse_while_asking() -> Result<()> {
    let Some(shell) = session_shell() else {
        return Ok(());
    };
    // One look can fail with nothing up.
    refuse_if(
        shell,
        look(shell, LOOK_BUDGET).or_else(|_| look(shell, LOOK_BUDGET)),
    )
}

fn refuse_if(shell: &str, asking: Result<bool>) -> Result<()> {
    match asking {
        Ok(false) => Ok(()),
        Ok(true) => bail!("{shell} is asking the person something, which only they may answer"),
        Err(error) => {
            bail!("can't tell whether {shell} is asking the person something: {error:#}")
        }
    }
}

/// Tap a key that could answer a question, once [`refuse_while_asking`] found
/// none: `press` it, then `let_go` of it. A question that comes up meanwhile gets
/// nothing: `let_go(true)` makes its button forget the press first.
pub(crate) fn tap(
    press: impl FnOnce() -> Result<()>,
    let_go: impl FnOnce(bool) -> Result<()>,
) -> Result<()> {
    let _down = key_down();
    let look_for = |budget| match session_shell() {
        Some(shell) => refuse_if(shell, look(shell, budget)),
        None => Ok(()),
    };
    tap_and_look(look_for, press, let_go)
}

fn tap_and_look(
    look_for: impl Fn(Duration) -> Result<()>,
    press: impl FnOnce() -> Result<()>,
    let_go: impl FnOnce(bool) -> Result<()>,
) -> Result<()> {
    let pressed = press().and_then(|()| {
        let down = Instant::now();
        loop {
            std::thread::sleep(ARRIVES);
            let asked = Instant::now();
            look_for(HELD.saturating_sub(down.elapsed()))?;
            // A shell this slow to answer may not have handed the key out yet.
            if asked.elapsed() < ARRIVES {
                return Ok(());
            }
        }
    });
    let up = let_go(pressed.is_err());
    pressed
        .and(up)
        .map_err(|error| anyhow!("{error:#}; this key may have gone out"))
}

/// Held while a key is down. The compositor lets a client's keys go when it
/// ends, which a question's button takes for its answer, so a SIGTERM ends the
/// driver between keys.
fn key_down() -> MutexGuard<'static, ()> {
    static ENDS_BETWEEN_KEYS: Once = Once::new();
    ENDS_BETWEEN_KEYS.call_once(|| {
        let _runtime = runtime().enter();
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            runtime().spawn(async move {
                term.recv().await;
                // Not on the runtime's one worker, which the look at a key that is
                // down needs to get its answer.
                tokio::task::spawn_blocking(|| {
                    let _up = hold_keys();
                    // SAFETY: ends the process at once, as the signal would have.
                    unsafe { libc::_exit(128 + libc::SIGTERM) }
                });
            });
        }
    });
    hold_keys()
}

fn hold_keys() -> MutexGuard<'static, ()> {
    static KEY: std::sync::Mutex<()> = std::sync::Mutex::new(());
    KEY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Errors when `text` has more keys to look around than one call has time for.
pub(crate) fn refuse_too_long(text: &str) -> Result<()> {
    let keys = with_line_feeds(text)
        .chars()
        .filter(|&ch| answers(ch))
        .count();
    if keys > MOST_KEYS {
        bail!("{keys} spaces, tabs and line breaks are more than one call can type here, where each is kept from what the desktop asks the person: send at most {MOST_KEYS} at a time, or paste the text");
    }
    Ok(())
}

/// Type `text` in parts: each key in it that could answer a question goes to
/// `tap`, and what is between them to `send`.
pub(crate) fn type_in_parts(
    text: &str,
    mut tap: impl FnMut(&str) -> Result<()>,
    mut send: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let text = with_line_feeds(text);
    let total = text.chars().count();
    let mut done = 0;
    for part in parts(&text) {
        let sent = if part.starts_with(answers) {
            tap(part)
        } else {
            send(part)
        };
        match sent {
            Err(error) if done > 0 => {
                return Err(crate::wayland::stopped_after(done, total, &error))
            }
            sent => sent?,
        }
        done += part.chars().count();
    }
    Ok(())
}

/// The time the looks at `text` may add to the call that types it.
pub(crate) fn looking_budget(text: &str) -> Duration {
    if !draws_questions() {
        return Duration::ZERO;
    }
    let keys = text.chars().filter(|&ch| answers(ch)).count();
    LOOK_BUDGET + (LOOK_ALLOWANCE + ARRIVES).saturating_mul(u32::try_from(keys).unwrap_or(u32::MAX))
}

/// Whether the key for `ch` presses a button, or moves to another one.
fn answers(ch: char) -> bool {
    matches!(ch, '\r' | '\n' | '\t' | ' ')
}

/// `text` with each character that [`answers`] on its own.
fn parts(text: &str) -> impl Iterator<Item = &str> {
    text.split_inclusive(answers)
        .flat_map(|part| {
            let (plain, key) = part.split_at(part.trim_end_matches(answers).len());
            [plain, key]
        })
        .filter(|part| !part.is_empty())
}

/// The shell this session runs, if it is one that draws its own questions. It
/// runs for as long as the session does.
fn session_shell() -> Option<&'static str> {
    static SHELL: OnceLock<Option<&'static str>> = OnceLock::new();
    *SHELL.get_or_init(|| {
        use std::os::unix::fs::MetadataExt;
        let uid = crate::session_bus::current_uid();
        std::fs::read_dir("/proc")
            .ok()?
            .flatten()
            .filter(|entry| entry.metadata().is_ok_and(|meta| meta.uid() == uid))
            .find_map(|entry| shell_of(entry.file_name().to_str()?.parse().ok()?))
    })
}

fn shell_of(pid: u32) -> Option<&'static str> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    SHELLS.into_iter().find(|shell| *shell == comm.trim())
}

/// Whether `shell` shows a dialog or a password box, if it says so within `budget`.
fn look(shell: &'static str, budget: Duration) -> Result<bool> {
    /// Its names on the accessibility bus, until one stops answering.
    static NAMES: Mutex<Vec<String>> = Mutex::const_new(Vec::new());
    runtime().block_on(async {
        tokio::time::timeout(budget, async {
            let bus = shared_connection().await?.connection();
            let mut names = NAMES.lock().await;
            if names.is_empty() {
                *names = names_of(bus, shell).await?;
            }
            for name in names.clone() {
                match shows_dialog(bus, &name).await {
                    Ok(false) => {}
                    Ok(true) => return Ok(true),
                    Err(error) => {
                        names.clear();
                        return Err(error);
                    }
                }
            }
            Ok(false)
        })
        .await
        .map_err(|_| anyhow!("it didn't answer in time"))?
    })
}

async fn names_of(bus: &zbus::Connection, shell: &str) -> Result<Vec<String>> {
    let dbus = zbus::fdo::DBusProxy::new(bus).await?;
    let mut names = Vec::new();
    for name in dbus.list_names().await? {
        let name = name.to_string();
        if !name.starts_with(':') {
            continue;
        }
        let owner = BusName::try_from(name.clone())?;
        // A connection can close while the list is read.
        let Ok(pid) = dbus.get_connection_unix_process_id(owner).await else {
            continue;
        };
        if shell_of(pid) == Some(shell) {
            names.push(name);
        }
    }
    if names.is_empty() {
        bail!("it isn't on the accessibility bus");
    }
    Ok(names)
}

/// `Collection.GetMatches` for the first dialog or password box on the screen,
/// however deep. States and roles go as sets of bits, which the `atspi` crate's
/// `ObjectMatchRule` doesn't do for roles.
async fn shows_dialog(bus: &zbus::Connection, name: &str) -> Result<bool> {
    const ALL: i32 = 1;
    const ANY: i32 = 2;
    const SHOWING: u32 = 25;
    const DIALOG: u32 = 16;
    const PASSWORD_TEXT: u32 = 40;
    const CANONICAL: u32 = 1;
    let rule = (
        vec![1i32 << SHOWING, 0],
        ALL,
        HashMap::<&str, &str>::new(),
        ALL,
        vec![1i32 << DIALOG, 1i32 << (PASSWORD_TEXT - 32), 0, 0],
        ANY,
        Vec::<&str>::new(),
        ALL,
        false,
    );
    let reply = bus
        .call_method(
            Some(name),
            "/org/a11y/atspi/accessible/root",
            Some("org.a11y.atspi.Collection"),
            "GetMatches",
            &(rule, CANONICAL, 1i32, true),
        )
        .await?;
    let found: Vec<(String, OwnedObjectPath)> = reply.body().deserialize()?;
    Ok(!found.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn each_key_that_could_answer_is_a_part() {
        let parts = |text| parts(text).collect::<Vec<_>>();
        assert_eq!(
            parts("to you\n\tand"),
            ["to", " ", "you", "\n", "\t", "and"]
        );
        assert_eq!(parts(" a "), [" ", "a", " "]);
        assert_eq!(parts("hello"), ["hello"]);
        assert!(parts("").is_empty());
    }

    #[test]
    fn a_question_ends_the_typing_and_says_how_far_it_got() {
        let typed = RefCell::new(String::new());
        let send = |part: &str| {
            typed.borrow_mut().push_str(part);
            Ok(())
        };
        let tap = |key: &str| {
            if typed.borrow().contains('\t') {
                bail!("gnome-shell is asking the person something");
            }
            send(key)
        };
        let error = type_in_parts("ab\r\n\tcd e", tap, send)
            .unwrap_err()
            .to_string();
        assert_eq!(*typed.borrow(), "ab\n\tcd");
        assert!(error.contains("after 6 of 8 characters"), "{error}");
        assert!(error.contains("asking the person"), "{error}");
        // Nothing went out: the refusal stands as it is.
        let error = type_in_parts("\tab", |_| bail!("asking"), send).unwrap_err();
        assert_eq!(error.to_string(), "asking");
    }

    /// What goes out for one key when a question comes up at look number
    /// `asks_at`, and a look before that takes `slow`.
    fn tapped(asks_at: usize, slow: Duration) -> (Result<()>, Vec<&'static str>) {
        let looks = Cell::new(0);
        let log = RefCell::new(Vec::new());
        let result = tap_and_look(
            |budget| {
                looks.set(looks.get() + 1);
                if looks.get() == asks_at {
                    bail!("asking");
                }
                std::thread::sleep(slow.min(budget));
                if slow > budget {
                    bail!("no answer in time");
                }
                Ok(())
            },
            || {
                log.borrow_mut().push("down");
                Ok(())
            },
            |forget| {
                log.borrow_mut()
                    .push(if forget { "forget, up" } else { "up" });
                Ok(())
            },
        );
        (result, log.into_inner())
    }

    #[test]
    fn a_question_that_comes_up_with_a_key_down_never_gets_it() {
        let (result, log) = tapped(0, Duration::ZERO);
        assert!(result.is_ok());
        assert_eq!(log, ["down", "up"]);

        let (result, log) = tapped(1, Duration::ZERO);
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "asking; this key may have gone out");
        assert_eq!(log, ["down", "forget, up"]);
    }

    #[test]
    fn a_slow_look_is_made_again_and_never_holds_the_key_for_long() {
        // The shell was busy: the key may have reached a question after it.
        let (result, log) = tapped(2, ARRIVES);
        assert!(result.unwrap_err().to_string().contains("asking"));
        assert_eq!(log, ["down", "forget, up"]);

        let start = Instant::now();
        let (result, log) = tapped(0, Duration::from_secs(5));
        assert!(result.unwrap_err().to_string().contains("in time"));
        assert_eq!(log, ["down", "forget, up"]);
        assert!(start.elapsed() < HELD * 2, "{:?}", start.elapsed());
    }

    /// Holds a key as a look does that waits for the desktop's answer.
    #[test]
    #[ignore = "the test below runs it on its own"]
    fn holds_a_key() {
        let down = key_down();
        eprintln!("down");
        runtime().block_on(async { tokio::time::sleep(Duration::from_millis(500)).await });
        eprintln!("up");
        drop(down);
        std::thread::sleep(Duration::from_secs(20));
    }

    #[test]
    fn a_sigterm_ends_the_driver_once_the_key_is_up() {
        use std::io::{BufRead, BufReader};
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["holds_a_key", "--ignored", "--nocapture"])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = BufReader::new(child.stderr.take().unwrap())
            .lines()
            .map(|line| line.unwrap())
            .filter(|line| line == "down" || line == "up");
        assert_eq!(said.next().as_deref(), Some("down"));
        let sent = Instant::now();
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        assert_eq!(said.next().as_deref(), Some("up"));
        assert_eq!(child.wait().unwrap().code(), Some(128 + libc::SIGTERM));
        assert!(sent.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_text_that_takes_longer_than_a_call_is_refused_whole() {
        assert!(refuse_too_long(&"word ".repeat(MOST_KEYS)).is_ok());
        assert!(refuse_too_long(&"word\r\n".repeat(MOST_KEYS)).is_ok());
        let error = refuse_too_long(&"word ".repeat(MOST_KEYS + 1)).unwrap_err();
        assert!(error.to_string().contains("at most 900"), "{error}");
    }
}
