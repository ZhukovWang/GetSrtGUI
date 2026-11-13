# 双语字幕导出

一个 Windows 桌面工具。选择一批 MKV 文件后，程序会读取 MKV 的字幕轨道元数据，
自动寻找简体中文和英文字幕，按各自原时间轴写入同一个 SRT，并在源文件旁边生成结果。

## 功能

- 支持拖入 MKV 文件或选择文件夹。
- 自动识别简体中文、英文文本字幕轨道。
- 识别不确定时，可以在文件列表中选择具体轨道。
- 支持 `S_TEXT/UTF8`、`S_TEXT/ASS`、`S_TEXT/SSA` 以及 MKVToolNix 报告的
  `SubRip/SRT`、`ASS`、`SSA` 编码名称。
- 输出文件名固定为 `<源文件名>.chs.srt`（无论内容是否包含英文）。
- 中文字幕和英文字幕都保留，但各自按原时间轴单独成条，不混在同一条字幕里。
- 已有同名输出时跳过，不会覆盖。
- 使用 Windows 系统字体显示中文，不随程序分发字体文件。
- 处理时可以取消；取消会终止当前正在运行的 `mkvmerge`/`mkvextract`。
- 输出目录不支持硬链接时（exFAT/FAT32 U 盘、部分 SMB/NAS 共享）会自动回退，
  仍然不会覆盖已有文件。
- 旧字幕不是 UTF-8 时，会尝试按带 BOM 的 UTF-16 或 GB18030 解码，并在日志中
  记录警告。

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

exe 图标由 `build.rs` 在 Windows 构建时嵌入，资源定义在 `assets/app.rc`，
图案源文件为 `assets/make_icon.py`。

首次构建会下载新增依赖并自动更新 `Cargo.lock`；不需要使用 `--locked`。

## 一键构建（Makefile）

仓库根目录提供 `Makefile`，把常用的 cargo 命令包成短命令：

```powershell
make              # 等同于 make release
make release      # 构建 target\release\get-srt-gui.exe
make run          # 构建并运行 release 版本
make run-debug    # 构建并运行 debug 版本（带控制台，便于调试）
make test         # 运行全部测试
make check        # 格式检查 + clippy + 测试
make clean        # 只清理本项目产物，已编译依赖保留
make distclean    # 删除整个 target 目录
make rebuild      # 清理本项目后重新构建 release
make open-log     # 用记事本打开 release 日志
make open-debug-log  # 用记事本打开 debug 日志
make help         # 查看全部命令
```

Windows 上需要 GNU make。MSYS2 里通常可以直接用 `make`；如果只有 MinGW 的
`mingw32-make`，把上面的 `make` 换成 `mingw32-make` 即可。Git for Windows 自带的
Git Bash 不一定包含 make，没有的话安装 MSYS2 即可。

## 便携配置

工具设置只写入 exe 同目录的 `config.json`。配置不会写到
`%APPDATA%`、用户目录或注册表。将 exe 和 `config.json` 一起移动即可保留配置。
如果 exe 所在目录不可写，界面会报告保存失败；请把程序移动到可写目录。
（日志在 exe 目录不可写时会回退到 `%TEMP%`，见下一节。）

## 日志与故障排查

程序会把启动信息、MKVToolNix 检测结果、每个文件的处理结果和错误写入 exe
同目录的 `get-srt-gui.log`。如果 exe 目录不可写，会改用
`%TEMP%\get-srt-gui.log`。日志超过 4 MB 时会在下次启动时轮换为
`get-srt-gui.log.old`。工具设置窗口中可以直接打开日志文件。

处理失败时，列表的状态列会显示“失败：原因”，底部状态栏会保留最近一条
失败原因；把鼠标移到状态文字上可以看到完整错误。底部和工具设置窗口中的
“打开日志”按钮可以查看完整的命令输出。

如果双击后没有窗口，先查看该日志；启动失败时程序也会弹出错误框并给出日志路径。

## 网络盘和可移动磁盘

- 输出优先使用硬链接保证“不覆盖已有文件”。exFAT/FAT32 以及部分 SMB/NAS
  共享不支持硬链接，程序会自动改为直接创建输出文件。
- 网络盘断开或外部命令卡住时，点击“取消”会终止当前 `mkvmerge`/`mkvextract`。
  如果卡住的是 Windows 的 SMB 文件读写本身（网络盘完全无响应），取消无法中断
  系统调用，需要断开网络盘或结束进程。
- 程序不会在扫描文件夹时递归进入子目录；网络目录很大时，添加文件夹本身可能
  会短暂卡顿，扫描和导出仍在后台线程运行。
- 每个文件会在加入列表时和开始处理前各用一次 `mkvmerge -J` 读取元数据；
  网络盘上这会是额外两次往返，但只读取文件头，不会读取完整视频。
- 超过 260 个字符的 Windows 路径可能无法被外部 MKVToolNix 程序处理，
  这是 MKVToolNix/Windows 的限制。

## 字幕限制

首版只支持文本字幕。PGS、VobSub 等图形字幕不会转换成 SRT，会显示明确错误。
当前不做 OCR，也不会修改原 MKV 或重新封装字幕。

如果字幕轨道标成 UTF-8 但实际是 GBK/ANSI，程序会尝试按 GB18030 解码；
不是中文的遗留编码（例如 Big5）可能仍会出现乱码，日志中会有对应警告。

## 测试

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
```

MKV 集成测试会在本机找到 MKVToolNix 时生成临时 MKV，验证真实的扫描、导出和
中英文字幕分条输出流程。
