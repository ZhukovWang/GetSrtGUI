# AGENTS.md

本文件给后续接手这个仓库的编码代理/开发者使用，记录项目结构、关键约束、常用命令和已知问题。

最后核对：`5eb5238`（2026-11-14），当时 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` 和 `cargo test` 全部通过（139 个单元测试 + 5 个集成测试）。

## 项目是什么

Windows / macOS / Linux 桌面工具：选择 MKV 后，自动识别中英文字幕轨，生成
`<源文件名>.chs.srt`。没有中文字幕时，可以用 OpenAI 兼容接口把英文翻译成简体中文。

- Rust 2024 + Slint 原生 UI（不再使用 egui）
- 依赖外部 MKVToolNix：`mkvmerge`、`mkvextract`
- 翻译是纯 Rust HTTP 实现，不依赖 Python
- 不需要上传 MKV；只发送字幕文本到模型服务

## 常用命令

```bash
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

或：

```bash
make check      # fmt-check + clippy + test
make release    # 构建并复制到 dist/
make run
make prune      # 清中间缓存，保留当前构建
make preview    # 按需编译并运行 Slint 预览示例
make distclean  # 彻底清理，依赖升级后执行
```

集成测试需要本机安装 MKVToolNix。没有安装时测试会打印 `SKIP` 并直接返回，因此“全绿”不代表真实 MKV 端到端路径一定被执行过。

构建配置刻意保持精简：`[profile.dev]` / `[profile.test]` 使用 `debug = 0` 且关闭
incremental，`[profile.release]` 会 strip 符号。构建型 make 目标结束后自动执行
`prune`，删除 `target/*/incremental`、`target/*/examples`、`*.pdb` 和本项目旧
hash 二进制；`make lint` / `make test` 只覆盖 lib/bins/tests，不编译
`examples/slint_preview.rs`。依赖升级（例如 Slint 1.18 → 1.19）留下的旧版本
依赖产物需要 `make distclean` 清除。需要完整调试信息时用
`CARGO_PROFILE_DEV_DEBUG=2 make build`。

## 代码地图

| 路径 | 作用 |
| --- | --- |
| `src/main.rs` | 初始化日志、panic hook、启动 Slint |
| `src/lib.rs` | 模块导出 |
| `src/slint_app.rs` | Slint 与 `AppState` 的绑定层；100ms 定时刷新 |
| `src/app.rs` | 文件列表、扫描队列、启动/取消任务、设置状态 |
| `src/jobs.rs` | 两个工作队列：提取队列 + 翻译队列 |
| `src/pipeline.rs` | `scan_file` / `prepare_file` / `finish_file` 主流程 |
| `src/metadata.rs` | 解析 `mkvmerge -J`，选择中英轨 |
| `src/tools.rs` | 查找/验证 MKVToolNix，运行并支持取消子进程 |
| `src/subtitle/` | SRT、ASS、WebVTT 解析和双语合并 |
| `src/output.rs` | 无覆盖原子写出；硬链接失败时回退 |
| `src/translate/` | 翻译批次、缓存、术语表、润色、审校 |
| `src/llm.rs` | OpenAI 兼容 Chat Completions 客户端 |
| `src/settings.rs` | `config.json` 读写和参数校验 |
| `src/secrets.rs` | Windows DPAPI / macOS/Linux keyring 密钥存储 |
| `src/movie_info.rs` | TMDB 查询和影片资料生成 |
| `src/notes.rs` | `<源文件名>.notes.txt` 影片说明 sidecar |
| `src/logging.rs` | 按天写日志、轮转、保留 3 天 |
| `ui/main.slint` | 主窗口和所有弹窗 |
| `ui/theme.slint` | 颜色、间距等主题 |
| `tests/pipeline_integration.rs` | 真实 mkvmerge/mkvextract 集成测试 |
| `scripts/windows.ps1` | Windows 下 make 的 dist/prune/distclean 辅助（cmd 没有 cp/rm/find） |

## 处理流程

