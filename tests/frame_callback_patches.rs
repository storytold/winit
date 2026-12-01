//! Guard for W43, the Wayland frame callback that a compositor withheld while the window was hidden.
//!
//! The test checks that the fix is still in the source and fails if a rebase drops it. When a
//! winit release carries an equivalent fix, drop the patch together with this test.

use std::path::Path;

/// The source with `\n` line endings: a Windows checkout has `\r\n` (`* text=auto`).
fn source(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform_impl").join(path);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn wayland_redraws_resume_after_a_lost_frame_callback() {
    // Redraws wait for the frame callback requested at the last present. A compositor withholds
    // callbacks from a hidden window and may never send one requested meanwhile, so the window,
    // shown again, kept its last frame for good and only a full redraw could have answered a close
    // request. The callback counts as lost a second after the window shows it is on screen, and
    // the loop wakes then so a pending redraw goes ahead.
    let event_loop = source("linux/wayland/event_loop/mod.rs");
    assert!(
        event_loop.contains("window.frame_callback_pending(Instant::now())"),
        "redraws wait only for a callback that has not counted as lost"
    );
    assert!(
        event_loop.contains("frame_callback_lost_at()"),
        "the event loop wakes when a waiting redraw may go ahead"
    );
    let state = source("linux/wayland/window/state.rs");
    for shown in ["pub fn pointer_entered", "pub fn add_seat_focus"] {
        let body = state.split_once(shown).map(|(_, rest)| &rest[..rest.len().min(200)]);
        assert!(
            body.is_some_and(|body| body.contains("self.note_shown()")),
            "`{shown}` notes that the window is on screen"
        );
    }
    assert!(
        state.contains("new_state.contains(XdgWindowState::ACTIVATED)")
            && state.contains("!new_state.contains(XdgWindowState::SUSPENDED)"),
        "an activated, unsuspended configure notes that the window is on screen"
    );
}
