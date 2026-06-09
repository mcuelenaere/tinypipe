//! Build script: embed the app icon into the Windows executable.
//!
//! Runs on the host for every build, but only emits the resource when the
//! *target* is Windows. In a build script `cfg!(windows)` reflects the HOST,
//! so we read the target OS from `CARGO_CFG_TARGET_OS` instead — this keeps
//! `cargo build` / `cargo check` from non-Windows hosts (the default-members
//! dev flow) a clean no-op.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // resources/tinypipe.rc → id 1 ICON tinypipe.ico (see that file).
        // manifest_optional: the icon is cosmetic, so a host without a
        // resource compiler (e.g. cross `cargo check` from macOS) still
        // builds; only a real compile *failure* is fatal.
        embed_resource::compile("resources/tinypipe.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("embedding resources/tinypipe.rc failed");
    }
}
