//! Build script: make release builds request administrator privileges.
//!
//! OpenDive injects synthetic input (`SendInput` / `PostMessageW`) into the desktop.
//! Windows UIPI (User Interface Privilege Isolation) silently drops those messages when
//! the target window belongs to a higher-integrity process (e.g. an elevated Chrome
//! hosting a cloud game), so `computer.commands` only takes effect when OpenDive runs
//! elevated.
//!
//! The requirement is limited to release builds on purpose: embedding it into debug
//! binaries would make `cargo test` fail with os error 740 ("the requested operation
//! requires elevation") because Cargo cannot launch the elevated test harness.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=opendive.manifest");

    if std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default() != "windows" {
        return;
    }

    // Cargo sets PROFILE to "debug" for both `cargo build` and `cargo test`.
    if std::env::var("PROFILE").as_deref() != Ok("release") {
        return;
    }

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("opendive.manifest")
        .to_string_lossy()
        .to_string();

    if std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default() == "msvc" {
        // Let link.exe author the manifest. Passing both /MANIFESTINPUT and /MANIFESTUAC
        // makes mt.exe fail with c1010001 ("level" values not equal), and a second
        // /MANIFESTUAC switch overrides the first and silently drops `level`.
        //
        // The level value MUST stay single-quoted: unquoted it lands in the manifest as
        // `level=requireAdministrator` (invalid XML), and the binary then refuses to start
        // with "side-by-side configuration is incorrect".
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTUAC:level='requireAdministrator'");
    } else {
        // MinGW: compile opendive.manifest into a resource object with windres.
        embed_with_windres(&manifest);
    }
}

/// `windres` is not always on PATH; check the usual MSYS/rustup locations first.
fn find_windres() -> Option<String> {
    for dir in [
        std::env::var("MINGW_PREFIX").ok(),
        std::env::var("MSYSTEM_PREFIX").ok(),
    ]
    .into_iter()
    .flatten()
    {
        let cand = format!("{}/bin/windres.exe", dir.replace('\\', "/"));
        if std::path::Path::new(&cand).exists() {
            return Some(cand);
        }
    }
    let out = std::process::Command::new("where")
        .arg("windres")
        .output()
        .ok()?;
    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout);
        let first = text.lines().next()?.trim().to_string();
        if !first.is_empty() {
            return Some(first);
        }
    }
    None
}

fn embed_with_windres(manifest: &str) {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("opendive_manifest.rc");
    let res_path = out_dir.join("opendive_manifest.res");

    // RT_MANIFEST is resource type 24; windres wants forward slashes.
    let rc = format!("1 24 \"{}\"\n", manifest.replace('\\', "/"));
    if std::fs::write(&rc_path, rc).is_err() {
        println!("cargo:warning=could not write manifest .rc; runtime self-elevation will be used");
        return;
    }

    let Some(windres) = find_windres() else {
        println!(
            "cargo:warning=windres not found; manifest not embedded, \
             runtime self-elevation will be used instead"
        );
        return;
    };

    let ok = std::process::Command::new(&windres)
        .arg("--input")
        .arg(&rc_path)
        .arg("--output")
        .arg(&res_path)
        .arg("--output-format=coff")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok {
        println!("cargo:rustc-link-arg={}", res_path.display());
    } else {
        println!(
            "cargo:warning=windres failed; manifest not embedded, \
             runtime self-elevation will be used instead"
        );
    }
}
