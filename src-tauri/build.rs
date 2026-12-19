use std::process::Command;

/// openh264 falls back to much slower code without a word when NASM is missing.
fn warn_about_slow_encoder() {
    let target = |part: &str| std::env::var(format!("CARGO_CFG_TARGET_{part}")).unwrap_or_default();
    let needed = target("ARCH") == "x86_64" && target("OS") != "macos";
    let release = std::env::var("PROFILE").is_ok_and(|p| p == "release");
    if needed && release && Command::new("nasm").arg("-v").output().is_err() {
        println!("cargo:warning=NASM was not found: remote desktop will encode video slowly.");
    }
}

fn main() {
    warn_about_slow_encoder();
    tauri_build::build()
}
