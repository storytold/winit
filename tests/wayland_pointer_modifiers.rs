#![cfg(target_os = "linux")]

#[path = "../src/platform_impl/linux/wayland/seat/pointer_modifiers.rs"]
mod pointer_modifiers;

use pointer_modifiers::PointerModifiers;

const A: Option<u8> = Some(1);
const B: Option<u8> = Some(2);

#[test]
fn the_hovered_window_gets_modifiers_without_keyboard_focus() {
    let mut modifiers = PointerModifiers::default();
    modifiers.received(11);
    assert_eq!(modifiers.recipient(None, A, None), A);
    assert_eq!(modifiers.recipient(None, None, None), None);
}

#[test]
fn modifiers_from_before_the_pointer_entered_are_not_reported() {
    // KWin stops sending them once the pointer leaves, so Ctrl may have been released since.
    let mut modifiers = PointerModifiers::default();
    assert_eq!(modifiers.recipient(None, A, Some(10)), None);
    modifiers.received(9);
    assert_eq!(modifiers.recipient(None, A, Some(10)), None);
    // Sent after the enter, but handled before it, as the enter waits for its frame.
    modifiers.received(11);
    assert_eq!(modifiers.recipient(None, A, Some(10)), A);
}

#[test]
fn serials_are_ordered_across_a_wrap() {
    let mut modifiers = PointerModifiers::default();
    modifiers.received(1);
    assert_eq!(modifiers.recipient(None, A, Some(u32::MAX)), A);
    modifiers.received(u32::MAX);
    assert_eq!(modifiers.recipient(None, A, Some(1)), None);
}

#[test]
fn another_window_with_the_keyboard_keeps_the_modifiers_current() {
    let mut modifiers = PointerModifiers::default();
    modifiers.received(5);
    assert_eq!(modifiers.recipient(B, A, Some(10)), A);
    // The focused window gets them from the keyboard, not twice.
    assert_eq!(modifiers.recipient(A, A, Some(10)), None);
}

#[test]
fn a_window_is_reset_once_when_the_pointer_leaves() {
    let mut modifiers = PointerModifiers::default();
    modifiers.received(11);
    modifiers.recipient(None, A, None);
    assert_eq!(modifiers.take_reset(None), A);
    assert_eq!(modifiers.take_reset(None), None);
}

#[test]
fn keyboard_focus_takes_over_from_the_pointer() {
    let mut modifiers = PointerModifiers::default();
    modifiers.received(11);
    modifiers.recipient(None, A, None);
    assert!(modifiers.forget(1));
    assert_eq!(modifiers.take_reset(None), None);

    // Another window getting the keyboard doesn't cancel the reset.
    modifiers.recipient(None, A, None);
    assert!(!modifiers.forget(2));
    assert_eq!(modifiers.take_reset(B), A);
}

#[test]
fn modifiers_are_stale_after_the_keyboard_leaves() {
    // Alt+Tab away with Alt held, then hover: no Alt until the compositor sends it again.
    let mut modifiers = PointerModifiers::default();
    modifiers.received(20);
    modifiers.invalidate();
    assert_eq!(modifiers.recipient(None, A, None), None);
    modifiers.received(21);
    assert_eq!(modifiers.recipient(None, A, None), A);
}
