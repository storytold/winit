//! Legacy Wayland cursor theme resolution and built-in fallback pointer (W47).
//!
//! # Legacy maintenance note
//!
//! This module only runs on Wayland compositors that do **not** advertise
//! `wp_cursor_shape_manager_v1`. Compositors supporting cursor-shape-v1 handle named
//! cursors server-side and bypass this code completely, including:
//!
//! - Ubuntu 26.04 LTS (GNOME 50 / Mutter 50)
//! - Debian 13 "Trixie" (GNOME 48 / KDE Plasma 6.3)
//! - Fedora 42+ (GNOME 48–51 / KDE Plasma 6)
//! - Arch / rolling distros on GNOME >= 48, KDE Plasma 6 / KWin, Sway, Hyprland, or niri
//!
//! It remains relevant while Linux users run LTS desktops whose compositors predate
//! `wp_cursor_shape_manager_v1` — primarily Ubuntu 24.04 LTS (GNOME 46, supported until
//! April 2029), Zorin OS 18 (GNOME 46, supported until June 2029), and Debian 12
//! "Bookworm" (GNOME 43 / Plasma 5.27, LTS until June 2028) — especially inside Flatpak
//! sandboxes where `/usr/share/icons` contains only `hicolor` or `default/index.theme`
//! is a dangling symlink into `/etc/alternatives`.
//!
//! Maintainers can drop this module and its call sites once the suite's Linux support
//! floor moves past GNOME 46 / Plasma 5 compositors (or when migrating to an upstream
//! winit release with equivalent fallback handling).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_CURSOR_SIZE: u32 = 24;
const MAX_INHERIT_DEPTH: usize = 4;

const PREFERRED_THEMES: &[&str] =
    &["Adwaita", "Yaru", "DMZ-White", "DMZ-Black", "breeze_cursors", "Breeze"];

const FALLBACK_ARROW_WIDTH: u16 = 16;
const FALLBACK_ARROW_HEIGHT: u16 = 22;
const FALLBACK_ARROW_HOTSPOT_X: u16 = 1;
const FALLBACK_ARROW_HOTSPOT_Y: u16 = 1;

const FALLBACK_ARROW_TEMPLATE: [&str; 22] = [
    "WW..............",
    "WBW.............",
    "WBBW............",
    "WBBBW...........",
    "WBBBBW..........",
    "WBBBBBW.........",
    "WBBBBBBW........",
    "WBBBBBBBW.......",
    "WBBBBBBBBW......",
    "WBBBBBBBBBW.....",
    "WBBBBBBBBBBW....",
    "WBBBBBBBBBBBW...",
    "WBBBBBBWWWWWW...",
    "WBBBWBBW........",
    "WBBW.WBBW.......",
    "WBW..WBBW.......",
    "WW....WBBW......",
    "......WBBW......",
    ".......WBBW.....",
    ".......WBBW.....",
    "........WW......",
    "................",
];

#[derive(Debug, Default)]
pub(crate) struct CursorEnv {
    pub(crate) home: Option<String>,
    pub(crate) xcursor_theme: Option<String>,
    pub(crate) xcursor_size: Option<String>,
    pub(crate) xcursor_path: Option<String>,
    pub(crate) xdg_data_home: Option<String>,
    pub(crate) xdg_data_dirs: Option<String>,
}

impl CursorEnv {
    fn from_process() -> Self {
        let non_empty = |key: &str| env::var(key).ok().filter(|v| !v.is_empty());
        Self {
            home: non_empty("HOME"),
            xcursor_theme: non_empty("XCURSOR_THEME"),
            xcursor_size: non_empty("XCURSOR_SIZE"),
            xcursor_path: non_empty("XCURSOR_PATH"),
            xdg_data_home: non_empty("XDG_DATA_HOME"),
            xdg_data_dirs: non_empty("XDG_DATA_DIRS"),
        }
    }
}

/// Resolve a readable fallback XCursor `(theme_name, size)` when `XCURSOR_THEME` is unset
/// and the implicit `"default"` theme does not resolve to any readable cursor files.
///
/// Returns `None` when `XCURSOR_THEME` is explicitly configured, when `"default"` already
/// resolves cleanly, or when no readable cursor theme exists anywhere in the search paths
/// (in which case `WindowState` falls back to [`fallback_arrow_rgba`]).
pub(crate) fn resolve_theme_spec() -> Option<(String, u32)> {
    resolve_theme_spec_in_env(&CursorEnv::from_process())
}

