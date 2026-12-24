//! Flea Windows compatibility core:
//! - Canonical `keys.toml` & `i18n/en/flea.json` parser (directly embedded from `obuntu-os/flea`)
//! - Flat `~/.config/flea/colors.toml` theme loader + `config.toml` + `tags.json`
//! - Exact Flea Plugin Protocol v1 (`PLUGINS.md`, `schemaVersion: 1`, JSON-lines stdio)

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeColors {
    pub bg: String,
    pub surface: String,
    pub fg: String,
    pub muted: String,
    pub accent: String,
    pub accent2: String,
    pub border: String,
    pub red: String,
    pub green: String,
    pub yellow: String,
    pub cyan: String,
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub is_light: bool,
    pub colors: ThemeColors,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            is_light: false,
            colors: ThemeColors {
                bg: "#0b0e14".into(),
                surface: "#141a24".into(),
                fg: "#edf2f7".into(),
                muted: "#8b98ad".into(),
                accent: "#3b6dff".into(),
                accent2: "#c8f560".into(),
                border: "#263145".into(),
                red: "#f43f5e".into(),
                green: "#c8f560".into(),
                yellow: "#f59e0b".into(),
                cyan: "#22d3ee".into(),
            },
        }
    }
}

pub fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    Some((
        u8::from_str_radix(&h[0..2], 16).ok()?,
        u8::from_str_radix(&h[2..4], 16).ok()?,
        u8::from_str_radix(&h[4..6], 16).ok()?,
    ))
}

pub fn hex_to_colorref(hex: &str) -> u32 {
    let (r, g, b) = parse_hex_rgb(hex).unwrap_or((11, 14, 20));
    ((b as u32) << 16) | ((g as u32) << 8) | (r as u32)
}

pub fn on_color(fill_hex: &str) -> &'static str {
    let (r, g, b) = parse_hex_rgb(fill_hex).unwrap_or((0, 0, 0));
    let luma = 0.2126 * (r as f64 / 255.0) + 0.7152 * (g as f64 / 255.0) + 0.0722 * (b as f64 / 255.0);
    if luma > 0.45 { "#0b0e14" } else { "#ffffff" }
}

pub fn user_home_dir() -> PathBuf {
    if let Ok(up) = std::env::var("USERPROFILE") {
        if !up.trim().is_empty() {
            return PathBuf::from(up);
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        if !h.trim().is_empty() {
            return PathBuf::from(h);
        }
    }
    PathBuf::from(".")
}

pub fn flea_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("flea");
        }
    }
    user_home_dir().join(".config").join("flea")
}

pub fn flea_plugins_dir() -> PathBuf {
    flea_config_dir().join("plugins")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FleaViewMode {
    List,
    Grid,
    Columns,
    Dual,
}

impl FleaViewMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::List => "List",
            Self::Grid => "Grid",
            Self::Columns => "Columns",
            Self::Dual => "Dual",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "grid" => Self::Grid,
            "columns" | "column" | "miller" => Self::Columns,
            "dual" | "split" | "dual-pane" => Self::Dual,
            _ => Self::List,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FleaConfig {
    pub default_view: FleaViewMode,
    pub show_hidden: bool,
    pub show_preview: bool,
    pub show_sidebar: bool,
    pub show_shelf: bool,
}

impl Default for FleaConfig {
    fn default() -> Self {
        Self {
            default_view: FleaViewMode::List,
            show_hidden: false,
            show_preview: true,
            show_sidebar: true,
            show_shelf: false,
        }
    }
}

impl FleaConfig {
    pub fn load_or_default(flea_dir: &Path) -> Self {
        let mut cfg = Self::default();
        let Ok(raw) = std::fs::read_to_string(flea_dir.join("config.toml")) else {
            return cfg;
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else { continue };
            let key = k.trim().to_ascii_lowercase().replace('-', "_");
            let val = v.trim().trim_matches('"').trim_matches('\'');
            match key.as_str() {
                "default_view" | "view" => cfg.default_view = FleaViewMode::parse(val),
                "show_hidden" | "hidden" => cfg.show_hidden = val == "true" || val == "1",
                "show_preview" | "preview" => cfg.show_preview = val == "true" || val == "1",
                "show_sidebar" | "sidebar" => cfg.show_sidebar = val == "true" || val == "1",
                "show_shelf" | "shelf" => cfg.show_shelf = val == "true" || val == "1",
                _ => {}
            }
        }
        cfg
    }
}

pub fn apply_flea_colors_toml(base: &Theme, raw: &str) -> Theme {
    let mut out = base.clone();
    let c = &mut out.colors;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else { continue };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
        if !val.starts_with('#') || val.len() != 7 {
            continue;
        }
        match key.as_str() {
            "background" | "bg" => c.bg = val,
            "dark_background" | "selection" | "surface" => c.surface = val,
            "foreground" | "bright_foreground" | "fg" => c.fg = val,
            "dark_foreground" | "muted" => c.muted = val,
            "accent" => c.accent = val,
            "accent2" => c.accent2 = val,
            "border" => c.border = val,
            "red" => c.red = val,
            "green" => c.green = val,
            "yellow" | "orange" => c.yellow = val,
            "cyan" | "magenta" => c.cyan = val,
            _ => {}
        }
    }
    if let Some((r, g, b)) = parse_hex_rgb(&out.colors.bg) {
        out.is_light = (0.2126 * r as f64 + 0.7152 * g as f64 + 0.0722 * b as f64) > 140.0;
    }
    out
}

