//! Links the pre-built `assets/app.res` (the Explorer `.exe` icon) into the binary.
//! It's committed instead of compiled here because this PC has no `rc.exe`; regenerate it with
//! `cargo test --release write_icon_assets -- --ignored` (see `src/tray.rs`).

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.res");
    let res = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets/app.res");
    if res.exists() && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    }
}
