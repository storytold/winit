//! Guard for the Windows `TaskbarCreated` re-entrancy fix this branch carries on top of winit
//! 0.30.13. It checks that the fix is still in the source and fails if a rebase drops it. When a
//! winit release carries an equivalent fix, drop the patch together with this test.

use std::path::Path;

fn source(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform_impl").join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// The text after `start`, up to the first `end`.
fn section<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let (_, rest) = text.split_once(start).unwrap_or_else(|| panic!("`{start}` not found"));
    rest.split_once(end).map_or(rest, |(body, _)| body)
}

#[test]
fn windows_taskbar_created_does_not_hold_the_window_state_lock() {
    // `set_skip_taskbar` calls Explorer's `ITaskbarList` over COM; while that call waits, the
    // window thread pumps sent messages. With the window-state guard held across it, a second
    // `TaskbarCreated` (Explorer restarting, display or session changes) re-entered the window
    // procedure and blocked forever on the non-reentrant mutex, so the window thread hung. The
    // flag is copied out and the guard dropped in the same statement, before the call.
    let event_loop = source("windows/event_loop.rs");
    let handler =
        section(&event_loop, "msg == TASKBAR_CREATED.get()", "result = ProcResult::DefWindowProc");
    let code: Vec<&str> = handler
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .collect();
    assert!(
        code.contains(&"let skip_taskbar = userdata.window_state_lock().skip_taskbar;"),
        "the TaskbarCreated handler keeps a window-state guard: {code:?}"
    );
    assert!(
        code.contains(&"unsafe { set_skip_taskbar(window, skip_taskbar) };"),
        "the TaskbarCreated handler doesn't call set_skip_taskbar with the copied flag: {code:?}"
    );
    for line in &code {
        assert!(
            !line.starts_with("let window_state") && !line.starts_with("let mut window_state"),
            "the TaskbarCreated handler binds a window-state guard: {code:?}"
        );
    }
}
