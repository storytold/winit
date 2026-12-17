//! Guard for W56, hiding a macOS window that is in fullscreen.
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

/// The text after `start`, up to the first `end`.
fn section<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let (_, rest) = text.split_once(start).unwrap_or_else(|| panic!("`{start}` not found"));
    rest.split_once(end).map_or(rest, |(body, _)| body)
}

#[test]
fn macos_hiding_a_fullscreen_window_leaves_fullscreen_first() {
    // Ordered out in native fullscreen, a window left its fullscreen space behind, black; ordered
    // out during the exit animation, AppKit ordered it back in when the animation ended, empty
    // (storytold/gridcraft#5402). `set_visible(false)` leaves fullscreen first, and the window
    // is ordered out once every way a transition ends has settled the waiting hide.
    let delegate = source("macos/window_delegate.rs");
    let set_visible = section(&delegate, "pub fn set_visible(&self, visible: bool) {", "\n    }\n");
    assert!(
        set_visible.contains("hide_after_fullscreen.set(true)")
            && set_visible.contains("self.set_fullscreen(None)"),
        "set_visible(false) orders a fullscreen window out at once"
    );
    assert!(
        set_visible.contains("hide_after_fullscreen.set(false)"),
        "showing the window doesn't cancel a waiting hide"
    );
    for end in [
        "#[method(windowDidEnterFullScreen:)]",
        "#[method(windowDidExitFullScreen:)]",
        "#[method(windowDidFailToEnterFullScreen:)]",
        "#[method(windowDidFailToExitFullScreen:)]",
        "#[method(winitFullscreenToggleTimedOut:)]",
        "#[method(winitRetryInitialFullscreen:)]",
    ] {
        assert!(
            section(&delegate, end, "\n        }\n")
                .contains("self.settle_hide_after_fullscreen()"),
            "{end} doesn't settle a waiting hide"
        );
    }
}
