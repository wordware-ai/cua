// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What GNOME Shell and Cinnamon ask the person themselves: whether an app may
//! do something, for a password, or whether to end an app that is not responding.
//! They draw it inside the compositor, so it is in no window list, and it has the
//! keyboard while it is up. A Return, a Space or a Tab meant for something else
//! would answer it, or move it to the button that says yes; so would a click on it.
//!
//! Input goes to whatever has the keyboard when it arrives, so a look at the
//! shell's accessibility tree before such a key isn't enough: a question can
//! come up while the key is on its way. The shell's buttons act when a key is
//! let go, and only if it went down on them, so [`tap`] looks again while the
//! key is down.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{MutexGuard, Once, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use atspi::proxy::accessible::AccessibleProxy;
use futures_util::future::try_join_all;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Mutex;
use zbus::{names::BusName, proxy::CacheProperties, zvariant::OwnedObjectPath};

use super::native::{runtime, shared_connection};
use crate::wayland::with_line_feeds;

/// The desktops that draw their own questions, by their process. Sauna looks for
/// the same ones (SHELLS in its src/lib/cua-guard-linux.ts), but leaves an app
/// that is not responding to this.
const SHELLS: [&str; 2] = ["gnome-shell", "cinnamon"];

/// How long a shell has to answer one look.
const LOOK_BUDGET: Duration = Duration::from_millis(1500);

/// How long a key can take to reach what has the keyboard once the compositor
/// has it: the shell hands keys out when it draws, so a few frames.
const ARRIVES: Duration = Duration::from_millis(50);

/// How long a key may stay down for the looks. Held for longer, it repeats: from
/// 500 ms on in GNOME, unless the person set it shorter.
const HELD: Duration = Duration::from_millis(400);

/// From here on a key that is still down repeats, in GNOME unless the person set
/// it shorter.
const REPEATS: Duration = Duration::from_millis(500);

/// How far apart two clicks in a row may go down. The desktop takes them for two
/// of their own from 400 ms on in GNOME, unless the person set it shorter.
const IN_A_ROW: Duration = Duration::from_millis(350);

/// After this long the next click is surely one of its own.
const APART: Duration = Duration::from_millis(600);

/// How long clicks in a row are tried for on a desktop that is slow.
pub(crate) const CLICKS_TRIED_FOR: Duration = Duration::from_secs(5);

/// What the looks at one key add to the time a text may take. Most take a few
/// milliseconds, but a shell that draws without a graphics card takes its time.
const LOOK_ALLOWANCE: Duration = Duration::from_millis(350);

/// Whoever calls the driver stops waiting after 150 s. This is before it, so the
/// call says how far it got.
const MOST_LOOKING: Duration = Duration::from_secs(120);

/// The most such keys one text may have: each takes about 125 ms.
const MOST_KEYS: usize = 800;

/// Whether this desktop draws its own questions.
pub(crate) fn draws_questions() -> bool {
    session_shell().is_some()
}

/// Errors while the session's shell asks the person something, and when that
/// can't be told. Always fine on a desktop whose questions are windows.
pub(crate) fn refuse_while_asking() -> Result<()> {
    refuse_when(|shell| {
        let asked = Instant::now();
        // One look can fail with nothing up.
        match look(shell, LOOK_BUDGET, true) {
            Ok(false) if asked.elapsed() < ARRIVES => Ok(false),
            Ok(true) => Ok(true),
            // It was busy, maybe with putting up a question.
            _ => {
                std::thread::sleep(ARRIVES);
                look(shell, LOOK_BUDGET, true)
            }
        }
    })
}

/// [`refuse_while_asking`] while a key or a button is down, or about to be: one
/// look, which takes no longer than `budget`.
fn refuse_within(budget: Duration) -> Result<()> {
    refuse_when(|shell| look(shell, budget, true))
}

/// [`refuse_while_asking`] right before a button goes down, under [`key_down`].
pub(crate) fn refuse_at_the_press() -> Result<()> {
    refuse_within(HELD)
}