pub fn load_flea_theme() -> Theme {
    let base = Theme::default();
    let candidates = [
        flea_config_dir().join("colors.toml"),
        std::env::var("APPDATA")
            .map(|a| PathBuf::from(a).join("flea").join("colors.toml"))
            .unwrap_or_default(),
    ];
    for p in candidates {
        if p.is_file() {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                return apply_flea_colors_toml(&base, &raw);
            }
        }
    }
    base
}

/// Canonical keybinding entry parsed directly from Flea's upstream `keys.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalKeyBinding {
    pub chord: String,
    pub action: String,
    pub label: String,
}

pub fn parse_canonical_keys(raw: &str) -> Vec<CanonicalKeyBinding> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut key = String::new();
    let mut action = String::new();
    let mut label = String::new();

    let flush = |out: &mut Vec<CanonicalKeyBinding>, sec: &str, k: &mut String, a: &mut String, l: &mut String| {
        if !k.is_empty() && !a.is_empty() {
            let chord = match sec {
                "ctrl" => format!("Ctrl+{k}"),
                "alt" => format!("Alt+{k}"),
                "shift" => format!("Shift+{k}"),
                _ => k.clone(),
            };
            out.push(CanonicalKeyBinding {
                chord,
                action: std::mem::take(a),
                label: std::mem::take(l),
            });
        }
        k.clear();
        a.clear();
        l.clear();
    };

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with("[[") && t.ends_with("]]") {
            flush(&mut out, &section, &mut key, &mut action, &mut label);
            section = t.trim_matches(|c| c == '[' || c == ']').trim().to_string();
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            match k.trim() {
                "key" => key = val,
                "action" => action = val,
                "label" => label = val,
                _ => {}
            }
        }
    }
    flush(&mut out, &section, &mut key, &mut action, &mut label);
    out
}

pub const FLEA_TAG_COLORS: &[(&str, &str)] = &[
    ("red", "#f43f5e"),
    ("orange", "#f97316"),
    ("yellow", "#f59e0b"),
    ("green", "#22c55e"),
    ("blue", "#3b6dff"),
    ("purple", "#a855f7"),
];

