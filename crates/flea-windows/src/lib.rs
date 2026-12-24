//! Native Windows platform layer for Flea (`obuntu-os/flea`).
//!
//! Directly embeds Flea's canonical `keys.toml` and `i18n/en/flea.json` from the
//! upstream repository, implements Flea Plugin Protocol v1 (`PLUGINS.md`), reads
//! `~/.config/flea/{colors.toml,config.toml,keys.toml,tags.json,plugins/}`, and
//! drives native Win32/DWM/GDI+ rendering in `flea-gui.exe`.

pub mod browser;
pub mod compat;
#[cfg(windows)]
pub mod win_gui;

/// Canonical upstream Flea keymap table embedded directly from `../../keys.toml`.
pub const CANONICAL_KEYS_TOML: &str = include_str!("../../../keys.toml");

/// Canonical upstream Flea English UI catalog embedded directly from `../../i18n/en/flea.json`.
pub const CANONICAL_I18N_EN: &str = include_str!("../../../i18n/en/flea.json");
