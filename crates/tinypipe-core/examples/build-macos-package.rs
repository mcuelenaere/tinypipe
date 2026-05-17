//! Packages the universal `libtinypipe_core.a` (already lipo'd by the shell
//! script) plus the swift-bridge generated wrappers into a self-contained
//! `TinypipeCore` Swift Package at `platforms/macos/TinypipeCore/`.
//!
//! Usage (from the workspace root):
//!
//! ```bash
//! cargo run --release \
//!     -p tinypipe-core --features swift \
//!     --example build-macos-package -- \
//!     path/to/libtinypipe_core.a
//! ```
//!
//! The build script `platforms/macos/scripts/build-macos-package.sh` wraps
//! this with the cargo + lipo steps.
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

const PACKAGE_NAME: &str = "TinypipeCore";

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
        .ok_or("missing argument: path to universal libtinypipe_core.a")?;
    let staticlib = PathBuf::from(staticlib);
    if !staticlib.exists() {
        return Err(format!("staticlib not found: {}", staticlib.display()));
    }

    // The example crate's CARGO_MANIFEST_DIR is `crates/tinypipe-core`; the
    // workspace root is two levels up.
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = crate_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or("could not resolve workspace root from CARGO_MANIFEST_DIR")?
        .to_path_buf();

    let bridge_dir = crate_dir.join("generated");
    if !bridge_dir.exists() {
        return Err(format!(
            "bridge_dir not found: {}. Did you `cargo build --features swift` first?",
            bridge_dir.display()
        ));
    }

    let out_dir = workspace.join("platforms/macos").join(PACKAGE_NAME);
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
