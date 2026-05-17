//! Generate Swift bindings via swift-bridge.
//!
//! Outputs land under `generated/` next to the crate so
//! `examples/build-macos-package.rs` (driven by
//! `platforms/macos/scripts/build-macos-package.sh`) can pick them up and
//! emit the `TinypipeCore` Swift Package.
//!
//! This crate exists only to host the FFI surface; the whole crate IS the
//! swift bridge, so there's no feature gate around this step.

use std::path::PathBuf;

fn main() {
    let out_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("generated");

    let bridges = vec!["src/lib.rs"];
    for path in &bridges {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-changed=build.rs");

    swift_bridge_build::parse_bridges(bridges).write_all_concatenated(&out_dir, "TinypipeCore");
}
