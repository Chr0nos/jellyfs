//! On Windows, delay-load WinFsp's DLL: jellyfs loads it at mount time from
//! WinFsp's install folder, so the exe starts (and `check`, `tree` work)
//! without WinFsp. Nothing to do on other platforms.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dll = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "winfsp-a64.dll",
        Ok("x86") => "winfsp-x86.dll",
        _ => "winfsp-x64.dll",
    };
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_abi = env::var("CARGO_CFG_TARGET_ABI").unwrap_or_default();
    match (target_env.as_str(), target_abi.as_str()) {
        ("msvc", _) => {
            println!("cargo:rustc-link-lib=dylib=delayimp");
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
        ("gnu", "llvm") => println!("cargo:rustc-link-arg=-Wl,--delayload={dll}"),
        // GNU ld cannot delay-load: the DLL is then needed at start-up.
        _ => println!("cargo:warning=no delay-load on this target: {dll} is needed at start-up"),
    }
}