pub(crate) fn resolve_theme_spec_in_env(env: &CursorEnv) -> Option<(String, u32)> {
    if env.xcursor_theme.is_some() {
        return None;
    }

    let paths = search_paths_from_env(env);
    if theme_has_cursors(&paths, "default", 0) {
        return None;
    }

    let size = env
        .xcursor_size
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_CURSOR_SIZE);

    for &candidate in PREFERRED_THEMES {
        if theme_has_cursors(&paths, candidate, 0) {
            return Some((candidate.to_owned(), size));
        }
    }

    for dir in &paths {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name != "default" && name != "hicolor")
            .collect();
        names.sort();
        for name in names {
            if theme_dir_has_default_cursor(&dir.join(&name)) {
                return Some((name, size));
            }
        }
    }

    None
}

/// Build the built-in 16×22 RGBA fallback pointer arrow
/// `(rgba, width, height, hotspot_x, hotspot_y)`.
pub(crate) fn fallback_arrow_rgba() -> (Vec<u8>, u16, u16, u16, u16) {
    let mut rgba = Vec::with_capacity(
        usize::from(FALLBACK_ARROW_WIDTH) * usize::from(FALLBACK_ARROW_HEIGHT) * 4,
    );
    for row in &FALLBACK_ARROW_TEMPLATE {
        for byte in row.bytes() {
            match byte {
                b'W' => rgba.extend_from_slice(&[255, 255, 255, 255]),
                b'B' => rgba.extend_from_slice(&[0, 0, 0, 255]),
                _ => rgba.extend_from_slice(&[0, 0, 0, 0]),
            }
        }
    }
    (
        rgba,
        FALLBACK_ARROW_WIDTH,
        FALLBACK_ARROW_HEIGHT,
        FALLBACK_ARROW_HOTSPOT_X,
        FALLBACK_ARROW_HOTSPOT_Y,
    )
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    if raw == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    Some(PathBuf::from(raw))
}

fn search_paths_from_env(env: &CursorEnv) -> Vec<PathBuf> {
    let home = env.home.as_deref().map(Path::new);

    if let Some(ref xcursor_path) = env.xcursor_path {
        return xcursor_path
            .split(':')
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| expand_tilde(entry, home))
            .collect();
    }

    let mut paths = Vec::new();
    if let Some(ref xdg_data_home) = env.xdg_data_home {
        if let Some(base) = expand_tilde(xdg_data_home, home) {
            paths.push(base.join("icons"));
        }
    } else if let Some(h) = home {
        paths.push(h.join(".local/share/icons"));
    }

    if let Some(h) = home {
        paths.push(h.join(".icons"));
    }

    if let Some(ref xdg_data_dirs) = env.xdg_data_dirs {
        for entry in xdg_data_dirs.split(':').filter(|s| !s.is_empty()) {
            if let Some(base) = expand_tilde(entry, home) {
                paths.push(base.join("icons"));
            }
        }
    } else {
        paths.push(PathBuf::from("/usr/local/share/icons"));
        paths.push(PathBuf::from("/usr/share/icons"));
    }

    paths.push(PathBuf::from("/usr/share/pixmaps"));
    if let Some(h) = home {
        paths.push(h.join(".cursors"));
    }
    paths.push(PathBuf::from("/usr/share/cursors/xorg-x11"));
    paths.push(PathBuf::from("/usr/X11R6/lib/X11/icons"));
    paths
}

fn theme_dir_has_default_cursor(theme_dir: &Path) -> bool {
    let cursors_dir = theme_dir.join("cursors");
    cursors_dir.join("default").is_file() || cursors_dir.join("left_ptr").is_file()
}

fn theme_has_cursors(paths: &[PathBuf], theme_name: &str, depth: usize) -> bool {
    if depth >= MAX_INHERIT_DEPTH || theme_name.is_empty() {
        return false;
    }

    let mut inherited = Vec::new();
    for dir in paths {
        let theme_dir = dir.join(theme_name);
        if theme_dir_has_default_cursor(&theme_dir) {
            return true;
        }
        if let Ok(contents) = fs::read_to_string(theme_dir.join("index.theme")) {
            for parent in parse_inherits(&contents) {
                if parent != theme_name {
                    inherited.push(parent);
                }
            }
        }
    }

    inherited.into_iter().any(|parent| theme_has_cursors(paths, &parent, depth + 1))
}

