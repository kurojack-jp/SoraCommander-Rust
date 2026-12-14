//! Embeds the application icon (src/assets/sora-re-forge.ico) into every
//! binary on Windows MSVC builds. No crate dependency: the Windows SDK's
//! rc.exe compiles a one-line resource script and the linker takes the .res.
//! If rc.exe cannot be found, the build goes on without an icon and says so.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ICON: &str = "src/assets/sora-re-forge.ico";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    println!("cargo:rerun-if-env-changed=RC");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let icon = manifest_dir.join(ICON);

    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe not found; building without the application icon");
        return;
    };

    // Forward slashes keep the path valid inside the RC string literal.
    let icon_literal = icon.to_string_lossy().replace('\\', "/");
    let rc_file = out_dir.join("app_icon.rc");
    let res_file = out_dir.join("app_icon.res");
    fs::write(&rc_file, format!("1 ICON \"{icon_literal}\"\n")).expect("write app_icon.rc");

    let status = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res_file.display());
        }
        Ok(s) => panic!("rc.exe failed with {s} while compiling the application icon"),
        Err(e) => panic!("rc.exe could not start: {e}"),
    }
}

/// `RC` from the environment first, then the newest x64 rc.exe of the
/// Windows 10/11 SDK under Program Files (x86).
fn find_rc() -> Option<PathBuf> {
    if let Some(rc) = env::var_os("RC") {
        let rc = PathBuf::from(rc);
        if rc.is_file() {
            return Some(rc);
        }
    }
    let root = env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"))
        .join(r"Windows Kits\10\bin");
    newest_sdk_rc(&root)
}

fn newest_sdk_rc(root: &Path) -> Option<PathBuf> {
    let mut best: Option<(Vec<u32>, PathBuf)> = None;
    for entry in fs::read_dir(root).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(version) = name
            .split('.')
            .map(|part| part.parse::<u32>().ok())
            .collect::<Option<Vec<u32>>>()
        else {
            continue;
        };
        let candidate = entry.path().join(r"x64\rc.exe");
        if candidate.is_file() && best.as_ref().is_none_or(|(v, _)| version > *v) {
            best = Some((version, candidate));
        }
    }
    best.map(|(_, path)| path)
}
