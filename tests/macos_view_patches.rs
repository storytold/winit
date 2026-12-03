//! Guards for the macOS view fix this branch carries on top of winit 0.30.13.
//!
//! Each test checks that a fix is still in the source and fails if a rebase drops it. When a winit
//! release carries an equivalent fix, drop the patch together with its test.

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
fn macos_window_view_is_kept_not_read_back() {
    // An app may put winit's view inside a view of its own: macOS 26's `NSGlassEffectView` holds
    // its content as a subview, and the window's `contentView` is then the glass view. Casting
    // `contentView` back to `WinitView` was undefined behaviour there (cursor, IME and size calls
    // sent `WinitView` messages to the glass view). The delegate keeps the view it made.
    let delegate = source("macos/window_delegate.rs");
    let view_fn =
        section(&delegate, "pub(super) fn view(&self) -> Retained<WinitView> {", "\n    }\n");
    assert!(view_fn.contains("self.ivars().view"), "`view()` doesn't return the view kept");
    assert!(!view_fn.contains("contentView"), "`view()` reads `contentView` back");
    let state = section(&delegate, "pub(crate) struct State {", "\n}\n");
    assert!(state.contains("view: Retained<NSView>,"), "`State` doesn't keep the view");
    // `contentView` is read once, when the window is made, before an app can wrap the view.
    assert_eq!(
        delegate.matches("contentView()").count(),
        1,
        "`contentView` is read somewhere else than when the window is made"
    );
}