fn refuse_when(asks: impl FnOnce(&'static str) -> Result<bool>) -> Result<()> {
    session_shell().map_or(Ok(()), |shell| refuse_if(shell, asks(shell)))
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

/// Give `count` clicks in a row, `gap` apart, with a look right before each: a
/// question can come up between two. A shell that is busy may answer so late that
/// the desktop would take the next one for a click of its own, and a double click
/// for two single ones. Then they are given once more from the first, for as long
/// as `tried_for`.
pub(crate) fn click_in_a_row(
    count: u32,
    gap: Duration,
    tried_for: Duration,
    click: impl FnMut() -> Result<()>,
) -> Result<()> {
    clicks(count, gap, tried_for, quiet_within, click)
}

fn clicks(
    count: u32,
    gap: Duration,
    tried_for: Duration,
    quiet_within: impl Fn(Duration) -> Result<bool>,
    mut click: impl FnMut() -> Result<()>,
) -> Result<()> {
    let until = Instant::now() + tried_for;
    // Nothing is in a row yet, but with one try only, a modifier is held.
    let first = if tried_for.is_zero() {
        HELD
    } else {
        LOOK_BUDGET
    };
    let mut given = 0;
    let mut click = || click().inspect(|()| given += 1);
    let done = loop {
        match one_row(count, gap, first, &quiet_within, &mut click) {
            Ok(true) => return Ok(()),
            Ok(false) if Instant::now() + APART < until => pause_until_ending(APART),
            Ok(false) => break anyhow!("the desktop is too slow to click on: it didn't say in time whether it asks the person something"),
            Err(error) => break error,
        }
    };
    if given == 0 {
        return Err(done);
    }
    bail!("{done:#}; clicks that went out before that, each maybe on its own: {given}")
}

/// Give the clicks once, or as many as go near enough to each other. The look
/// before the first may take as long as `first`.
fn one_row(
    count: u32,
    gap: Duration,
    first: Duration,
    quiet_within: impl Fn(Duration) -> Result<bool>,
    mut click: impl FnMut() -> Result<()>,
) -> Result<bool> {
    let mut last: Option<Instant> = None;
    for _ in 0..count {
        if last.is_some() {
            crate::interaction::pause(gap);
        }
        let left = last.map_or(first, |last| IN_A_ROW.saturating_sub(last.elapsed()));
        let quiet = quiet_within(left)?;
        // A SIGTERM can come during the look.
        if ending() {
            bail!("the driver was stopped between two clicks");
        }
        if !quiet || last.is_some_and(|last| last.elapsed() > IN_A_ROW) {
            return Ok(false);
        }
        let down = Instant::now();
        click()?;
        // The desktop can be slow to take it too. Given again now, two double
        // clicks could go out.
        if last.is_some_and(|last| last.elapsed() > IN_A_ROW + ARRIVES) {
            bail!("the desktop was slow to take these clicks, maybe as clicks of their own");
        }
        last = Some(down);
    }
    Ok(true)
}

/// [`refuse_while_asking`], or false when the shell didn't answer in `budget`.
fn quiet_within(budget: Duration) -> Result<bool> {
    let Some(shell) = session_shell() else {
        return Ok(true);
    };
    quiet_by(shell, budget, |left| look(shell, left, true))
}

fn quiet_by(
    shell: &str,
    budget: Duration,
    look: impl Fn(Duration) -> Result<bool>,
) -> Result<bool> {
    let end = Instant::now() + budget;
    let mut again = false;
    loop {
        let asked = Instant::now();
        let asking = look(end.saturating_duration_since(asked));
        if asking.as_ref().is_err_and(|error| error.is::<NoAnswer>()) {
            return Ok(false);
        }
        // One look can fail with nothing up, and after a slow one the shell was
        // busy, maybe with putting up a question.
        let sure = asking
            .as_ref()
            .is_ok_and(|&up| up || asked.elapsed() < ARRIVES);
        if sure || again {
            return refuse_if(shell, asking).map(|()| true);
        }
        again = true;
        std::thread::sleep(ARRIVES);
    }
}

/// Errors when a key that went down at `down`, and up again since, may have
/// repeated: a shell that stands still lets go of it late. And when a question
/// came up meanwhile, which would get what follows.
#[cfg(feature = "portal-input")]
pub(crate) fn refuse_if_repeated(down: Instant) -> Result<()> {
    let Some(shell) = session_shell() else {
        return Ok(());
    };
    repeated_by(shell, down, || look(shell, LOOK_BUDGET, false))
}

#[cfg(feature = "portal-input")]
fn repeated_by(shell: &str, down: Instant, look: impl Fn() -> Result<bool>) -> Result<()> {
    let asked = Instant::now();
    let mut asking = look();
    // A busy one may answer before it lets go of the key, but not twice. And one
    // look can fail with nothing up.
    let sure = matches!(asking, Ok(up) if up || asked.elapsed() < ARRIVES);
    if !sure {
        asking = look();
    }
    if down.elapsed() >= REPEATS {
        bail!(
            "{shell} stood still while this key was down, so it may have gone out more than once"
        );
    }
    refuse_if(shell, asking).map_err(|error| anyhow!("{error:#}; this key has gone out"))
}

/// Tap a key that could answer a question, once [`refuse_while_asking`] found
/// none: `press` it, then `let_go` of it. A question that comes up meanwhile gets
/// nothing: `let_go(true)` makes its button forget the press first. `_down` is
/// the caller's, who holds it until all this call pressed is up.
pub(crate) fn tap(
    _down: &KeyDown,
    press: impl FnOnce() -> Result<()>,
    let_go: impl FnOnce(bool) -> Result<()>,
) -> Result<()> {
    tap_and_look(refuse_within, press, let_go)
}

fn tap_and_look(
    look_for: impl Fn(Duration) -> Result<()>,
    press: impl FnOnce() -> Result<()>,
    let_go: impl FnOnce(bool) -> Result<()>,
) -> Result<()> {
    let since = Instant::now();
    let pressed = press().and_then(|()| {
        let down = Instant::now();
        let mut answered = false;
        loop {
            std::thread::sleep(ARRIVES);
            let asked = Instant::now();
            look_for(HELD.saturating_sub(down.elapsed()))?;
            // A shell this slow to answer may not have handed the key out yet. It
            // does so next, before it's asked again.
            if answered || asked.elapsed() < ARRIVES {
                return Ok(());
            }
            answered = true;
        }
    });
    let up = let_go(pressed.is_err());
    // A shell that stands still lets go of it late.
    let times = if since.elapsed() < REPEATS {
        ""
    } else {
        ", even more than once"
    };
    pressed
        .and(up)
        .map_err(|error| anyhow!("{error:#}; this key may have gone out{times}"))
}

/// Whether a SIGTERM came: what is down goes up, and nothing else goes down.
static ENDING: AtomicBool = AtomicBool::new(false);

pub(crate) fn ending() -> bool {
    ENDING.load(Ordering::Relaxed)
}

/// Wait for `time`, or until a SIGTERM came.
pub(crate) fn pause_until_ending(time: Duration) {
    let end = crate::interaction::operation_deadline(time);
    while !ending() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(ARRIVES));
    }
}