1. 添加文件/文件夹 → 用 `mkvmerge -J` 扫描轨道。
2. `suggest_tracks` 根据语言、轨道名、forced/SDH 等打分，给出中文/英文默认轨。
3. 用户逐文件勾选“AI 翻译”；这是 per-file 的 opt-in。
4. `start_jobs` 生成 `JobRequest`，行状态变为 `Processing`。
5. 提取队列：`prepare_file` 检查输出是否已存在、`mkvextract` 抽取、解码、解析。
   - 已有中文字幕：直接在提取线程里合并并写出。
   - 没有中文字幕：把 `PreparedFile` 放进翻译队列。
6. 翻译队列：读取共享运行配置，执行预分析、分批翻译、缓存、润色、审校。
   完成后按输出模式合并并写出，成功写出后删除翻译缓存。
7. `JobEvent` 回到 `AppState`，更新行状态和底部进度。

## 必须保持的行为

- 输出固定为 `<源文件名>.chs.srt`，永不覆盖已有文件。
- 每个文件默认不翻译；全局“启用 AI 翻译”只是总开关。
- 已有中文轨时，中文和英文按各自原时间轴分别成条。
- AI 翻译默认中英同条（中文在上），也支持分条和仅中文。
- 翻译缓存是 `<源文件名>.chs.cache.json`：
  - 中断/失败/取消时保留，便于续跑。
  - 成功写出最终 SRT 后删除。
  - 模型、Base URL、目标语言、截断后的影片说明、术语表、润色/审校/预分析开关变化时失效。
- 运行中保存翻译设置：
  - 尚未开始翻译的文件使用新设置。
  - 已经进入翻译的文件保持翻译开始时的配置。
  - 运行中关闭 AI 翻译后，排队中的 AI 文件标记为跳过。
- 取消会杀掉正在运行的 `mkvmerge`/`mkvextract`；网络请求不能立即中断，只会在超时/返回后停止。
- 日志和错误信息不得包含 API Key。`TranslationConfig` / `MetadataConfig` 的 `Debug` 已做脱敏。
- 文件列表状态分步显示：`1/6 等待提取` → `2/6 提取字幕中` → `3/6 等待翻译` →
  `4/6 翻译中` → `5/6 合并中` → `6/6 完成`；未勾选 AI 翻译且已有中文字幕的文件为 4 步。
  `RowStatus::Waiting` 和 `Processing` 都必须锁定该行控件；阶段事件由 `JobEvent::Stage` 发出，
  不要再用 UI 反推。

## 平台和路径约定

- 配置文件路径：
  - Windows：exe 同目录 `config.json`（便携）
  - macOS：`~/Library/Application Support/get-srt-gui/config.json`
  - Linux：`$XDG_CONFIG_HOME/get-srt-gui/config.json` 或 `~/.config/...`
