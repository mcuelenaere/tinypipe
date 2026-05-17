//! Packages the universal `libtinypipe_macos_ffi.a` (already lipo'd by the
//! shell script) plus the swift-bridge generated wrappers into a
//! self-contained `TinypipeFFI` Swift Package at
//! `platforms/macos/TinypipeFFI/`. The hand-written `TinypipeCore` Swift
//! Package (committed at `platforms/macos/TinypipeCore/`) depends on it
//! and exposes a clean Swift API to the TinypipeApp Xcode target.
//!
//! Usage (from the workspace root):
//!
//! ```bash
//! cargo run --release \
//!     -p tinypipe-macos-ffi \
//!     --example build-macos-package -- \
//!     path/to/libtinypipe_macos_ffi.a
//! ```
//!
//! The shell wrapper `platforms/macos/scripts/build-macos-package.sh` runs
//! the cargo build for both Apple arches, lipo's them, then invokes this
//! example with the resulting universal staticlib path.
//!
//! Requires the active `xcode-select` to point at a full Xcode install —
//! `swift_bridge_build::create_package` shells out to `xcodebuild
//! -create-xcframework` internally.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use swift_bridge_build::{ApplePlatform, CreatePackageConfig};

/// Name of the auto-generated Swift Package emitted into
/// `platforms/macos/`. The hand-written `TinypipeCore` Swift Package
/// imports this one for the raw `AgentHandle` FFI; renaming requires
/// updating `project.yml`'s `packages:` section and the
/// `import TinypipeFFI` statements in TinypipeCore's sources too.
const PACKAGE_NAME: &str = "TinypipeFFI";

fn main() -> ExitCode {
    if let Err(e) = real_main() {
        eprintln!("build-macos-package: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn real_main() -> Result<(), String> {
    let staticlib = env::args()
        .nth(1)
        .ok_or("missing argument: path to universal libtinypipe_macos_ffi.a")?;
    let staticlib = PathBuf::from(staticlib);
    if !staticlib.exists() {
        return Err(format!("staticlib not found: {}", staticlib.display()));
    }

    // CARGO_MANIFEST_DIR for this crate is `platforms/macos/ffi`; the
    // Swift Package goes one directory up at `platforms/macos/TinypipeCore`.
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let macos_dir = crate_dir
        .parent()
        .ok_or("could not resolve platforms/macos/ from CARGO_MANIFEST_DIR")?
        .to_path_buf();

    let bridge_dir = crate_dir.join("generated");
    if !bridge_dir.exists() {
        return Err(format!(
            "bridge_dir not found: {}. Did `cargo build -p tinypipe-macos-ffi` \
             run successfully first?",
            bridge_dir.display()
        ));
    }

    let out_dir = macos_dir.join(PACKAGE_NAME);
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)
            .map_err(|e| format!("could not clear {}: {e}", out_dir.display()))?;
    }

    swift_bridge_build::create_package(CreatePackageConfig {
        bridge_dir,
        paths: HashMap::from([(ApplePlatform::MacOS, staticlib)]),
        out_dir: out_dir.clone(),
        package_name: PACKAGE_NAME.to_string(),
    });

    println!(
        "Wrote {} Swift Package to {}",
        PACKAGE_NAME,
        out_dir.display()
    );
    Ok(())
}
