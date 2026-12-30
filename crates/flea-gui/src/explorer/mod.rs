//! Switchable layout presets (`flea`, `explorer`, `commander`) and OSmund `layout.json` hot-reload.
//!
//! Kept isolated in its own module so upstream `thisisgm/flea` rebases stay clean and swapping to
//! upstream's native layout system later touches only minimal wiring.

pub mod command_bar;

use flea::jsondoc::Json;
use std::path::{Path, PathBuf};

const MAX_LAYOUT_JSON_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayoutPreset {
    #[default]
    Flea,
    Explorer,
    Commander,
}

impl LayoutPreset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flea => "flea",
            Self::Explorer => "explorer",
            Self::Commander => "commander",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Flea => "Flea",
            Self::Explorer => "Explorer",
            Self::Commander => "Commander",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "flea" | "default" | "osmund" | "omarchy" | "ubuntu" | "macos" => Some(Self::Flea),
            "explorer" | "windows" | "windows-11" | "windows11" => Some(Self::Explorer),
            "commander" | "dual" => Some(Self::Commander),
            _ => None,
        }
    }

    pub fn from_settings(data: &Json) -> Self {
        data.get("layout")
            .and_then(Json::as_str)
            .and_then(Self::from_word)
            .unwrap_or_default()
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Flea => Self::Explorer,
            Self::Explorer => Self::Commander,
            Self::Commander => Self::Flea,
        }
    }

    pub const fn is_explorer(self) -> bool {
        matches!(self, Self::Explorer)
    }
}

/// Candidate `layout.json` paths written by `osmund layout set <preset>`.
pub fn osmund_layout_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("osmund/current/layout.json"));
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
    {
        let p = PathBuf::from(home).join(".config/osmund/current/layout.json");
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(appdata).join("osmund/current/layout.json");
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

/// Parses `flea_layout` (or fallback `layout`) from an OSmund `layout.json` body.
pub fn parse_layout_json(body: &str) -> Option<LayoutPreset> {
    let doc = flea::jsondoc::parse(body).ok()?;
    let word = doc
        .get("flea_layout")
        .and_then(Json::as_str)
        .or_else(|| doc.get("layout").and_then(Json::as_str))?;
    LayoutPreset::from_word(word)
}

/// Reads the first existing `layout.json` and returns its requested `LayoutPreset`, if any.
pub fn read_osmund_layout(paths: &[PathBuf]) -> Option<LayoutPreset> {
    for path in paths {
        if let Some(preset) = read_osmund_layout_file(path) {
            return Some(preset);
        }
    }
    None
}

fn read_osmund_layout_file(path: &Path) -> Option<LayoutPreset> {
    let body = flea::userfile::read_text(path, MAX_LAYOUT_JSON_BYTES).ok()?;
    parse_layout_json(&body)
}

/// Computes `(top_y, chrome, tabs, command_bar)` rects for `Geometry::with_bars_min`.
pub(crate) fn top_rects(
    width: f32,
    bar: f32,
    tabs: bool,
    explorer: bool,
) -> (
    f32,
    crate::window::composition::Rect,
    crate::window::composition::Rect,
    crate::window::composition::Rect,
) {
    use crate::window::composition::Rect;
    if explorer {
        (
            3. * bar,
            Rect {
                x: 0.,
                y: bar,
                width,
                height: bar,
            },
            Rect {
                x: 0.,
                y: 0.,
                width,
                height: bar,
            },
            Rect {
                x: 0.,
                y: 2. * bar,
                width,
                height: bar,
            },
        )
    } else {
        let top = if tabs { 2. * bar } else { bar };
        (
            top,
            Rect {
                x: 0.,
                y: 0.,
                width,
                height: bar,
            },
            Rect {
                x: 0.,
                y: bar,
                width,
                height: (top - bar).max(0.),
            },
            Rect::default(),
        )
    }
}

/// Mounts the Explorer Command Bar slot into `root` when active.
pub(crate) fn mount_command_bar(
    root: gpui::Div,
    geometry: &crate::window::composition::Geometry,
    slots: &crate::window::composition::Slots,
    keep_keys: fn(&gpui::MouseDownEvent, &mut gpui::Window, &mut gpui::App),
) -> gpui::Div {
    use gpui::prelude::*;
    if let Some(view) = &slots.command_bar
        && geometry.command_bar.height > 0.
    {
        root.child(
            gpui::div()
                .absolute()
                .left(gpui::px(geometry.command_bar.x))
                .top(gpui::px(geometry.command_bar.y))
                .w(gpui::px(geometry.command_bar.width))
                .h(gpui::px(geometry.command_bar.height))
                .overflow_hidden()
                .on_any_mouse_down(keep_keys)
                .child(view.clone()),
        )
    } else {
        root
    }
}

/// Stateful watcher helper for `~/.config/osmund/current/layout.json` inside `flea-settings`.
pub(crate) struct OsmundWatcher {
    paths: Vec<PathBuf>,
    last: Option<LayoutPreset>,
}

impl OsmundWatcher {
    pub(crate) fn start(
        settings_path: &Path,
        send: &async_channel::Sender<crate::window::settings::store::Update>,
    ) -> (Self, Vec<crate::dirwake::DirWatch>) {
        let paths = osmund_layout_paths();
        let last = read_osmund_layout(&paths);
        if let Some(preset) = last {
            let _ =
                send.send_blocking(crate::window::settings::store::Update::OsmundLayout(preset));
        }
        let mut dirs: Vec<_> = crate::dirwake::DirWatch::file(settings_path)
            .into_iter()
            .collect();
        for path in &paths {
            dirs.extend(crate::dirwake::DirWatch::file(path));
        }
        (Self { paths, last }, dirs)
    }

    pub(crate) fn poll_into(
        &mut self,
        send: &async_channel::Sender<crate::window::settings::store::Update>,
    ) {
        let next = read_osmund_layout(&self.paths);
        if next != self.last {
            self.last = next;
            if let Some(preset) = next {
                let _ = send
                    .send_blocking(crate::window::settings::store::Update::OsmundLayout(preset));
            }
        }
    }
}