- 日志：exe 同目录 `logs/YYYY-MM-DD.log`，失败时回退到临时目录。
- 去重路径时不要用 `canonicalize()`：Windows 会产生 `\\?\` 前缀，SMB/NAS 还会做网络往返。使用 `std::path::absolute()`，Windows 再按小写比较。
- API Key 环境变量优先于配置文件。

## 字幕解析/输出注意事项

- SRT/WebVTT 分块统一使用 `subtitle::split_blocks()`；不能再用 `split("\n\n")`，否则带空格/Tab 的“空行”会把两个 cue 合并。
- SRT 毫秒允许 1–3 位；单条坏 cue 会记录 warning 并跳过；如果没有任何有效 cue 仍然报错。
- ASS 只读取 `[Events]` 下的 `Format:` / `Dialogue:`。
- 输出 SRT 统一 UTF-8，时间戳格式 `HH:MM:SS,mmm`。
- `write_new_atomic` 先写临时文件，再尝试硬链接到目标；exFAT/FAT32/SMB 不支持硬链接时回退到 `create_new`。

## 翻译实现注意事项

- 批次内并发、结果按源顺序回填。
- 条数不一致时会重试并递归拆批；完全对不上时整文件失败，不会静默丢整段。
- 翻译失败不会用英文原文冒充中文；会保留缓存并返回错误。
- `TranslationStats.translated_cues` 只统计本次真正发给模型的条数，缓存命中的不算。
- 缓存指纹里的影片说明必须使用和 prompt 相同的 4000 字符截断。
- 质量阶段（润色/审校）失败时保留上一版译文并记录 warning，不丢文件。
- 修改 prompt 语义时，考虑提升 `translate/cache.rs` 中的 `PROMPT_VERSION`，否则旧缓存可能继续被复用。

## 已移除/不要恢复的东西

- UI 上的“全部 AI”总开关已删除，没有 `all-ai` 属性、`toggle-all-ai` 回调和 `set_all_ai`。
- 不要再引入 egui；当前 UI 是 Slint。
- 不要把 Slint 降回 1.18：1.18 的文本输入在 Caps Lock 打开或非拉丁键盘布局下，`Ctrl+C/V/X/A` 会静默失效（上游 #4221）；1.19.1 已改为按小写字符匹配。
- 不要重新把 `docs/`、`examples/`、`get-srt.sh`、`assets/make_icon.py`、`assets/get-srt-gui-64.rgba` 加入 Git；它们已在 `.gitignore` 中，但本地文件可以保留。
- `assets/app.rc`、`assets/get-srt-gui-64.png`、`assets/get-srt-gui.ico` 是构建/运行需要的，仍应跟踪。

## 已知问题 / 后续可修

按大致优先级：

1. **影片说明编辑器未实时同步**
   `ui/main.slint` 的 `TextEdit` 直接绑定 `notes-text`，但 Rust 侧 `NotesEditor.text` 只在打开和保存时同步。用户手写内容后点 TMDB“填入说明”，`fill_notes_from_lookup()` 用的是旧文本，可能覆盖未保存编辑。
2. **Linux keyring 失败时不是真正加密**
   `secrets.rs` 在 keyring 不可用时回退到 `dev:v1:` + 硬编码 XOR；UI 仍写“系统凭据加密保存”。安全要求高时应改为报错或强制环境变量。
3. **`movie_info::year_from_date` 可能 panic**
   使用 `date[..4]` 按字节切片；如果 TMDB 返回非 ASCII 日期会切在 UTF-8 字符中间。
4. **集数识别只覆盖 `s01e` / `s02e`**
   `looks_like_episode` 不识别 `S03E01` 等，可能影响 TMDB 电影/剧集候选打分。
5. **轨道歧义有“！”但行状态仍可能是“已识别”**
   `apply_metadata` 在 `can_process` 为 true 时不会设置 `NeedsConfirmation`；`row.warnings` 也没有展示到 UI。
6. **日志使用 `try_lock`**
   高并发时可能静默丢日志行，包括错误。
7. **SRT 跳过坏 cue 只写日志**
   解析器没有把跳过数量传给 `ProcessReport`，UI 看不到具体警告。
8. **翻译设置校验与启用状态耦合**
   `save_translation_settings` 即使 AI 关闭也会校验 Base URL/模型等连接字段。
9. **`MovieInfo` 候选函数保护不足**
   `choose_candidate` 是 `pub` 且假设输入非空；内部调用有检查，但外部直接调用会 panic。
10. **集成测试可能“假绿”**
    未安装 MKVToolNix 时直接 skip。CI 应确保安装 `mkvmerge`/`mkvextract`。

## 修改代码时的建议

- 优先补测试，再加实现；现有测试大多在模块底部 `#[cfg(test)]`。
- 不要引入正则库或大型依赖来解决简单解析问题；项目目前刻意保持手写解析。
- UI 回调里注意 `Rc<RefCell<AppState>>` 的借用范围，UI 属性 setter 之后不要继续持有可变借用。
- 改 Slint 属性/回调后，同时更新 `src/slint_app.rs` 的注册和 `tests`/示例（示例已不跟踪，但本地仍可用于预览）。
- 改动用户可见行为时同步更新 `README.md` 和本文件。

## 附录：功能与使用细节（原 README 内容）

以下内容从精简前的 README 迁移而来，保留完整的用户行为说明，方便后续代理和开发者查阅。README 现在只保留项目简介。

### 功能

