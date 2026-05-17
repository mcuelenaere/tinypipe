//! Generate Swift bindings via swift-bridge when the `swift` feature is on.
//!
//! Outputs land under `generated/` next to the crate so the
//! `platforms/macos/scripts/build-xcframework.sh` script can pick them up.

use std::path::PathBuf;

fn main() {
    // No-op unless the `swift` cargo feature is enabled. Keeps the default
    // `cargo build --workspace` from needing swiftc / xcode tooling.
    if std::env::var("CARGO_FEATURE_SWIFT").is_err() {
        return;
    }

    let out_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("generated");

    let bridges = vec!["src/swift_bridge.rs"];
    for path in &bridges {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-changed=build.rs");

    swift_bridge_build::parse_bridges(bridges).write_all_concatenated(&out_dir, "TinypipeCore");
}
