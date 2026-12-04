# 双语字幕导出

一个跨平台桌面工具：选择 MKV 视频后，自动读取其中的中英文字幕轨，按原时间轴合并成一条双语字幕，输出为源文件旁的 `<源文件名>.chs.srt`。

如果影片只有英文字幕，可以选用 AI 把英文翻译成简体中文，再生成中英双语字幕。翻译支持 OpenAI 兼容接口，也支持本地 Ollama。

## 主要功能

- 自动识别简体中文和英文字幕轨，识别不确定时可以手动选择。
- 支持 SRT、ASS、SSA、WebVTT 等文本字幕，统一输出 SRT。
- 已有中文字幕时直接合并；没有时可按文件勾选 AI 翻译。
- 翻译输出支持中英同条、中英分条或仅中文。
- 支持影片说明、术语表、TMDB 资料、二次润色和审校。
- 翻译中断后可以从缓存续跑，成功写出字幕后自动清理缓存。
- 已有同名输出时跳过，不覆盖原文件。
- 文件列表逐行显示当前步骤，例如 `2/6 提取字幕中`、`3/6 等待翻译`、`4/6 翻译中 3/12`；未勾选 AI 翻译且已有中文字幕的文件为 4 步。

## 运行依赖

- 已安装 [MKVToolNix](https://mkvtoolnix.download/)（需要 `mkvmerge` 和 `mkvextract`）。
- 使用 AI 翻译时需要能访问对应的模型服务；本地 Ollama 不需要联网。

## 构建

```bash
make release
```

构建完成后，可执行文件位于 `dist/get-srt-gui`（Windows 为
`dist/get-srt-gui.exe`）。也可以直接用 `cargo build --release`，产物在
`target/release/`。

`make release` 结束后会自动清理中间缓存（增量编译、示例、pdb、旧二进制），
`target/` 不会持续膨胀；`make distclean` 可以彻底清空。构建默认关闭 debug info
和增量编译以压缩体积，需要调试信息时用 `CARGO_PROFILE_DEV_DEBUG=2 make build`。
