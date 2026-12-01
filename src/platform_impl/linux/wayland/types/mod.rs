//! Wayland protocol implementation boilerplate.

pub mod cursor;
pub mod cursor_fallback;
#[cfg(feature = "wayland-kde-blur")]
pub mod kwin_blur;
pub mod wp_fractional_scaling;
pub mod wp_viewporter;
pub mod xdg_activation;