pub(crate) type KeyDown = MutexGuard<'static, ()>;

/// Held while a key or a mouse button is down, so a SIGTERM ends the driver
/// between two. A Wayland compositor lets a client's keys go when it ends, which
/// a question's button takes for its answer. Xorg doesn't: a key would stay down
/// and repeat, into whatever has the keyboard, until the next one is pressed.
pub(crate) fn key_down() -> KeyDown {
    static ENDS_BETWEEN_KEYS: Once = Once::new();
    ENDS_BETWEEN_KEYS.call_once(|| {
        let _runtime = runtime().enter();
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            runtime().spawn(async move {
                term.recv().await;
                ENDING.store(true, Ordering::Relaxed);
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
    while ending() {
        std::thread::sleep(ARRIVES);
    }
    hold_keys()
}

fn hold_keys() -> KeyDown {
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
    let looks = (LOOK_ALLOWANCE + ARRIVES).saturating_mul(u32::try_from(keys).unwrap_or(u32::MAX));
    (LOOK_BUDGET + looks).min(MOST_LOOKING)
}

/// The name of the key for a part of `text` that could answer a question.
pub(crate) fn name_of(key: &str) -> &'static str {
    match key {
        " " => "space",
        "\t" => "tab",
        _ => "return",
    }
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

/// The shell was too busy to say.
#[derive(Debug)]
struct NoAnswer;

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("it didn't answer in time")
    }
}

impl std::error::Error for NoAnswer {}

/// Whether `shell` asks the person something, if it says so within `budget`.
/// Unless `on_apps_too`, only in a dialog of its own, which takes it one answer.
fn look(shell: &'static str, budget: Duration, on_apps_too: bool) -> Result<bool> {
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
                let asks = if on_apps_too {
                    asks(bus, &name).await
                } else {
                    shows_a_dialog(bus, &name).await
                };
                match asks {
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
        .map_err(|_| NoAnswer)?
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

/// An accessible: its connection's name on the bus, and its path there.
type Node = (String, String);

/// Whether a shell shows a dialog or a password box, or asks whether to end an
/// app that is not responding.
async fn asks(bus: &zbus::Connection, name: &str) -> Result<bool> {
    const BUTTON: u32 = 43;
    let (dialog, buttons) =
        futures_util::try_join!(shows_a_dialog(bus, name), showing(bus, name, &[BUTTON], 0),)?;
    if dialog {
        return Ok(true);
    }
    let on_apps = try_join_all(buttons.iter().map(|button| async move {
        match is_on_an_app(bus, button).await {
            Err(error) if is_gone(&error) => Ok(false),
            said => said,
        }
    }))
    .await?;
    Ok(on_apps.contains(&true))
}

async fn shows_a_dialog(bus: &zbus::Connection, name: &str) -> Result<bool> {
    const DIALOG: u32 = 16;
    const PASSWORD_TEXT: u32 = 40;
    let found = showing(bus, name, &[DIALOG, PASSWORD_TEXT], 1).await?;
    Ok(!found.is_empty())
}

/// `Collection.GetMatches` for what is on the screen in one of `roles`, however
/// deep: the first `most`, or all for 0. States and roles go as sets of bits,
/// which the `atspi` crate's `ObjectMatchRule` doesn't do for roles.
async fn showing(
    bus: &zbus::Connection,
    name: &str,
    roles: &[u32],
    most: i32,
) -> Result<Vec<Node>> {
    const ALL: i32 = 1;
    const ANY: i32 = 2;
    const SHOWING: u32 = 25;
    const CANONICAL: u32 = 1;
    let mut any_of = vec![0i32; 4];
    for role in roles {
        any_of[(role / 32) as usize] |= 1 << (role % 32);
    }
    let rule = (
        vec![1i32 << SHOWING, 0],
        ALL,
        HashMap::<&str, &str>::new(),
        ALL,
        any_of,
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
            &(rule, CANONICAL, most, true),
        )
        .await?;
    let found: Vec<(String, OwnedObjectPath)> = reply.body().deserialize()?;
    Ok(found
        .into_iter()
        .map(|(name, path)| (name, path.to_string()))
        .collect())
}

/// Whether `button` is one of the two under "… Is Not Responding", which end the
/// app or wait for it. The shell draws those on the app's own window, says nowhere
/// that they are a dialog, and has their words in the person's language. What tells
/// them from its other buttons is how its dialog.js lays a dialog out: a box of
/// two, what it says, which begins with a label, and a row of buttons.
async fn is_on_an_app(bus: &zbus::Connection, button: &Node) -> zbus::Result<bool> {
    let Some(row) = node(&accessible(bus, button).await?.parent().await?) else {
        return Ok(false);
    };
    let row = accessible(bus, &row).await?;
    if row.get_index_in_parent().await? != 1 {
        return Ok(false);
    }
    let Some(dialog) = node(&row.parent().await?) else {
        return Ok(false);
    };
    let mut at = accessible(bus, &dialog).await?;
    if at.child_count().await? != 2 {
        return Ok(false);
    }
    // What it says, in it the message, and in that the title.
    for _ in 0..3 {
        let Some(first) = node(&at.get_child_at_index(0).await?) else {
            return Ok(false);
        };
        at = accessible(bus, &first).await?;
    }
    Ok(at.get_role().await? == atspi::Role::Label)
}

/// None for none: a parent or child that isn't there has no name.
fn node(found: &atspi::ObjectRefOwned) -> Option<Node> {
    Some((
        found.name_as_str()?.to_owned(),
        found.path_as_str().to_owned(),
    ))
}

async fn accessible<'a>(
    bus: &'a zbus::Connection,
    (name, path): &Node,
) -> zbus::Result<AccessibleProxy<'a>> {
    AccessibleProxy::builder(bus)
        .cache_properties(CacheProperties::No)
        .destination(name.clone())?
        .path(path.clone())?
        .build()
        .await
}

/// Whether what was asked about has left the screen meanwhile.
fn is_gone(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::MethodError(name, ..) => {
            name.as_str() == "org.freedesktop.DBus.Error.UnknownObject"
        }
        zbus::Error::FDO(error) => matches!(**error, zbus::fdo::Error::UnknownObject(_)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;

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

        // One that's always this slow is fine too.
        let (result, log) = tapped(0, ARRIVES * 2);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(log, ["down", "up"]);

        let start = Instant::now();
        let (result, log) = tapped(0, Duration::from_secs(5));
        assert!(result.unwrap_err().to_string().contains("in time"));
        assert_eq!(log, ["down", "forget, up"]);
        assert!(start.elapsed() < HELD * 2, "{:?}", start.elapsed());
    }

    /// What happens for `count` clicks when the looks before them say `answers`,
    /// and that nothing is up after that: each look a `?`, and each click an `x`.
    fn clicked(
        count: u32,
        tried_for: Duration,
        answers: &[Result<bool, &'static str>],
    ) -> (Result<(), String>, String) {
        let looks = Cell::new(0);
        let log = RefCell::new(String::new());
        let result = clicks(
            count,
            Duration::from_millis(5),
            tried_for,
            |_| {
                log.borrow_mut().push('?');
                let answer = answers.get(looks.replace(looks.get() + 1));
                answer.copied().unwrap_or(Ok(true)).map_err(|e| anyhow!(e))
            },
            || {
                log.borrow_mut().push('x');
                Ok(())
            },
        );
        (result.map_err(|error| error.to_string()), log.into_inner())
    }

    #[test]
    fn clicks_that_would_come_too_far_apart_are_given_from_the_first_again() {
        let (result, log) = clicked(2, CLICKS_TRIED_FOR, &[]);
        assert_eq!((result, log.as_str()), (Ok(()), "?x?x"));

        let start = Instant::now();
        let late = [Ok(true), Ok(true), Ok(false)];
        let (result, log) = clicked(3, CLICKS_TRIED_FOR, &late);
        assert_eq!((result, log.as_str()), (Ok(()), "?x?x??x?x?x"));
        assert!(start.elapsed() >= APART);

        // With a modifier held it isn't tried again.
        let (result, log) = clicked(2, Duration::ZERO, &[Ok(true), Ok(false)]);
        let error = result.unwrap_err();
        assert!(error.contains("too slow"), "{error}");
        assert!(error.ends_with("on its own: 1"), "{error}");
        assert_eq!(log, "?x?");
        let (result, log) = clicked(1, Duration::ZERO, &[Ok(false)]);
        assert!(result.unwrap_err().ends_with("asks the person something"));
        assert_eq!(log, "?");
    }

    #[test]
    fn a_shell_that_was_busy_is_asked_once_more_before_a_click() {
        // What the looks say one after another, the first after `slow`.
        let quiet = |slow: Duration, answers: &[Result<bool, bool>]| {
            let looks = Cell::new(0);
            let quiet = quiet_by("gnome-shell", HELD, |_| {
                let look = looks.replace(looks.get() + 1);
                if look == 0 {
                    std::thread::sleep(slow);
                }
                answers[look].map_err(|busy| {
                    if busy {
                        anyhow::Error::new(NoAnswer)
                    } else {
                        anyhow!("odd")
                    }
                })
            });
            (quiet.map_err(|error| error.to_string()), looks.get())
        };
        let nothing = Duration::ZERO;
        assert_eq!(quiet(nothing, &[Ok(false)]), (Ok(true), 1));
        assert_eq!(quiet(ARRIVES, &[Ok(false), Ok(false)]), (Ok(true), 2));
        assert_eq!(quiet(ARRIVES, &[Ok(false), Err(true)]), (Ok(false), 2));
        assert_eq!(quiet(nothing, &[Err(false), Ok(false)]), (Ok(true), 2));
        let (asking, looks) = quiet(ARRIVES, &[Ok(false), Ok(true)]);
        assert!(asking.unwrap_err().contains("asking the person"));
        assert_eq!(looks, 2);
    }

    #[test]
    fn a_key_let_go_of_late_may_have_gone_out_more_than_once() {
        let late = |_| {
            std::thread::sleep(REPEATS);
            Ok(())
        };
        let error = tap_and_look(|_| Err(anyhow!("asking")), || Ok(()), late).unwrap_err();
        let error = error.to_string();
        assert!(error.ends_with("gone out, even more than once"), "{error}");
    }

    #[test]
    fn only_with_a_modifier_held_is_the_first_look_a_short_one() {
        let first_look = |tried_for| {
            let budget = Cell::new(Duration::ZERO);
            let looked = |left| {
                budget.set(left);
                Err(anyhow!("asking"))
            };
            clicks(2, Duration::ZERO, tried_for, looked, || Ok(())).unwrap_err();
            budget.get()
        };
        assert_eq!(first_look(CLICKS_TRIED_FOR), LOOK_BUDGET);
        assert_eq!(first_look(Duration::ZERO), HELD);
    }

    #[cfg(feature = "portal-input")]
    #[test]
    fn a_question_seen_after_a_key_is_not_forgotten() {
        // Whether typing goes on after what the looks say, the first after `slow`,
        // and how many there were.
        let after = |slow: Duration, answers: &[Option<bool>]| {
            let looks = Cell::new(0);
            let result = repeated_by("gnome-shell", Instant::now(), || {
                let look = looks.replace(looks.get() + 1);
                if look == 0 {
                    std::thread::sleep(slow);
                }
                answers[look].ok_or_else(|| anyhow!("odd"))
            });
            (result.is_ok(), looks.get())
        };
        let nothing = Duration::ZERO;
        assert_eq!(after(nothing, &[Some(false)]), (true, 1));
        assert_eq!(after(ARRIVES, &[Some(false), Some(false)]), (true, 2));
        assert_eq!(after(ARRIVES, &[Some(true)]), (false, 1));
        assert_eq!(after(ARRIVES, &[Some(false), Some(true)]), (false, 2));
        assert_eq!(after(nothing, &[None, Some(false)]), (true, 2));
        assert_eq!(after(nothing, &[None, None]), (false, 2));
        assert_eq!(after(REPEATS, &[Some(false), Some(false)]), (false, 2));
    }

    #[test]
    fn a_question_between_two_clicks_gets_none() {
        let (result, log) = clicked(2, CLICKS_TRIED_FOR, &[Ok(true), Err("asking")]);
        assert!(result
            .unwrap_err()
            .starts_with("asking; clicks that went out"));
        assert_eq!(log, "?x?");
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
        assert!(error.to_string().contains("at most 800"), "{error}");
    }

    /// One accessible of a fake shell: its role, and the others by their number.
    struct Fake {
        role: u32,
        parent: Option<usize>,
        index: i32,
        children: Vec<usize>,
        bus: Arc<OnceLock<String>>,
    }

    impl Fake {
        fn at(&self, number: Option<usize>) -> (String, OwnedObjectPath) {
            let (name, path) = match number {
                Some(n) => (self.bus.get().unwrap().clone(), fake_path(n)),
                None => (String::new(), "/org/a11y/atspi/null".to_owned()),
            };
            (name, path.try_into().unwrap())
        }
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Fake {
        #[zbus(property)]
        fn parent(&self) -> (String, OwnedObjectPath) {
            self.at(self.parent)
        }
        #[zbus(property)]
        fn child_count(&self) -> i32 {
            self.children.len() as i32
        }
        fn get_child_at_index(&self, index: i32) -> (String, OwnedObjectPath) {
            self.at(self.children.get(index as usize).copied())
        }
        fn get_index_in_parent(&self) -> i32 {
            self.index
        }
        fn get_role(&self) -> u32 {
            self.role
        }
    }

    /// The fake shell's root, which finds its accessibles by role.
    struct Found(Vec<u32>, Arc<OnceLock<String>>);

    type Rule = (
        Vec<i32>,
        i32,
        HashMap<String, String>,
        i32,
        Vec<i32>,
        i32,
        Vec<String>,
        i32,
        bool,
    );

    #[zbus::interface(name = "org.a11y.atspi.Collection")]
    impl Found {
        fn get_matches(
            &self,
            rule: Rule,
            _sort: u32,
            most: i32,
            _traverse: bool,
        ) -> Vec<(String, OwnedObjectPath)> {
            let most = if most == 0 { usize::MAX } else { most as usize };
            let wanted = |role: u32| rule.4[(role / 32) as usize] & (1 << (role % 32)) != 0;
            self.0
                .iter()
                .enumerate()
                .filter(|(_, &role)| wanted(role))
                .map(|(n, _)| {
                    (
                        self.1.get().unwrap().clone(),
                        fake_path(n).try_into().unwrap(),
                    )
                })
                .take(most)
                .collect()
        }
    }

    fn fake_path(number: usize) -> String {
        format!("/org/a11y/atspi/accessible/{number}")
    }

    /// Whether a shell with these accessibles asks something, each given as its
    /// parent's number and its role. `None` without a dbus-daemon.
    fn asks_with(tree: &[(usize, u32)]) -> Option<bool> {
        use std::io::BufRead;
        struct Daemon(std::process::Child);
        impl Drop for Daemon {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map(Daemon)
            .ok()?;
        let mut address = String::new();
        std::io::BufReader::new(daemon.0.stdout.take()?)
            .read_line(&mut address)
            .ok()?;
        let address = address.trim();
        if address.is_empty() {
            return None;
        }
        let bus = Arc::new(OnceLock::new());
        let children =
            |of: usize| -> Vec<usize> { (1..tree.len()).filter(|&n| tree[n].0 == of).collect() };
        runtime().block_on(async {
            let shell = zbus::connection::Builder::address(address)
                .unwrap()
                .build()
                .await
                .unwrap();
            let name = shell.unique_name().unwrap().to_string();
            bus.set(name.clone()).unwrap();
            let serve = shell.object_server();
            for (n, &(parent, role)) in tree.iter().enumerate() {
                let parent = (n > 0).then_some(parent);
                let index = parent.map_or(0, |p| {
                    children(p).iter().position(|&child| child == n).unwrap()
                });
                let fake = Fake {
                    role,
                    parent,
                    index: index as i32,
                    children: children(n),
                    bus: bus.clone(),
                };
                serve.at(fake_path(n), fake).await.unwrap();
            }
            let roles = tree.iter().map(|&(_, role)| role).collect();
            serve
                .at("/org/a11y/atspi/accessible/root", Found(roles, bus.clone()))
                .await
                .unwrap();
            let client = zbus::connection::Builder::address(address)
                .unwrap()
                .build()
                .await
                .unwrap();
            Some(asks(&client, &name).await.unwrap())
        })
    }

    /// GNOME Shell 50's tree with an app that stopped answering, as it was read,
    /// down to what matters: the question is on the app's window, in the window
    /// group, and the dock and the top bar have buttons of their own.
    #[test]
    fn an_app_that_is_not_responding_is_a_question() {
        const STAGE: u32 = 69;
        const PANEL: u32 = 39;
        const LABEL: u32 = 29;
        const BUTTON: u32 = 43;
        const DIALOG: u32 = 16;
        let desktop = [
            (0, STAGE),
            (0, PANEL),  // 1: the window group
            (1, PANEL),  // 2: the app's window
            (2, PANEL),  // 3: what the app draws in it
            (0, PANEL),  // 4: the dock, a box of two
            (4, PANEL),  // 5
            (4, PANEL),  // 6: its second one has a button, and its first no words
            (6, BUTTON), // 7
            (0, PANEL),  // 8: a notification, words and a button in one row
            (8, LABEL),  // 9
            (8, BUTTON), // 10
        ];
        let question = [
            (2, PANEL),   // 11: over the window
            (11, PANEL),  // 12: the dialog, a box of two
            (12, PANEL),  // 13: what it says
            (13, PANEL),  // 14
            (14, LABEL),  // 15: the title
            (14, LABEL),  // 16
            (12, PANEL),  // 17: the row of buttons
            (17, BUTTON), // 18: Force Quit
            (17, BUTTON), // 19: Wait
        ];
        let Some(quiet) = asks_with(&desktop) else {
            eprintln!("skipping: no dbus-daemon");
            return;
        };
        assert!(!quiet);
        assert_eq!(asks_with(&[&desktop[..], &question].concat()), Some(true));
        assert_eq!(
            asks_with(&[&desktop[..], &[(0, DIALOG)]].concat()),
            Some(true)
        );
    }
}
