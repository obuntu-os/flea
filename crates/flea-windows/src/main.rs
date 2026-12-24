//! Flea Windows CLI entrypoint (`flea.exe`):
//! - `flea --version`
//! - `flea --gui [dir]` / `flea [dir]` (launches `flea-gui.exe` or embedded Win32 GUI)
//! - `flea --list [dir] [--all] [--json]`
//! - `flea --view <image-path>`
//! - `flea keys` (lists canonical keybindings parsed from Flea's `keys.toml`)
//! - `flea plugin list [--json] | validate <dir> | add <dir> | enable <id> | disable <id> | remove <id>`

use flea_windows::browser::{default_home_dir, format_size, list_directory};
use flea_windows::compat::{
    add_flea_plugin, disable_flea_plugin, enable_flea_plugin, flea_plugins_dir,
    invoke_flea_plugin_hello, list_flea_plugins, parse_canonical_keys, remove_flea_plugin,
    validate_flea_plugin,
};
use flea_windows::CANONICAL_KEYS_TOML;
use std::path::PathBuf;

fn handle_plugin_cli(args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let store = flea_plugins_dir();
    match sub {
        "list" => {
            let as_json = args.iter().any(|a| a == "--json");
            let plugins = list_flea_plugins(&store);
            if as_json {
                let rows: Vec<serde_json::Value> = plugins
                    .iter()
                    .map(|p| {
                        serde_json::json!({
                            "id": p.manifest.id,
                            "name": p.manifest.name,
                            "version": p.manifest.version,
                            "state": p.state,
                            "kinds": p.manifest.kinds,
                            "author": p.manifest.author,
                            "description": p.manifest.description,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
                );
            } else {
                for p in &plugins {
                    println!(
                        "{}\t{}\t{}\t{}",
                        p.manifest.id,
                        p.state,
                        p.manifest.version,
                        p.manifest.kinds.join(",")
                    );
                }
            }
            0
        }
        "validate" => {
            let Some(dir) = args.get(1) else {
                eprintln!("usage: flea plugin validate <dir>");
                return 2;
            };
            match validate_flea_plugin(&PathBuf::from(dir)) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("flea plugin validate failed: {e}");
                    1
                }
            }
        }
        "add" => {
            let Some(dir) = args.get(1) else {
                eprintln!("usage: flea plugin add <dir>");
                return 2;
            };
            match add_flea_plugin(&store, &PathBuf::from(dir)) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("flea plugin add failed: {e}");
                    1
                }
            }
        }
        "enable" => {
            let Some(id) = args.get(1) else {
                eprintln!("usage: flea plugin enable <id>");
                return 2;
            };
            if let Err(e) = enable_flea_plugin(&store, id) {
                eprintln!("flea plugin enable failed: {e}");
                return 1;
            }
            if let Some(p) = list_flea_plugins(&store).into_iter().find(|p| p.manifest.id == *id) {
                if let Err(e) = invoke_flea_plugin_hello(&p) {
                    eprintln!("warning: plugin '{id}' enabled, startup check failed: {e}");
                }
            }
            0
        }
        "disable" => {
            let Some(id) = args.get(1) else {
                eprintln!("usage: flea plugin disable <id>");
                return 2;
            };
            match disable_flea_plugin(&store, id) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("flea plugin disable failed: {e}");
                    1
                }
            }
        }
        "remove" => {
            let Some(id) = args.get(1) else {
                eprintln!("usage: flea plugin remove <id>");
                return 2;
            };
            match remove_flea_plugin(&store, id) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("flea plugin remove failed: {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("unknown flea plugin command '{other}'");
            2
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("flea {} (windows-native, protocol v1)", env!("CARGO_PKG_VERSION"));
        return;
    }

    if args.get(1).map(String::as_str) == Some("plugin") {
        let code = handle_plugin_cli(&args[2..]);
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }

    if args.get(1).map(String::as_str) == Some("keys") {
        let bindings = parse_canonical_keys(CANONICAL_KEYS_TOML);
        for b in bindings {
            println!("{:<12} {:<24} {}", b.chord, b.action, b.label);
        }
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--view") {
        let Some(img) = args.get(pos + 1).map(PathBuf::from) else {
            eprintln!("usage: flea --view <image-path>");
            std::process::exit(2);
        };
        #[cfg(windows)]
        {
            if let Err(e) = flea_windows::win_gui::run_image_viewer(img) {
                eprintln!("flea --view error: {e}");
                std::process::exit(1);
            }
        }
        #[cfg(not(windows))]
        {
            println!("flea --view {} (Windows native GDI+ viewer)", img.display());
        }
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--list") {
        let dir = args.get(pos + 1).map(PathBuf::from).unwrap_or_else(default_home_dir);
        let hidden = args.iter().any(|a| a == "--all");
        let entries = list_directory(&dir, hidden);
        if args.iter().any(|a| a == "--json") {
            println!(
                "{}",
                serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".into())
            );
        } else {
            for e in entries {
                let kind = if e.is_dir { "DIR " } else { "FILE" };
                println!("{kind}  {:>10}  {}", format_size(e.size_bytes), e.name);
            }
        }
        return;
    }

    let start_dir = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with('-'))
        .map(PathBuf::from)
        .unwrap_or_else(default_home_dir);

    #[cfg(windows)]
    {
        if let Err(e) = flea_windows::win_gui::run(start_dir) {
            eprintln!("flea error: {e}");
            std::process::exit(1);
        }
    }
    #[cfg(not(windows))]
    {
        let entries = list_directory(&start_dir, false);
        println!(
            "flea {} (windows-layer) — {} ({} visible items)",
            env!("CARGO_PKG_VERSION"),
            start_dir.display(),
            entries.len()
        );
    }
}
