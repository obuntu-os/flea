use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("build output directory"));
    emit_build_metadata();
    embed_windows_resources(&output)?;
    startup_order(&output)?;
    Ok(())
}

fn emit_build_metadata() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("crate directory"));
    let git = |args: &[&str]| -> Option<String> {
        Command::new("git")
            .args(args)
            .current_dir(&manifest_dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let commit = git(&["rev-parse", "--short=9", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let date = git(&["show", "-s", "--format=%cs", "HEAD"]).unwrap_or_else(|| "2026".into());
    println!("cargo:rustc-env=FLEA_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=FLEA_BUILD_DATE={date}");
}

fn find_windows_rc() -> Option<PathBuf> {
    for candidate in ["rc.exe", "llvm-rc", "windres"] {
        if Command::new(candidate)
            .arg("/?")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
        {
            return Some(PathBuf::from(candidate));
        }
    }
    let kits_root = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(&kits_root) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for ver in versions {
            let rc = ver.join("x64").join("rc.exe");
            if rc.is_file() {
                return Some(rc);
            }
        }
    }
    None
}

fn embed_windows_resources(output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("crate directory"));
    let ico = manifest_dir.join("packaging/windows/com.thisisgm.flea.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    if !ico.is_file() {
        return Ok(());
    }
    let ico_canonical = fs::canonicalize(&ico).unwrap_or(ico);
    let ico_rc_path = ico_canonical
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "\\\\");
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.6.1".into());
    let nums: Vec<u16> = pkg_ver
        .split('.')
        .take(3)
        .map(|s| s.parse::<u16>().unwrap_or(0))
        .collect();
    let (maj, min, pat) = (
        nums.first().copied().unwrap_or(0),
        nums.get(1).copied().unwrap_or(6),
        nums.get(2).copied().unwrap_or(1),
    );
    let rc_content = format!(
        r#"1 ICON "{ico_rc_path}"

1 VERSIONINFO
FILEVERSION {maj},{min},{pat},0
PRODUCTVERSION {maj},{min},{pat},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "GM / Obuntu"
            VALUE "FileDescription", "Flea File Manager Launcher & Backend"
            VALUE "FileVersion", "{pkg_ver}"
            VALUE "InternalName", "flea"
            VALUE "LegalCopyright", "MIT, (c) 2026 GM"
            VALUE "OriginalFilename", "flea.exe"
            VALUE "ProductName", "Flea"
            VALUE "ProductVersion", "{pkg_ver}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );
    let rc_path = output.join("flea.rc");
    let res_path = output.join("flea.res");
    fs::write(&rc_path, rc_content)?;
    let Some(rc_bin) = find_windows_rc() else {
        println!("cargo:warning=flea: rc.exe not found; skipping Windows icon resource");
        return Ok(());
    };
    let status = Command::new(&rc_bin)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .status()?;
    if !status.success() {
        return Err(format!("rc.exe failed compiling {}", rc_path.display()).into());
    }
    println!("cargo:rustc-link-arg-bin=flea={}", res_path.display());
    Ok(())
}

// Lay backend startup functions together before .text so launches avoid fault-around TUI and CLI pages.
fn startup_order(output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let list = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing crate directory")?)
        .join("src/startup-order.txt");
    println!("cargo:rerun-if-changed={}", list.display());
    let linux_x86 = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64");
    if !linux_x86 || env::var("PROFILE").as_deref() != Ok("release") || !list.is_file() {
        return Ok(());
    }
    let names = fs::read_to_string(&list)
        .map_err(|error| format!("startup order list {}: {error}", list.display()))?;
    let mut script = String::from("SECTIONS\n{\n  .text.flea.startup :\n  {\n");
    for name in names
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        script.push_str(&format!("    *(.text.{name} .text.unlikely.{name})\n"));
    }
    script.push_str("  }\n}\nINSERT BEFORE .text;\n");
    let path = output.join("startup-order.ld");
    fs::write(&path, script)
        .map_err(|error| format!("startup order script {}: {error}", path.display()))?;
    let target = env::var("TARGET")?;
    if links_with(&path, output, &target) {
        println!("cargo:rustc-link-arg-bin=flea=-Wl,-T,{}", path.display());
    } else {
        println!("cargo:warning=flea: this linker refused the startup order script, so the code keeps its default layout");
    }
    Ok(())
}

// mold and other linkers without SECTIONS support would fail the real link, so a one-line program is linked first.
fn links_with(script: &Path, output: &Path, target: &str) -> bool {
    let mut command = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    command
        .args([
            "--crate-name",
            "flea_startup_order_probe",
            "--crate-type",
            "bin",
            "--edition",
            "2024",
            "-o",
        ])
        .arg(output.join("startup-order-probe"))
        .arg(format!("--target={target}"))
        .arg(format!("-Clink-arg=-Wl,-T,{}", script.display()));
    if let Ok(linker) = env::var("RUSTC_LINKER") {
        command.arg(format!("-Clinker={linker}"));
    }
    if let Ok(flags) = env::var("CARGO_ENCODED_RUSTFLAGS") {
        command.args(flags.split('\x1f').filter(|flag| !flag.is_empty()));
    }
    let Ok(mut child) = command
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let fed = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(b"fn main() {}\n").is_ok());
    child.wait().is_ok_and(|status| status.success()) && fed
}
