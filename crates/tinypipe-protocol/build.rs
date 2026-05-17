//! Compile `proto/agent.proto` with `prost-build`.
//!
//! Output is emitted into `OUT_DIR` as `jetkvm.agent.v1.rs` (matching the
//! proto's `package jetkvm.agent.v1;` declaration). `src/lib.rs` picks it up
//! with `include!(concat!(env!("OUT_DIR"), "/jetkvm.agent.v1.rs"))`.
//!
//! Requires a `protoc` on PATH. macOS: `brew install protobuf`. Debian /
//! Ubuntu: `sudo apt install protobuf-compiler`. Fedora: `sudo dnf install
//! protobuf-compiler`. Arch: `sudo pacman -S protobuf`. Windows MSVC builds
//! pick up the `protoc` shipped with `vcpkg` or the Chocolatey package.

fn main() {
    let proto = "proto/agent.proto";
    println!("cargo:rerun-if-changed={proto}");
    println!("cargo:rerun-if-changed=build.rs");
    prost_build::compile_protos(&[proto], &["proto/"])
        .expect("compile agent.proto with prost-build");
}