fn parse_inherits(index_theme: &str) -> Vec<String> {
    let mut in_icon_theme = false;
    let mut parents = Vec::new();

    for raw_line in index_theme.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_icon_theme = line == "[Icon Theme]";
            continue;
        }
        if !in_icon_theme {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Inherits") {
            let rest = rest.trim_start();
            if let Some(value) = rest.strip_prefix('=') {
                for item in value.split([',', ';']) {
                    let trimmed = item.trim();
                    if !trimmed.is_empty() {
                        parents.push(trimmed.to_owned());
                    }
                }
            }
        }
    }

    parents
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir()
                .join(format!("winit-cursor-fallback-{label}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_cursor(root: &Path, theme: &str, name: &str) {
        let dir = root.join(theme).join("cursors");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), b"Xcur").unwrap();
    }

    #[test]
    fn explicit_xcursor_theme_is_not_overridden() {
        let tmp = TempDir::new("explicit");
        write_cursor(&tmp.0, "Adwaita", "left_ptr");
        let env = CursorEnv {
            xcursor_theme: Some("CustomTheme".into()),
            xcursor_path: Some(tmp.0.to_string_lossy().into_owned()),
            ..Default::default()
        };
        assert_eq!(resolve_theme_spec_in_env(&env), None);
    }

    #[test]
    fn valid_default_inherits_keeps_system_spec() {
        let tmp = TempDir::new("inherits");
        write_cursor(&tmp.0, "Adwaita", "left_ptr");
        let default_dir = tmp.0.join("default");
        fs::create_dir_all(&default_dir).unwrap();
        fs::write(default_dir.join("index.theme"), "[Icon Theme]\nInherits=Adwaita\n").unwrap();

        let env = CursorEnv {
            xcursor_path: Some(tmp.0.to_string_lossy().into_owned()),
            ..Default::default()
        };
        assert_eq!(resolve_theme_spec_in_env(&env), None);
    }

    #[test]
    fn dangling_default_symlink_falls_back_to_preferred_theme() {
        let tmp = TempDir::new("dangling");
        write_cursor(&tmp.0, "Adwaita", "left_ptr");
        let default_dir = tmp.0.join("default");
        fs::create_dir_all(&default_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            "/nonexistent/etc/alternatives/x-cursor-theme",
            default_dir.join("index.theme"),
        )
        .unwrap();

        let env = CursorEnv {
            xcursor_path: Some(tmp.0.to_string_lossy().into_owned()),
            xcursor_size: Some("32".into()),
            ..Default::default()
        };
        assert_eq!(resolve_theme_spec_in_env(&env), Some(("Adwaita".into(), 32)));
    }

    #[test]
    fn unknown_theme_name_discovered_when_preferred_absent() {
        let tmp = TempDir::new("custom");
        write_cursor(&tmp.0, "Bibata-Modern", "default");
        let env = CursorEnv {
            xcursor_path: Some(tmp.0.to_string_lossy().into_owned()),
            ..Default::default()
        };
        assert_eq!(resolve_theme_spec_in_env(&env), Some(("Bibata-Modern".into(), 24)));
    }

    #[test]
    fn empty_sandbox_returns_none_for_shm_fallback() {
        let tmp = TempDir::new("empty");
        fs::create_dir_all(tmp.0.join("hicolor")).unwrap();
        let env = CursorEnv {
            xcursor_path: Some(tmp.0.to_string_lossy().into_owned()),
            ..Default::default()
        };
        assert_eq!(resolve_theme_spec_in_env(&env), None);
    }

    #[test]
    fn fallback_arrow_bitmap_is_well_formed() {
        let (rgba, w, h, hx, hy) = fallback_arrow_rgba();
        assert_eq!(w, FALLBACK_ARROW_WIDTH);
        assert_eq!(h, FALLBACK_ARROW_HEIGHT);
        assert_eq!(rgba.len(), usize::from(w) * usize::from(h) * 4);
        assert!(hx < w && hy < h);
        let tip_idx = (usize::from(hy) * usize::from(w) + usize::from(hx)) * 4;
        assert_eq!(&rgba[tip_idx..tip_idx + 4], &[0, 0, 0, 255]);
        assert!(rgba.chunks_exact(4).any(|px| px == [255, 255, 255, 255]));
        assert!(rgba.chunks_exact(4).any(|px| px == [0, 0, 0, 0]));
    }
}
