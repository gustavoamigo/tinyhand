//! Declares the `sandbox_available` cfg. It is set when the `sandbox` feature
//! is on and the target can build `nono` (Linux and macOS). On any other
//! target the feature stays on but `nono` is not pulled in, so the crate
//! behaves as if the feature were off and sandboxed commands are refused.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let feature_on = std::env::var_os("CARGO_FEATURE_SANDBOX").is_some();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if feature_on && (target_os == "linux" || target_os == "macos") {
        println!("cargo:rustc-cfg=sandbox_available");
    }
    println!("cargo::rustc-check-cfg=cfg(sandbox_available)");
}
