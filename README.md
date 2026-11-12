# 双语字幕导出

一个 Windows 桌面工具。选择一批 MKV 文件后，程序会读取 MKV 的字幕轨道元数据，
自动寻找简体中文和英文字幕，按时间轴合并，并在源文件旁边生成一份双语 SRT。

## 功能

- 支持拖入 MKV 文件或选择文件夹。
- 自动识别简体中文、英文文本字幕轨道。
- 识别不确定时，可以在文件列表中选择具体轨道。
- 支持 `S_TEXT/UTF8`、`S_TEXT/ASS`、`S_TEXT/SSA` 以及 MKVToolNix 报告的
  `SubRip/SRT`、`ASS`、`SSA` 编码名称。
- 输出文件名默认为 `<源文件名>.zh-en.srt`，中文在上、英文在下。
- 已有同名输出时跳过，不会覆盖。
- 使用 Windows 系统字体显示中文，不随程序分发字体文件。

## 运行依赖

- Windows 10/11。
- 已安装 [MKVToolNix](https://mkvtoolnix.download/)，需要 `mkvmerge.exe` 和
  `mkvextract.exe`。

程序会依次检查已保存的 MKVToolNix 目录、`PATH` 和常见安装目录。找不到时，
打开界面中的“工具设置”，选择 MKVToolNix 安装目录即可。

## 构建

需要 Rust MSVC 工具链和 Visual Studio C++ Build Tools：

```powershell
cargo build --release
```

生成的程序位于：

```text
target\release\get-srt-gui.exe
```

## 便携配置

工具设置只写入 exe 同目录的 `config.json`。程序不使用
`%APPDATA%`、用户目录或注册表。将 exe 和 `config.json` 一起移动即可保留配置。
如果 exe 所在目录不可写，界面会报告保存失败；请把程序移动到可写目录。

## 字幕限制

首版只支持文本字幕。PGS、VobSub 等图形字幕不会转换成 SRT，会显示明确错误。
当前不做 OCR，也不会修改原 MKV 或重新封装字幕。

## 测试

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
```

MKV 集成测试会在本机找到 MKVToolNix 时生成临时 MKV，验证真实的扫描、导出和
双语输出流程。
