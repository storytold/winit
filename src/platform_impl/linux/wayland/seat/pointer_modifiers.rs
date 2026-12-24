//! Which window without keyboard focus gets the keyboard modifiers for its pointer input, shared
//! with the regression tests (`tests/wayland_pointer_modifiers.rs`).
//!
//! A compositor may send `wl_keyboard.modifiers` without keyboard focus, to tie the modifiers to
//! the pointer focus (<https://wayland.app/protocols/wayland#wl_keyboard:event:modifiers>).

use std::cell::Cell;

#[derive(Debug)]
pub(crate) struct PointerModifiers<W: Copy> {
    /// Serial of the latest `wl_keyboard.modifiers`, `None` once losing the keyboard focus made
    /// them stale.
    latest: Option<u32>,

    /// The window that got the modifiers for its pointer input and is owed a reset.
    ///
    /// The pointer handler only has a shared reference to the seat, thus `Cell`.
    window: Cell<Option<W>>,
}

impl<W: Copy> Default for PointerModifiers<W> {
    fn default() -> Self {
        Self { latest: None, window: Cell::new(None) }
    }
}

impl<W: Copy + PartialEq> PointerModifiers<W> {
    /// `wl_keyboard.modifiers` arrived.
    pub(crate) fn received(&mut self, serial: u32) {
        self.latest = Some(serial);
    }

    /// The keyboard left its window or went away, which resets the modifiers.
    pub(crate) fn invalidate(&mut self) {
        self.latest = None;
    }

    /// The window to send the modifiers to for its pointer input, if any: the one under the
    /// `pointer`, unless it has the `keyboard`, which already supplies them.
    ///
    /// Either of `wl_keyboard.modifiers` and `wl_pointer.enter` can be handled first, since sctk
    /// holds pointer events back until `wl_pointer.frame`, so both handlers ask. The latter passes
    /// its serial as `entered`.
    pub(crate) fn recipient(
        &self,
        keyboard: Option<W>,
        pointer: Option<W>,
        entered: Option<u32>,
    ) -> Option<W> {
        let latest = self.latest?;

        // Without keyboard focus the compositor keeps the modifiers current only while the pointer
        // is over a window (KWin), so those from before it entered may be stale. The compositor
        // draws both serials from one counter, which can wrap.
        if let (None, Some(entered)) = (keyboard, entered) {
            if latest.wrapping_sub(entered) as i32 <= 0 {
                return None;
            }
        }

        let window = pointer.filter(|window| Some(*window) != keyboard)?;
        self.window.set(Some(window));
        Some(window)
    }

    /// The window to reset to no modifiers, now that it gets no pointer input or its modifiers are
    /// stale. A window that has the `keyboard` by now is left alone.
    pub(crate) fn take_reset(&self, keyboard: Option<W>) -> Option<W> {
        self.window.take().filter(|window| Some(*window) != keyboard)
    }

    /// Forgets `window`, which got the keyboard focus or was destroyed. Returns whether it had the
    /// modifiers for its pointer input.
    pub(crate) fn forget(&self, window: W) -> bool {
        let had_modifiers = self.window.get() == Some(window);
        if had_modifiers {
            self.window.set(None);
        }
        had_modifiers
    }
}
