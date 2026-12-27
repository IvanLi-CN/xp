fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let entry = if target_os == "android" {
        "ui/app_android.slint"
    } else {
        "ui/app.slint"
    };
    println!("cargo:rerun-if-changed=ui");
    slint_build::compile(entry).expect("compile Slint UI");
}
