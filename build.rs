use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=mouse-lite.exe.manifest");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os == "windows" && target_env == "msvc" {
        let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
        let manifest_path = PathBuf::from(manifest_dir).join("mouse-lite.exe.manifest");
        println!("cargo:rustc-link-arg-bin=mouse-lite=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=mouse-lite=/MANIFESTUAC:NO");
        println!(
            "cargo:rustc-link-arg-bin=mouse-lite=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}