- 支持拖入 MKV 文件或选择文件夹；文件列表可逐行移除，也可以一键清空。
- 自动识别简体中文、英文文本字幕轨道。
- 识别不确定时，可以在文件列表中选择具体轨道；有歧义或置信度低的轨道前会显示「！」。
- 没有中文字幕时，可以逐项勾选“AI 翻译”，由英文字幕生成中文。
- 支持 `S_TEXT/UTF8`、`S_TEXT/ASS`、`S_TEXT/SSA`、`S_TEXT/WEBVTT`，以及 MKVToolNix
  报告的 `SubRip/SRT`、`SubStationAlpha`、`WebVTT` 编码名称；所有文本字幕都会统一
  转换为 SRT 输出。
- 输出文件名固定为 `<源文件名>.chs.srt`（无论内容是否包含英文）。
- 已有中文字幕时保持原有行为：中文和英文各自按原时间轴单独成条。
- 使用 AI 翻译时默认输出中英同条字幕（中文在上、英文在下），也可以选择中英分条或仅中文。
- 翻译前可生成全片剧情摘要和人物/术语表，翻译时带前置译文、后置原文作为上下文。
- 每部影片可以单独填写类型、剧情、人物关系、名字译法等“影片说明”，作为高优先级上下文。
- 可以从 TMDB 按文件名搜索影片，自动生成一份可编辑的中文资料说明。
- 支持二次润色、对照原文审校并自动修正，质量更高但 token 消耗更大。
- 翻译请求失败会自动重试；条数不一致会重试、拆批，最后逐条兜底，避免整段漏译。
- 多批次可并发请求（默认 3）；文件提取和 AI 翻译分成两个并发队列，默认各 4 个
  工作线程，结果按字幕原顺序回填。
- 翻译中断时，已完成的译文会缓存在 `<源文件名>.chs.cache.json`，下次可续跑；
  成功写出 SRT 后自动删除，不在影片目录留下缓存文件。
- 已有同名输出时跳过，不会覆盖。
- 使用系统自带的中文字体和原生控件（Windows Fluent / macOS Cupertino），跟随系统强调色与浅色/深色模式。
- 处理时可以取消；取消会终止当前正在运行的 `mkvmerge`/`mkvextract`。正在进行的
  模型网络请求无法立即中断，会在超时或完成后停止，然后不再发起新请求。
- 输出目录不支持硬链接时（exFAT/FAT32 U 盘、部分 SMB/NAS 共享）会自动回退，
  仍然不会覆盖已有文件。
- 旧字幕不是 UTF-8 时，会尝试按带 BOM 的 UTF-16 或 GB18030 解码，并在日志中
  记录警告。

### 运行依赖

