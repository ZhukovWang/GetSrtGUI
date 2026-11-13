# Slint 界面预览

- `ui-preview.png` / `ui-preview-settings.png` / `ui-preview-tool.png` /
  `ui-preview-notes.png` / `ui-preview-empty.png`
  Windows Fluent 风格（Windows 上默认使用）。
- `ui-preview-macos.png` / `ui-preview-macos-settings.png` /
  `ui-preview-macos-tool.png` / `ui-preview-macos-notes.png`
  macOS Cupertino 风格（macOS 上默认使用）。

重新生成：

```bash
cargo run --example slint_preview -- --screenshot
cargo run --example slint_preview -- --screenshot-empty
```

生成 macOS 风格预览：

```bash
SLINT_PREVIEW_STYLE=cupertino cargo run --example slint_preview -- --screenshot
```

颜色来自系统调色板：浅色/深色模式与系统强调色都会自动跟随。
