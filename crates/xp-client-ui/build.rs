use std::path::PathBuf;

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let (entry, alt_entry) = if target_os == "android" {
        ("ui/app_android.slint", "ui/app.slint")
    } else {
        ("ui/app.slint", "ui/app_android.slint")
    };
    println!("cargo:rerun-if-changed=ui");
    slint_build::compile(entry).expect("compile Slint UI");

    // Also syntax- and type-check the alternate platform entry on every build.
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("out dir"));
    let alt_out = out_dir.join("alt_platform_check.rs");
    slint_build::compile_with_output_path(
        manifest_dir.join(alt_entry),
        &alt_out,
        slint_build::CompilerConfiguration::default(),
    )
    .expect("validate alternate platform Slint UI");
    let _ = std::fs::remove_file(alt_out);
}
