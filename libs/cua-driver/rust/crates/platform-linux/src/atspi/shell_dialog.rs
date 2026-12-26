// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What GNOME Shell and Cinnamon ask the person themselves: whether an app may
//! do something, or for a password. They draw it inside the compositor, so it
//! is in no window list, and it has the keyboard while it is up. A Return, a
//! Space or a Tab meant for something else would answer it, or move it to the
//! button that says yes.
//!
//! Input goes to whatever has the keyboard, so each such key gets a look at the
//! shell's accessibility tree right before it goes out.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use tokio::sync::Mutex;
use zbus::{names::BusName, zvariant::OwnedObjectPath};

use super::native::{runtime, shared_connection};

/// The desktops that draw their own questions, by their process.
const SHELLS: [&str; 2] = ["gnome-shell", "cinnamon"];

/// How long a shell has to answer one look.
const LOOK_BUDGET: Duration = Duration::from_millis(1500);

/// What one look adds to the time a text may take. Most take a few
/// milliseconds.
const LOOK_ALLOWANCE: Duration = Duration::from_millis(100);

/// Errors while the session's shell asks the person something, and when that
/// can't be told. Always fine on a desktop whose questions are windows.
pub(crate) fn refuse_while_asking() -> Result<()> {
    let Some(shell) = session_shell() else {
        return Ok(());
    };
    // One look can fail with nothing up.
    match look(shell).or_else(|_| look(shell)) {
        Ok(false) => Ok(()),
        Ok(true) => bail!("{shell} is asking the person something, which only they may answer"),
        Err(error) => {
            bail!("can't tell whether {shell} is asking the person something: {error:#}")
        }
    }
}

/// Hand `text` to `send` in parts, each with a look right before the key in it
/// that could answer a question.
pub(crate) fn type_in_parts(text: &str, mut send: impl FnMut(&str) -> Result<()>) -> Result<()> {
    if session_shell().is_none() {
        return send(text);
    }
    send_parts(text, refuse_while_asking, send)
}

fn send_parts(
    text: &str,
    mut look: impl FnMut() -> Result<()>,
    mut send: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let total = text.chars().count();
    let mut done = 0;
    for part in parts(text) {
        let sent = if part.starts_with(answers) {
            look().and_then(|()| send(part))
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
    if session_shell().is_none() {
        return Duration::ZERO;
    }
    LOOK_BUDGET
        + LOOK_ALLOWANCE.saturating_mul(u32::try_from(parts(text).len()).unwrap_or(u32::MAX))
}

/// Whether the key for `ch` presses a button, or moves to another one.
fn answers(ch: char) -> bool {
    matches!(ch, '\r' | '\n' | '\t' | ' ')
}

/// `text` cut before each character that [`answers`], `\r\n` being one Return.
fn parts(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut previous = '\0';
    for (at, ch) in text.char_indices() {
        if at > start && answers(ch) && !(previous == '\r' && ch == '\n') {
            parts.push(&text[start..at]);
            start = at;
        }
        previous = ch;
    }
    parts.push(&text[start..]);
    parts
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

/// Whether `shell` shows a dialog or a password box.
fn look(shell: &'static str) -> Result<bool> {
    /// Its names on the accessibility bus, until one stops answering.
    static NAMES: Mutex<Vec<String>> = Mutex::const_new(Vec::new());
    runtime().block_on(async {
        tokio::time::timeout(LOOK_BUDGET, async {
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
    use std::cell::RefCell;

    #[test]
    fn each_key_that_could_answer_starts_a_part() {
        assert_eq!(parts("to you\n\tand"), ["to", " you", "\n", "\tand"]);
        assert_eq!(parts("a\r\nb\rc"), ["a", "\r\nb", "\rc"]);
        assert_eq!(parts(" a"), [" a"]);
        assert_eq!(parts("hello"), ["hello"]);
        assert_eq!(parts(""), [""]);
    }

    #[test]
    fn a_look_comes_right_before_each_such_key() {
        let log = RefCell::new(Vec::new());
        send_parts(
            "ab\tcd e",
            || {
                log.borrow_mut().push("look".to_owned());
                Ok(())
            },
            |part| {
                log.borrow_mut().push(part.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*log.borrow(), ["ab", "look", "\tcd", "look", " e"]);
    }

    #[test]
    fn a_question_ends_the_typing_and_says_how_far_it_got() {
        let typed = RefCell::new(String::new());
        let asking = |typed: &RefCell<String>| {
            if typed.borrow().contains('\t') {
                bail!("gnome-shell is asking the person something");
            }
            Ok(())
        };
        let error = send_parts(
            "ab\tcd e",
            || asking(&typed),
            |part| {
                typed.borrow_mut().push_str(part);
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(*typed.borrow(), "ab\tcd");
        assert!(error.contains("after 5 of 7 characters"), "{error}");
        assert!(error.contains("asking the person"), "{error}");
        // Nothing went out: the refusal stands as it is.
        let error = send_parts("\tab", || bail!("asking"), |_| Ok(())).unwrap_err();
        assert_eq!(error.to_string(), "asking");
    }
}