- Windows 10/11、macOS 或者 Linux（X11 / Wayland）。
- 已安装 [MKVToolNix](https://mkvtoolnix.download/)，需要 `mkvmerge` 和
  `mkvextract`（Windows 上是 `mkvmerge.exe` / `mkvextract.exe`）。
- 使用 AI 翻译时需要能访问所选模型服务；本地 Ollama 不需要联网。

程序会依次检查已保存的 MKVToolNix 目录、`PATH` 和常见安装目录。找不到时，
打开界面中的“工具设置”，选择 MKVToolNix 安装目录即可。

### AI 字幕翻译

点击主界面上的“翻译设置”：

1. 勾选“启用 AI 翻译功能”。
2. 选择服务商。默认是 DeepSeek，也可以选 OpenAI、Ollama 本地或自定义
   OpenAI 兼容服务。
3. 填写 Base URL、模型名称和 API Key。Key 可以留空，改用环境变量，例如
   `DEEPSEEK_API_KEY`。
4. 点击“检测连接”，确认地址、Key 和模型可用。
5. 保存设置。

添加 MKV 后，文件列表会多出“AI 翻译”列。每一行都可以单独勾选：

- **勾选**：该文件使用 AI 翻译英文字幕；即使已有中文字幕，也会忽略它并重新翻译。
- **不勾选**：该文件使用中文字幕；如果没有中文字幕，处理时会跳过并提示原因。
- 所有文件默认不勾选，需要你逐项开启。
- 全局的“启用 AI 翻译功能”只是总开关，不会替每个文件自动做决定。

因此你可以只翻译其中几部片子，其余有中文字幕的直接合并。

默认开启：

- **全片预分析**：先读一遍英文字幕，生成剧情摘要和人物/术语表。
- **二次润色**：让模型把中文改得更自然、更适合字幕。
- **审校与自动修正**：逐条对照英文和中文，发现漏译、误译、术语不一致时自动修正。

这些选项都会增加 token 消耗。只想快速出结果时，可以只保留翻译，关闭润色和审校。

“高级参数 → 并发请求数”默认是 3：同时发送 3 个批次的请求，结果仍按字幕原顺序
回填。调高会更快，但更容易遇到服务商限流（429）；设为 1 则完全按顺序逐批处理。

“文件并发数”默认是 4。提取和翻译现在是两个独立队列：提取线程负责扫描、抽取和
解析字幕，翻译线程只消费解析好的字幕。某个翻译一完成就立刻从队列取下一部，
不会被仍在抽取的文件拖住；已有中文字幕、不需要 AI 的文件则在提取线程里直接合并输出。

翻译 API 的总并发约为“文件并发数 × 并发请求数”，默认 4 × 3 = 12 个在途请求。
并发越高越快，但更容易遇到服务商限流（429）；可以分别调低。

“每批最大字符数”默认 4000。如果模型上下文较大（例如 1M），可以调高
“每批字幕条数”（最大 1000）和“每批最大字符数”（最大 500000）来减少请求次数；
但批次越大，条数对不齐或输出被截断的风险也越高。一整集字幕通常只有几千到几万
字符，所以 1M 上下文很少会成为真正的瓶颈。

“最大输出 tokens”默认 65536，可设到 393216（384K），但只是请求里的上限，不等于
模型一定会输出这么多；实际可用值取决于服务商和具体模型。设置过大时，有的服务商
会直接拒绝 `max_tokens`，程序会自动去掉该参数重试一次。

翻译过程中，每完成一波批次就会把译文写入影片旁边的
`<源文件名>.chs.cache.json`，用于中断后续跑。成功写出最终 SRT 后会自动删除该缓存，
不在影片目录里留下过程文件；失败或取消时保留，下次继续处理。字幕文本、模型、
目标语言、影片说明、术语表或润色/审校开关发生变化时，旧缓存会自动失效。全部命中
缓存时不会发出任何模型请求。

处理过程中也可以打开“翻译设置”并保存。新设置会立即写入共享配置，**尚未开始翻译
的文件**会使用新设置；已经进入翻译的文件保持启动翻译时的设置，避免同一部影片中途
换模型或换缓存指纹。如果运行中关闭了 AI 翻译，排队等待翻译的文件会标记为“跳过”。

#### API Key 和隐私

- Key 在界面里填写。Windows 上使用 DPAPI 加密后写入 `config.json`；macOS/Linux
  上写入系统钥匙串（Keychain / Secret Service），配置文件里只保存标记。
- 换电脑、换用户或重装系统后，系统凭据可能不存在，需要重新填写 Key；也可以直接
  改用环境变量。
- 也可以留空 Key，改用环境变量；环境变量不会写入配置文件。
- 旧版本留下的明文 Key 会在读取时提示，并在下次保存时自动加密。
- 英文字幕文本会发送到你配置的模型服务。不要把包含敏感内容的字幕交给不可信的服务。
- 程序不会上传 MKV 视频文件，只发送字幕文本。
- 日志不会记录 API Key；请求失败时只记录 HTTP 状态和经过截断的错误信息。

#### 影片说明（人工注解）

每行文件后面有“影片说明”按钮（有内容时显示“编辑”，没有时显示“添加”）。
可以写：

- 片子类型和整体语气，例如“黑色科幻动作片，对白冷峻”
- 剧情梗概和人物关系
- 主要人物的中文译名、昵称、称呼
- 不希望模型意译的专有名词

例如：

```text
科幻动作片。主角 Neo 是黑客，中文名统一用「尼奥」。
Trinity 译「崔妮蒂」，Morpheus 译「墨菲斯」。
对白偏冷峻，不要过度口语化。
```

说明会保存在 MKV 旁边的同名文件：

```text
Movie.mkv
Movie.notes.txt
```

给文件添加说明后，翻译时会把它作为高优先级上下文，传给全片预分析、翻译、
润色和审校。自动预分析仍会运行，但不会与人工说明冲突；人物名和译名以人工说明
为准。也可以提前手工创建 `Movie.notes.txt`，程序在添加文件时会自动读取。

影片说明只在该文件勾选“AI 翻译”时发送给模型；不勾选时即使有说明也不会使用。

#### 从 TMDB 自动获取资料

TMDB 有免费官方 API，能返回中文剧情简介、类型、国家/地区、片长、导演、主演、
评分和 IMDb 链接。使用前先在 [TMDB](https://www.themoviedb.org/settings/api)
免费申请一个 API Key，然后打开“翻译设置 → 影片资料（TMDB）”，填入 Key 或设置
环境变量 `TMDB_API_KEY`。API Key（v3 auth）和 Read Access Token（v4 auth，通常以
`eyJ` 开头）两种都支持。

在“影片说明”编辑器里：

1. “搜索片名”会自动从文件名提取，例如
   `The.Matrix.1999.1080p.BluRay.x264-GROUP` → `The Matrix`。
2. 如果提取不准，可以直接修改搜索框。
3. 点击“获取 TMDB 资料”。
4. 程序会显示匹配到的片名、年份和评分；确认无误后点击“填入说明”。
5. 检查人物译名和剧情，必要时手动修改，再点“保存”。

填入的内容大致是：

```text
【TMDB 资料】《黑客帝国》The Matrix (1999) · 电影 · TMDB 8.2
类型：动作 / 科幻
国家/地区：美国
片长：136 分钟
导演：莉莉·沃卓斯基、拉娜·沃卓斯基
主演：基努·里维斯、劳伦斯·菲什伯恩、凯瑞-安·莫斯、雨果·维文
TMDB 评分：8.2（25000 人评价）
剧情简介：
...
TMDB：https://www.themoviedb.org/movie/603
IMDb：https://www.imdb.com/title/tt0133093/
```

资料不会自动覆盖你已有的说明：第一次会追加；再次获取会替换说明里的
“【TMDB 资料】”段落，保留它前面的手写内容。

注意：

- 自动匹配可能找错片子，尤其是同名、翻拍或剧集；务必先看匹配结果再填入。
- 中文简介缺失时，程序会尝试用英文简介补上。
- 有些网络无法访问 TMDB；此时仍然可以手动写影片说明。
- 只发送片名到 TMDB，不发送字幕或视频文件。
- 本产品使用 TMDB API，但未获得 TMDB 的认可或认证。

#### 术语表

“翻译设置”里可以选择一个可选术语表，格式支持：

```json
[
  {"source": "Neo", "target": "尼奥", "note": "男主角"},
  {"source": "The Matrix", "target": "矩阵"}
]
```

或者每行一条：

```text
Neo = 尼奥
Morpheus = 墨菲斯
```

术语表优先于自动提取的术语；自动术语表只补充用户没有提供的条目。

#### 翻译输出形式

- **中英同条（默认）**：同一条 SRT cue 内中文在上、英文在下，播放器同时显示。
- **中英分条**：中文和英文各自成条，时间轴相同。
- **仅中文**：只输出翻译后的中文字幕。

### 构建

需要 Rust 1.95 或更新版本，界面使用 Slint 1.19。

- **Windows**：需要 MSVC 工具链和 Visual Studio C++ Build Tools。
- **macOS**：需要 Xcode Command Line Tools。
- **Linux**：需要 `pkg-config`、`libfontconfig1-dev`、`libxkbcommon-dev` 以及
  Wayland/X11 开发包；不同发行版的包名略有差异。

```bash
cargo build --release
```

生成的程序位于 `target/release/`（Windows 为 `get-srt-gui.exe`，macOS/Linux 为
`get-srt-gui`）。macOS 打包成 `.app`、Linux 生成 AppImage/deb 尚未提供脚本。

exe 图标由 `build.rs` 在 Windows 构建时嵌入，资源定义在 `assets/app.rc`，
图案源文件为 `assets/make_icon.py`。

首次构建会下载新增依赖并自动更新 `Cargo.lock`；不需要使用 `--locked`。

### 一键构建（Makefile）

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

### 配置文件

- **Windows**：`config.json` 位于 exe 同目录，保持便携；把 exe 和 `config.json`
  一起移动即可保留配置。
- **macOS**：`~/Library/Application Support/get-srt-gui/config.json`。
- **Linux**：`$XDG_CONFIG_HOME/get-srt-gui/config.json`，默认是
  `~/.config/get-srt-gui/config.json`。

Windows 上 `translation.api_key` 和 `metadata.tmdb_api_key` 保存为 DPAPI 密文，
格式类似 `dpapi:v1:...`。macOS/Linux 上密钥写入系统钥匙串，配置文件里只保存
`keyring:v1` 标记。系统钥匙串不可用时，程序会退回本地混淆保存并在日志里警告；
此时建议把 Key 留空，改用 `translation.api_key_env` 和
`metadata.tmdb_api_key_env` 环境变量。

保存后的 `api_key` / `tmdb_api_key` 字段会是密文，不要手动编辑；在界面里重新
填写并保存即可。

一个启用了 DeepSeek 翻译的配置示例：

```json
{
  "version": 1,
  "mkvtoolnix_dir": "C:\\Program Files\\MKVToolNix",
  "translation": {
    "enabled": true,
    "provider": "deepseek",
    "base_url": "https://api.deepseek.com/v1",
    "model": "deepseek-chat",
    "api_key": "",
    "api_key_env": "DEEPSEEK_API_KEY",
    "target_language": "简体中文",
    "output_mode": "bilingual_same_cue",
    "auto_glossary": true,
    "polish": true,
    "review": true
  },
  "metadata": {
    "tmdb_api_key": "",
    "tmdb_api_key_env": "TMDB_API_KEY"
  }
}
```

### 日志与故障排查

程序会把启动信息、MKVToolNix 检测结果、每个文件的处理结果和错误写入 exe
同目录的 `logs\YYYY-MM-DD.log`，每天一个文件，按文件名日期排序。如果 exe 目录
不可写，会改用 `%TEMP%\get-srt-gui\logs`。启动时以及跨天时会自动删除 3 天前的
日志。单日日志超过 4 MB 时，会在下次打开该日期文件时轮换为
`YYYY-MM-DD.log.old`，同样按日期清理。工具设置窗口中可以直接打开当天日志文件。

处理失败时，列表的状态列会显示“失败：原因”，底部状态栏会保留最近一条
失败原因；把鼠标移到状态文字上可以看到完整错误。底部、工具设置和翻译设置
窗口中的“打开日志”按钮可以查看完整的命令输出和模型请求错误。

翻译日志会记录每批的进度、重试原因、HTTP 状态和模型 token 用量，但不会记录
API Key。二次润色或审校失败时会保留原译文，并在文件的警告提示中说明原因。

如果双击后没有窗口，先查看该日志；启动失败时程序也会弹出错误框并给出日志路径。

### 网络盘和可移动磁盘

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

### 字幕限制

只支持文本字幕。PGS、VobSub 等图形字幕不会转换成 SRT，会显示明确错误。
当前不做 OCR，也不会修改原 MKV 或重新封装字幕。

AI 翻译只在英文字幕轨道存在时工作；图形字幕、无法解析的编码或没有英文轨道时会
明确失败。翻译不会改变原时间轴，也不会合并、拆分或删除 cue。模型偶尔会漏译或
误译；默认开启的审校只能降低概率，不能保证百分之百准确，重要内容请人工复核。

如果字幕轨道标成 UTF-8 但实际是 GBK/ANSI，程序会尝试按 GB18030 解码；
不是中文的遗留编码（例如 Big5）可能仍会出现乱码，日志中会有对应警告。

### 测试

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
```

MKV 集成测试会在本机找到 MKVToolNix 时生成临时 MKV，验证真实的扫描、导出和
中英文字幕分条输出流程；翻译集成测试会用本机假模型服务验证“英文字幕 → 翻译 →
同条双语 SRT”的完整流程，不需要真实 API Key。