pub fn load_flea_tags(flea_dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(flea_dir.join("tags.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_flea_tags(flea_dir: &Path, tags: &BTreeMap<String, String>) -> Result<(), String> {
    std::fs::create_dir_all(flea_dir).map_err(|e| format!("mkdir: {e}"))?;
    let json = serde_json::to_string_pretty(tags).map_err(|e| format!("serialize tags: {e}"))?;
    std::fs::write(flea_dir.join("tags.json"), json).map_err(|e| format!("write tags: {e}"))
}

// ============================================================================
// Exact Flea Plugin Protocol v1 (`PLUGINS.md`, `schemaVersion: 1`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FleaMenuWhen {
    #[serde(default, rename = "minItems")]
    pub min_items: Option<usize>,
    #[serde(default, rename = "maxItems")]
    pub max_items: Option<usize>,
    #[serde(default)]
    pub folders: Option<bool>,
    #[serde(default)]
    pub mime: Vec<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleaMenuAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub glyph: String,
    #[serde(default)]
    pub when: FleaMenuWhen,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleaRailSection {
    pub title: String,
    #[serde(default = "default_refresh_sec", rename = "refreshSec")]
    pub refresh_sec: u64,
}

fn default_refresh_sec() -> u64 {
    30
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FleaEntryPoints {
    #[serde(default)]
    pub run: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleaPluginManifest {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default, rename = "menuActions")]
    pub menu_actions: Vec<FleaMenuAction>,
    #[serde(default, rename = "railSection")]
    pub rail_section: Option<FleaRailSection>,
    #[serde(default)]
    pub access: Vec<String>,
    #[serde(default, rename = "entryPoints")]
    pub entry_points: FleaEntryPoints,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleaRailRow {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub glyph: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub opens: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FleaInstalledPlugin {
    pub dir: PathBuf,
    pub enabled: bool,
    pub state: String,
    pub manifest: FleaPluginManifest,
}

pub fn validate_flea_plugin(dir: &Path) -> Result<FleaPluginManifest, String> {
    let raw = std::fs::read_to_string(dir.join("manifest.json"))
        .map_err(|e| format!("missing manifest.json in {}: {e}", dir.display()))?;
    let manifest: FleaPluginManifest =
        serde_json::from_str(&raw).map_err(|e| format!("invalid manifest.json: {e}"))?;
    if manifest.schema_version != 1 {
        return Err(format!("unsupported schemaVersion {}", manifest.schema_version));
    }
    if manifest.id.trim().is_empty()
        || !manifest.id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(format!("invalid plugin id '{}'", manifest.id));
    }
    if manifest.kinds.is_empty() {
        return Err("plugin manifest must declare at least one kind".into());
    }
    let entry = dir.join(&manifest.entry_points.run);
    if manifest.entry_points.run.trim().is_empty() || !entry.is_file() {
        return Err(format!("entryPoints.run not found: {}", entry.display()));
    }
    Ok(manifest)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("readdir {}: {e}", src.display()))?.flatten() {
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else {
            std::fs::copy(&p, &target).map_err(|e| format!("copy: {e}"))?;
        }
    }
    Ok(())
}

pub fn add_flea_plugin(plugins_dir: &Path, src_dir: &Path) -> Result<FleaPluginManifest, String> {
    let manifest = validate_flea_plugin(src_dir)?;
    let dst = plugins_dir.join(&manifest.id);
    if dst.exists() {
        let _ = std::fs::remove_dir_all(&dst);
    }
    copy_dir_recursive(src_dir, &dst)?;
    let _ = std::fs::write(dst.join("disabled"), b"1\n");
    Ok(manifest)
}

pub fn enable_flea_plugin(plugins_dir: &Path, id: &str) -> Result<(), String> {
    let dir = plugins_dir.join(id);
    if !dir.join("manifest.json").is_file() {
        return Err(format!("flea plugin '{id}' is not installed"));
    }
    let _ = std::fs::remove_file(dir.join("disabled"));
    Ok(())
}

pub fn disable_flea_plugin(plugins_dir: &Path, id: &str) -> Result<(), String> {
    let dir = plugins_dir.join(id);
    if !dir.join("manifest.json").is_file() {
        return Err(format!("flea plugin '{id}' is not installed"));
    }
    std::fs::write(dir.join("disabled"), b"1\n").map_err(|e| e.to_string())
}

pub fn remove_flea_plugin(plugins_dir: &Path, id: &str) -> Result<(), String> {
    let dir = plugins_dir.join(id);
    if !dir.is_dir() {
        return Err(format!("flea plugin '{id}' is not installed"));
    }
    std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())
}

pub fn list_flea_plugins(plugins_dir: &Path) -> Vec<FleaInstalledPlugin> {
    let Ok(rd) = std::fs::read_dir(plugins_dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(dir.join("manifest.json")) else { continue };
        let Ok(manifest) = serde_json::from_str::<FleaPluginManifest>(&raw) else { continue };
        let entry_ok = dir.join(&manifest.entry_points.run).is_file();
        let enabled = !dir.join("disabled").exists();
        let state = if !entry_ok {
            "failed".into()
        } else if enabled {
            "enabled".into()
        } else {
            "disabled".into()
        };
        out.push(FleaInstalledPlugin {
            dir,
            enabled: enabled && entry_ok,
            state,
            manifest,
        });
    }
    out.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    out
}

pub fn menu_action_matches(when: &FleaMenuWhen, paths: &[(PathBuf, bool)]) -> bool {
    let count = paths.len();
    if let Some(min) = when.min_items {
        if count < min {
            return false;
        }
    }
    if let Some(max) = when.max_items {
        if count > max {
            return false;
        }
    }
    if let Some(allow_folders) = when.folders {
        if !allow_folders && paths.iter().any(|(_, is_dir)| *is_dir) {
            return false;
        }
    }
    if !when.extensions.is_empty() {
        let ok = paths.iter().all(|(p, _)| {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            when.extensions.iter().any(|w| w.trim_start_matches('.').eq_ignore_ascii_case(&ext))
        });
        if !ok {
            return false;
        }
    }
    true
}

fn spawn_flea_plugin_process(plugin: &FleaInstalledPlugin) -> Result<std::process::Child, String> {
    let entry = plugin.dir.join(&plugin.manifest.entry_points.run);
    let ext = entry.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let is_py = ext == "py"
        || std::fs::read_to_string(&entry)
            .ok()
            .and_then(|s| s.lines().next().map(|l| l.contains("python")))
            .unwrap_or(false);

    let mut cmd = if is_py {
        #[cfg(windows)]
        let py = if Command::new("python").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() {
            "python"
        } else {
            "python3"
        };
        #[cfg(not(windows))]
        let py = "python3";
        let mut c = Command::new(py);
        c.arg(&entry);
        c
    } else if ext == "ps1" {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]);
        c.arg(&entry);
        c
    } else {
        Command::new(&entry)
    };
    cmd.current_dir(&plugin.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.spawn().map_err(|e| format!("spawn '{}': {e}", plugin.manifest.id))
}

