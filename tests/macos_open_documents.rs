//! Run the AppKit-independent intake tests on other Unix hosts as well.

#[cfg(all(unix, not(target_os = "macos")))]
#[path = "../src/platform_impl/macos/open_document.rs"]
mod open_document;
