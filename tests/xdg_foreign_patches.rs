//! Guard for W48, the window's xdg-foreign export.
//!
//! The test checks that the export is still in the source and fails if a rebase drops it. When a
//! winit release carries an equivalent API, drop the patch together with this test.

use std::path::Path;

/// The source with `\n` line endings: a Windows checkout has `\r\n` (`* text=auto`).
fn source(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(path);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn wayland_windows_are_exported_from_creation_until_they_drop() {
    // The exporter is optional: a compositor without it still gets windows, with no handle.
    let state = source("platform_impl/linux/wayland/state.rs");
    assert!(
        state.contains("XdgExporterState::bind(globals, queue_handle).ok()"),
        "the exporter is bound when the compositor has one"
    );

    // The export goes out before the round trip that waits for the first configure, so its handle
    // arrives with that round trip and reading it never waits.
    let window = source("platform_impl/linux/wayland/window/mod.rs");
    let export = window.find("exporter.export_toplevel(&surface, &queue_handle)").expect("export");
    let round_trip = window.find("event_queue.roundtrip(&mut state)").expect("round trip");
    assert!(export < round_trip, "the window is exported before the creation round trip");

    // Dropping the window revokes the export, and nothing else does.
    let drop = window.split_once("impl Drop for Window").expect("Drop for Window").1;
    assert!(drop[..drop.len().min(300)].contains("exported.destroy()"), "the drop revokes it");
    assert_eq!(window.matches("exported.destroy()").count(), 1, "the export is revoked once");

    let platform = source("platform/wayland.rs");
    let forwarded = "crate::platform_impl::Window::Wayland(window) => window.exported_handle()";
    assert!(platform.contains(forwarded), "`WindowExtWayland::exported_handle` reads the export");
}
