//! Detects an XIM server that takes keys and never answers (storytold/wordcraft#10294).
//!
//! `XFilterEvent` returns `True` for a key the input method has taken, and winit then drops the
//! key and waits for the input method to commit text or forward the key back. An input method
//! that is registered but doesn't work (ibus running in Wayland mode under XWayland is one) does
//! neither, so every key is lost. This module holds the decision logic, with no X calls, so it
//! can be tested on its own.
//!
//! The rule is deliberately conservative: a window's input method counts as dead only when a
//! key press that would produce text was filtered, [`XIM_SILENCE_TIMEOUT`] has passed, and no
//! callback of any kind (commit, preedit start, update or end) arrived for the window since.
//! The check runs when the next event for the window arrives, not on a timer, because the X11
//! event loop doesn't wake without an event; in practice the user's next key press is the
//! trigger, so the first key reaches the application together with the second one.
//!
//! A dead verdict sets a bypass flag for the window: its key presses are no longer given to
//! `XFilterEvent`. Any sign of life from the input method (see [`XimWatchdog::activity`]) or the
//! input method being enabled again clears it, so a slow but working input method is never
//! disabled for good.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::ffi;

/// How long a filtered key may go without any input method callback before the input method is
/// taken to be dead.
pub(crate) const XIM_SILENCE_TIMEOUT: Duration = Duration::from_millis(150);

/// How long a filtered dead key, Compose key or Ctrl+Shift+U keeps the following filtered keys
/// from being counted: they belong to a sequence that is kept inside the input method and may
/// not call back until it ends. The sequence is taken to be abandoned after this time.
const SEQUENCE_GRACE: Duration = Duration::from_secs(5);

const XK_MULTI_KEY: u64 = 0xff20;
const XK_DEAD_FIRST: u64 = 0xfe50;
const XK_DEAD_LAST: u64 = 0xfe6f;
const XK_LOWER_U: u64 = 0x75;
const XK_UPPER_U: u64 = 0x55;

/// What a filtered key press says about the input method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyClass {
    /// Produces text on its own: the input method should commit or forward it.
    Text,
    /// Starts a sequence the input method may keep to itself.
    SequenceStart,
    /// Anything else (modifiers, arrows, shortcuts); says nothing either way.
    Other,
}

/// Classifies a key press from its keysym and modifiers. `produces_text` is whether the key,
/// looked up on its own, gives printable text.
pub(crate) fn classify_key(
    keysym: u64,
    produces_text: bool,
    shift: bool,
    ctrl: bool,
    alt_or_super: bool,
) -> KeyClass {
    let is_u = keysym == XK_LOWER_U || keysym == XK_UPPER_U;
    if keysym == XK_MULTI_KEY
        || (XK_DEAD_FIRST..=XK_DEAD_LAST).contains(&keysym)
        || (is_u && ctrl && shift)
    {
        KeyClass::SequenceStart
    } else if produces_text && !ctrl && !alt_or_super {
        KeyClass::Text
    } else {
        KeyClass::Other
    }
}

/// Identifies a key event. An input method that forwards a key back keeps its keycode and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyId {
    pub keycode: u32,
    pub time: u64,
}

struct Pending<K> {
    since: Instant,
    id: KeyId,
    key: K,
}

struct Entry<K> {
    pending: Option<Pending<K>>,
    sequence_since: Option<Instant>,
    bypass: bool,
    warned: bool,
}

impl<K> Default for Entry<K> {
    fn default() -> Self {
        Self { pending: None, sequence_since: None, bypass: false, warned: false }
    }
}

/// The verdict that an input method is dead.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Dead<K> {
    /// The key press that was filtered and never answered, to be handled without the IME.
    pub replay: K,
    /// Whether this is the first time the window's input method was found dead (log once).
    pub first_warning: bool,
}

/// Per-window watchdog over the keys an input method has taken. `K` is the copy of the key
/// event kept for the replay.
pub(crate) struct XimWatchdog<K> {
    windows: HashMap<ffi::Window, Entry<K>>,
}