fn exchange_flea_protocol(
    plugin: &FleaInstalledPlugin,
    request: Option<serde_json::Value>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut child = spawn_flea_plugin_process(plugin)?;
    let mut stdin = child.stdin.take().ok_or("stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("stdout unavailable")?;
    let mut reader = BufReader::new(stdout);

    writeln!(stdin, "{{\"op\":\"hello\"}}").map_err(|e| e.to_string())?;
    let _ = stdin.flush();
    let mut line = String::new();
    if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
        let _ = child.kill();
        return Err("plugin closed stdout before ready".into());
    }
    let ready: serde_json::Value = serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
    if ready.get("op").and_then(|v| v.as_str()) != Some("ready")
        || ready.get("protocolVersion").and_then(|v| v.as_u64()) != Some(1)
    {
        let _ = child.kill();
        return Err(format!("unexpected handshake: {ready}"));
    }
    let mut responses = vec![ready];

    if let Some(req) = request {
        writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).map_err(|e| e.to_string())?;
        let _ = stdin.flush();
        for _ in 0..32 {
            line.clear();
            if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                break;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                let op = val.get("op").and_then(|v| v.as_str()).unwrap_or("").to_string();
                responses.push(val);
                if matches!(op.as_str(), "section" | "done" | "error") {
                    break;
                }
            }
        }
    }
    let _ = writeln!(stdin, "{{\"op\":\"cancel\"}}");
    let _ = stdin.flush();
    drop(stdin);
    let _ = child.wait();
    Ok(responses)
}

pub fn invoke_flea_plugin_hello(plugin: &FleaInstalledPlugin) -> Result<(), String> {
    let _ = exchange_flea_protocol(plugin, None)?;
    Ok(())
}

pub fn query_flea_rail_section(plugin: &FleaInstalledPlugin) -> Result<Vec<FleaRailRow>, String> {
    let resps = exchange_flea_protocol(plugin, Some(serde_json::json!({ "op": "section" })))?;
    for v in resps {
        if v.get("op").and_then(|o| o.as_str()) == Some("section") {
            if let Some(rows_val) = v.get("rows") {
                return serde_json::from_value(rows_val.clone()).map_err(|e| e.to_string());
            }
        }
    }
    Ok(Vec::new())
}

pub fn run_flea_menu_action(
    plugin: &FleaInstalledPlugin,
    action_id: &str,
    paths: &[PathBuf],
) -> Result<String, String> {
    let req = serde_json::json!({
        "op": "run",
        "action": action_id,
        "paths": paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
    });
    let resps = exchange_flea_protocol(plugin, Some(req))?;
    for v in resps.into_iter().rev() {
        match v.get("op").and_then(|o| o.as_str()).unwrap_or("") {
            "done" => return Ok(v.get("message").and_then(|m| m.as_str()).unwrap_or("Done").into()),
            "error" => return Err(v.get("message").and_then(|m| m.as_str()).unwrap_or("Error").into()),
            _ => {}
        }
    }
    Ok("Done".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_keys_and_i18n_and_bundled_checksums_plugin_work() {
        let keys = parse_canonical_keys(crate::CANONICAL_KEYS_TOML);
        assert!(keys.len() >= 15, "expected canonical keys.toml bindings");
        assert!(keys.iter().any(|k| k.chord == "Ctrl+C" && k.action == "copy"));

        let i18n: serde_json::Value =
            serde_json::from_str(crate::CANONICAL_I18N_EN).expect("valid upstream i18n/en/flea.json");
        assert!(i18n.is_object());

        let checksums_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/checksums");
        let m = validate_flea_plugin(&checksums_dir).expect("validate upstream checksums plugin");
        assert_eq!(m.id, "example.checksums");

        let tmp = std::env::temp_dir().join(format!("flea-win-plug-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        add_flea_plugin(&tmp, &checksums_dir).unwrap();
        enable_flea_plugin(&tmp, "example.checksums").unwrap();
        let list = list_flea_plugins(&tmp);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, "enabled");
        invoke_flea_plugin_hello(&list[0]).expect("upstream checksums plugin hello->ready handshake");
        disable_flea_plugin(&tmp, "example.checksums").unwrap();
        remove_flea_plugin(&tmp, "example.checksums").unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
