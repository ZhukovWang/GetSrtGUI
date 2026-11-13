//! Slint 界面与 Rust 状态之间的绑定层。

slint::include_modules!();

/// 各平台自带的中文字体。Slint 会按家族名查找系统字体。
pub fn system_ui_font() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        // 中文 Windows 的系统界面字体，拉丁字符风格也接近 Segoe UI。
        "Microsoft YaHei UI"
    }
    #[cfg(target_os = "macos")]
    {
        "PingFang SC"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "Noto Sans CJK SC"
    }
}
