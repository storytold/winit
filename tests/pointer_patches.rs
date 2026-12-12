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
fn x11_a_motion_back_to_where_the_cursor_left_is_reported() {
    // Enter, focus and first touch report a position without a motion. If they leave the
    // comparison at the last motion, a jump back there is lost. Compare the pointer too:
    // another master pointer can enter at the very point the first one moves back to.
    // Upstream: rust-windowing/winit#4850 covers the same three event paths on master.
    let x11 = source("linux/x11/event_processor.rs");
    let window = source("linux/x11/window.rs");
    let motion = section(&x11, "fn xinput2_mouse_motion", "fn xinput2_mouse_enter");
    assert!(
        motion.contains("update_cursor_position(device_id, position)")
            && motion.contains("if cursor_moved == Some(true)")
            && window.contains("util::maybe_change(&mut self.cursor_pos, (device_id, position))"),
        "motions must be compared with the last reported pointer and position"
    );
    let enter = section(&x11, "fn xinput2_mouse_enter", "fn xinput2_mouse_left");
    assert!(
        enter.contains("let position = PhysicalPosition::new(event.event_x, event.event_y)")
            && enter.contains("update_cursor_position(device_id, position)"),
        "entering doesn't set the position motions are compared with"
    );
    let focused = section(&x11, "fn xinput2_focused", "fn xinput2_unfocused");
    assert!(
        focused.contains("let position = PhysicalPosition::new(xev.event_x, xev.event_y)")
            && focused.contains("update_cursor_position(device_id, position)"),
        "taking the focus doesn't set the position motions are compared with"
    );
    let touch = section(&x11, "fn xinput2_touch", "fn xinput2_raw_button_input");
    assert!(
        touch.contains("let location = PhysicalPosition::new(xev.event_x, xev.event_y)")
            && touch.contains("update_cursor_position(device_id, location)"),
        "the first touch doesn't set the position motions are compared with"
    );
    assert_eq!(
        x11.matches("WindowEvent::CursorMoved").count(),
        4,
        "a `CursorMoved` reported anywhere else must set `cursor_pos` too"
    );
}
