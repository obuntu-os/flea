#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use flea_windows::browser::default_home_dir;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("flea-gui {} (windows-native)", env!("CARGO_PKG_VERSION"));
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
            eprintln!("flea-gui error: {e}");
            std::process::exit(1);
        }
    }
    #[cfg(not(windows))]
    {
        println!(
            "flea-gui {} (Windows native Win32/DWM/GDI+ GUI for {})",
            env!("CARGO_PKG_VERSION"),
            start_dir.display()
        );
    }
}