impl<K> Default for XimWatchdog<K> {
    fn default() -> Self {
        Self { windows: HashMap::new() }
    }
}

impl<K> XimWatchdog<K> {
    /// Whether key presses for the window are to be given to the input method.
    pub fn should_filter(&self, window: ffi::Window) -> bool {
        self.windows.get(&window).map_or(true, |entry| !entry.bypass)
    }

    /// A key press was filtered by the input method.
    pub fn key_filtered(
        &mut self,
        window: ffi::Window,
        now: Instant,
        class: KeyClass,
        id: KeyId,
        key: K,
    ) {
        let entry = self.windows.entry(window).or_default();
        match class {
            KeyClass::Other => {},
            KeyClass::SequenceStart => entry.sequence_since = Some(now),
            KeyClass::Text => {
                let in_sequence = entry
                    .sequence_since
                    .is_some_and(|since| now.saturating_duration_since(since) < SEQUENCE_GRACE);
                if !in_sequence && entry.pending.is_none() {
                    entry.pending = Some(Pending { since: now, id, key });
                }
            },
        }
    }

    /// A key press the input method didn't take reached the application: no sequence is going on.
    pub fn key_unfiltered(&mut self, window: ffi::Window) {
        if let Some(entry) = self.windows.get_mut(&window) {
            entry.sequence_since = None;
        }
    }

    /// A key press for the window is about to be handled. `composing` is whether the input
    /// method has a composition for it. Returns the verdict when the input method is dead.
    pub fn key_arrived(
        &mut self,
        window: ffi::Window,
        now: Instant,
        composing: bool,
        id: KeyId,
    ) -> Option<Dead<K>> {
        let entry = self.windows.get_mut(&window)?;
        let pending = entry.pending.as_ref()?;
        if composing || pending.id == id {
            // A composition is going on, or this is the pending key coming back from the input
            // method: it is alive, only slow.
            entry.pending = None;
            return None;
        }
        if now.saturating_duration_since(pending.since) < XIM_SILENCE_TIMEOUT {
            return None;
        }
        let pending = entry.pending.take()?;
        entry.bypass = true;
        let first_warning = !std::mem::replace(&mut entry.warned, true);
        Some(Dead { replay: pending.key, first_warning })
    }

    /// The input method called back (commit, preedit start, update or end): it is alive.
    pub fn activity(&mut self, window: ffi::Window) {
        if let Some(entry) = self.windows.get_mut(&window) {
            entry.pending = None;
            entry.sequence_since = None;
            entry.bypass = false;
        }
    }

    /// The input method was enabled, disabled or recreated for the window: start over.
    pub fn reset(&mut self, window: ffi::Window) {
        if let Some(entry) = self.windows.get_mut(&window) {
            entry.pending = None;
            entry.sequence_since = None;
            entry.bypass = false;
        }
    }

    /// The window lost the focus: what was typed in it is no evidence about later keys.
    pub fn focus_lost(&mut self, window: ffi::Window) {
        if let Some(entry) = self.windows.get_mut(&window) {
            entry.pending = None;
            entry.sequence_since = None;
        }
    }

    pub fn remove(&mut self, window: ffi::Window) {
        self.windows.remove(&window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: ffi::Window = 7;

    fn id(keycode: u32, time: u64) -> KeyId {
        KeyId { keycode, time }
    }

    fn late(start: Instant) -> Instant {
        start + XIM_SILENCE_TIMEOUT + Duration::from_millis(1)
    }

    fn filtered_text(wd: &mut XimWatchdog<&'static str>, t0: Instant) {
        wd.key_filtered(W, t0, KeyClass::Text, id(38, 100), "a");
    }

    #[test]
    fn silent_filtered_key_past_deadline_bypasses_and_replays() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        let dead = wd.key_arrived(W, late(t0), false, id(39, 200)).expect("dead");
        assert_eq!(dead.replay, "a");
        assert!(dead.first_warning);
        assert!(!wd.should_filter(W));
        // The key is replayed once, and the warning is given once.
        assert!(wd.key_arrived(W, late(t0), false, id(40, 300)).is_none());
    }

    #[test]
    fn key_before_deadline_is_not_dead() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        assert!(wd.key_arrived(W, t0, false, id(39, 200)).is_none());
        assert!(wd.should_filter(W));
    }

