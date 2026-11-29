//! Guards for the pointer fixes this branch carries on top of winit 0.30.13.
//!
//! Each test checks that a fix is still in the source, or runs its policy where that is plain
//! Rust, and fails if a rebase drops it. When a winit release carries an equivalent fix, drop the
//! patch together with its test.

use std::path::Path;

/// The source with `\n` line endings: a Windows checkout has `\r\n` (`* text=auto`), and some
/// tests match code that spans lines.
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
fn macos_title_bar_drags_reach_the_app() {
    // NSView answers YES to `mouseDownCanMoveWindow` for a view that isn't opaque. With a
    // transparent title bar over a full-size content view, AppKit then moved the window for any
    // drag that began in the title-bar band, before the app saw it, so tabs drawn there could not
    // be dragged. The view answers with the window's `movable_by_window_background` (NO unless
    // asked); apps move the window from their own title bar with `drag_window`
    // (storytold/pdfcraft#2347).
    let view = source("macos/view.rs");
    let method = section(&view, "#[method(mouseDownCanMoveWindow)]", "\n        }\n");
    assert!(
        method.contains("self.ivars().movable_by_window_background"),
        "mouseDownCanMoveWindow doesn't follow the window's setting"
    );
    let delegate = source("macos/window_delegate.rs");
    assert!(
        delegate.contains("attrs.platform_specific.movable_by_window_background,"),
        "the view isn't given the window's setting"
    );
}

// The scroll-phase policy is plain Rust over winit's own `TouchPhase`, so its tests run here.
#[cfg(wayland_platform)]
mod event {
    pub use winit::event::TouchPhase;
}
#[cfg(wayland_platform)]
#[path = "../src/platform_impl/linux/wayland/seat/pointer/scroll.rs"]
mod scroll;

#[test]
fn wayland_pixel_wheels_report_moved() {
    // winit 0.30.13 starts a finger gesture (`TouchPhase::Started`) for any axis event without
    // discrete steps, and only `axis_stop` ends it, which wheels need not send. A wheel, wheel tilt
    // or continuous source reporting only pixel deltas then left a gesture open, and egui
    // kept the modifiers it started with: Ctrl zoom stayed on after Ctrl was released. Such events
    // report `Moved`, under the rules `scroll::phase` tests (storytold/pdfcraft#1569).
    let pointer = source("linux/wayland/seat/pointer/mod.rs");
    let axis = section(&pointer, "PointerEventKind::Axis {", "pointer_data.phase = phase;");
    assert!(
        axis.contains("let phase = scroll::phase("),
        "axis events don't take their phase from the scroll source"
    );
}

#[test]
fn wayland_missing_cursor_theme_falls_back_to_visible_cursor() {
    // Compositors without `wp_cursor_shape_manager_v1` (e.g. GNOME 46 on Ubuntu 24.04 LTS /
    // Zorin OS 18) rely on client-side XCursor files. Inside Flatpak sandboxes or when the
    // implicit `default` theme is a dangling symlink, winit 0.30.13 logged "Failed to set cursor"
    // and left the pointer invisible once hidden (storytold/wordcraft#4049, photocraft#6239,
    // lightcraft#1657).
    let seat = source("linux/wayland/seat/mod.rs");
    assert!(
        seat.contains("resolve_theme_spec()"),
        "seat pointer creation does not resolve fallback XCursor theme"
    );

    let state = source("linux/wayland/window/state.rs");
    let set_cursor = section(
        &state,
        "pub fn set_cursor(&mut self, cursor_icon: CursorIcon)",
        "/// Set a named cursor icon",
    );
    assert!(
        set_cursor.contains("viewport.set_destination(-1, -1)"),
        "set_cursor does not clear stale wp_viewport destination before legacy cursor switches"
    );
    assert!(
        set_cursor.contains("PointerThemeError::CursorNotFound"),
        "set_cursor does not handle CursorNotFound fallback"
    );
    assert!(
        set_cursor.contains("ensure_fallback_cursor()"),
        "set_cursor does not fall back to a built-in wl_shm cursor when no theme is readable"
    );

    let pointer = source("linux/wayland/seat/pointer/mod.rs");
    assert!(
        pointer.contains("window.set_frame_cursor(themed_pointer, icon);"),
        "CSD border cursor does not share the fallback path"
    );
}
