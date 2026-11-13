fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/get-srt-gui.ico");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-env-changed=SLINT_PREVIEW_STYLE");

    // Windows 用 Fluent，macOS 用 Cupertino；两者都会跟随系统强调色和深色模式。
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let style = std::env::var("SLINT_PREVIEW_STYLE").unwrap_or_else(|_| {
        match target_os.as_str() {
            "macos" => "cupertino",
            _ => "fluent",
        }
        .to_owned()
    });
    let config = slint_build::CompilerConfiguration::new().with_style(style);
    slint_build::compile_with_config("ui/main.slint", config).expect("compile Slint UI");

    if target_os == "windows" {
        embed_resource::compile("assets/app.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("compile Windows resources");
    }
}