    #[test]
    fn any_callback_before_deadline_prevents_bypass() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        wd.activity(W);
        assert!(wd.key_arrived(W, late(t0), false, id(39, 200)).is_none());
        assert!(wd.should_filter(W));
    }

    #[test]
    fn active_composition_never_trips() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        assert!(wd.key_arrived(W, late(t0), true, id(39, 200)).is_none());
        assert!(wd.should_filter(W));
    }

    #[test]
    fn pending_key_forwarded_back_late_is_alive() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        assert!(wd.key_arrived(W, late(t0), false, id(38, 100)).is_none());
        assert!(wd.should_filter(W));
    }

    #[test]
    fn keys_without_text_never_count() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        wd.key_filtered(W, t0, KeyClass::Other, id(50, 1), "shift");
        assert!(wd.key_arrived(W, late(t0), false, id(39, 200)).is_none());
        assert!(wd.should_filter(W));
    }

    #[test]
    fn keys_inside_a_dead_key_or_compose_sequence_never_count() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        wd.key_filtered(W, t0, KeyClass::SequenceStart, id(48, 1), "dead");
        wd.key_filtered(W, t0, KeyClass::Text, id(38, 2), "a");
        assert!(wd.key_arrived(W, late(t0), false, id(39, 200)).is_none());
        assert!(wd.should_filter(W));
        // An abandoned sequence stops protecting after a while.
        let later = t0 + Duration::from_secs(60);
        wd.key_filtered(W, later, KeyClass::Text, id(38, 3), "a");
        assert!(wd.key_arrived(W, late(later), false, id(39, 300)).is_some());
    }

    #[test]
    fn bypass_is_cleared_by_a_later_commit_or_preedit() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        assert!(wd.key_arrived(W, late(t0), false, id(39, 200)).is_some());
        assert!(!wd.should_filter(W));
        wd.activity(W);
        assert!(wd.should_filter(W));
    }

    #[test]
    fn bypass_is_cleared_when_the_ime_is_enabled_again() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        assert!(wd.key_arrived(W, late(t0), false, id(39, 200)).is_some());
        wd.reset(W);
        assert!(wd.should_filter(W));
        // It can be found dead again, without a second warning.
        filtered_text(&mut wd, t0);
        let dead = wd.key_arrived(W, late(t0), false, id(39, 200)).expect("dead");
        assert!(!dead.first_warning);
    }

    #[test]
    fn windows_and_focus_are_independent() {
        let (mut wd, t0) = (XimWatchdog::default(), Instant::now());
        filtered_text(&mut wd, t0);
        assert!(wd.key_arrived(W + 1, late(t0), false, id(39, 200)).is_none());
        wd.focus_lost(W);
        assert!(wd.key_arrived(W, late(t0), false, id(39, 200)).is_none());
        assert!(wd.should_filter(W));
    }

    #[test]
    fn classification() {
        assert_eq!(classify_key(0x61, true, false, false, false), KeyClass::Text);
        assert_eq!(classify_key(0x61, true, false, true, false), KeyClass::Other);
        assert_eq!(classify_key(0x61, true, false, false, true), KeyClass::Other);
        assert_eq!(classify_key(0xffe1, false, false, false, false), KeyClass::Other);
        assert_eq!(classify_key(0xfe51, false, false, false, false), KeyClass::SequenceStart);
        assert_eq!(classify_key(0xff20, false, false, false, false), KeyClass::SequenceStart);
        assert_eq!(classify_key(0x55, false, true, true, false), KeyClass::SequenceStart);
    }
}
