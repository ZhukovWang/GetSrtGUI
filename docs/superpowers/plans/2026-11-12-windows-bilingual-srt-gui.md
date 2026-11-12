# Windows 双语 SRT GUI Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a portable Windows Rust GUI that scans MKV subtitle tracks, extracts Chinese and English text subtitles, and writes one bilingual SRT per input file.

**Architecture:** An `eframe/egui` desktop application owns only UI state. A background job thread invokes MKVToolNix through a small process wrapper, while pure modules parse track metadata, normalize subtitle cues, align Chinese and English cues, and write output atomically.

**Tech Stack:** Rust 1.99 MSVC, `eframe`/`egui`, `serde`/`serde_json`, `rfd`, `anyhow`, `tempfile` for tests.

**Spec:** `docs/superpowers/specs/2026-11-12-windows-bilingual-srt-gui-design.md`

## Global Constraints

- Target Windows x86_64 with the MSVC toolchain.
- Runtime tools are `mkvmerge.exe` and `mkvextract.exe`; do not depend on Python, Bash, WSL, mediainfo, jq, parallel, or ffmpeg.
- Config is always `<exe-dir>/config.json`; never write to `%APPDATA%`, the user profile, or the registry.
- Missing or invalid custom tool configuration falls back only to `PATH` and standard MKVToolNix install directories.
- Use argument arrays for subprocesses; never build `cmd.exe` or PowerShell command strings.
- Support `S_TEXT/UTF8`, `S_TEXT/ASS`, and `S_TEXT/SSA`; reject image subtitle codecs with a clear message.
- Default output is `<source-stem>.zh-en.srt` next to the source; never overwrite an existing output.
- Bilingual cue order is Chinese first, English second, using the matched Chinese cue's time range.
- Keep unmatched Chinese and English cues instead of silently dropping them.
- The workspace currently has no Git repository. Do not initialize or commit unless the user asks; use the verification checkpoints in this plan.

## Review Focus

- An MKV with PGS/VobSub subtitle candidates only must fail clearly and must not produce an empty SRT.
- Chinese, English, existing output, config, and executable paths containing spaces or Unicode must work.
- Cue tracks with different numbers of lines or slightly different timing must keep all unmatched text.
- An exe directory that cannot be written must report an error without falling back to another config location.
- MKVToolNix may return exit code 1 for warnings while still emitting valid JSON; metadata output must still be parsed.

---

### Task 1: Cargo Scaffold and Portable Tool Configuration

**Files:**
- Create: `Cargo.toml`
- Create: `src/lib.rs`
- Create: `src/main.rs`
- Create: `src/settings.rs`
- Create: `src/tools.rs`
- Test: unit tests inside `src/settings.rs` and `src/tools.rs`

**Interfaces:**
- Consumes: standard library only.
- Produces:
  - `settings::AppConfig { version: u32, mkvtoolnix_dir: Option<PathBuf> }`
  - `settings::config_path() -> anyhow::Result<PathBuf>`
  - `settings::load_from(path: &Path) -> AppConfig`
  - `settings::save_to(path: &Path, config: &AppConfig) -> anyhow::Result<()>`
  - `tools::ToolPaths { mkvmerge: PathBuf, mkvextract: PathBuf }`
  - `tools::validate_tool_dir(dir: &Path) -> anyhow::Result<ToolPaths>`
  - `tools::discover_tools(custom_dir: Option<&Path>) -> Option<ToolPaths>`

- [x] **Step 1: Create the Cargo project metadata and dependency set**

Create `Cargo.toml` with edition 2024 and dependencies `eframe = "0.37"`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `rfd = "0.15"`, `anyhow = "1"`; add `tempfile = "3"` under dev-dependencies.

- [x] **Step 2: Write failing portable-config tests**

Add tests that:

- Load a temporary JSON file `{"version":1,"mkvtoolnix_dir":"C:/Tools/MKV"}` and assert the path.
- Save then load the same config and assert round-trip equality.
- Corrupt JSON and assert `load_from` returns an empty default without panicking.
- Create a read-only or otherwise unwritable temporary directory and assert `save_to` returns an error containing the target path.

- [x] **Step 3: Run the config tests to verify failure**

Run: `cargo test settings`
Expected: FAIL because the types and functions do not exist.

- [x] **Step 4: Implement `AppConfig`, versioned JSON, and atomic save**

Use `std::env::current_exe()?.parent().join("config.json")`. Serialize to a sibling temporary file and rename it over `config.json`; do not include any fallback path.

- [x] **Step 5: Write failing tool-directory tests**

Add tests that:

- A directory containing both expected executable names is accepted.
- A directory missing `mkvextract.exe` returns an error naming that file.
- A custom directory is returned before any `PATH` lookup.

- [x] **Step 6: Implement tool-directory validation and discovery**

`validate_tool_dir` checks both files and runs `mkvmerge --version` and `mkvextract --version` with `std::process::Command`; return the discovered absolute paths only when both commands start successfully. Discovery order is validated custom directory, executable names found on `PATH`, then the standard MKVToolNix Program Files directories.

- [x] **Step 7: Run focused and full tests**

Run: `cargo test settings`
Run: `cargo test tools`
Expected: PASS.

---

### Task 2: MKV Metadata Parsing and Track Auto-Selection

**Files:**
- Create: `src/metadata.rs`
- Modify: `src/lib.rs`
- Test: unit tests inside `src/metadata.rs`

**Interfaces:**
- Consumes: JSON produced by `mkvmerge -J`.
- Produces:
  - `metadata::MkvMetadata { tracks: Vec<MkvTrack> }`
  - `metadata::MkvTrack { id: u64, track_type: String, codec: String, properties: TrackProperties }`
  - `metadata::TrackProperties { language: Option<String>, language_ietf: Option<String>, track_name: Option<String>, default_track: bool, forced_track: bool }`
  - `metadata::parse_metadata(bytes: &[u8]) -> anyhow::Result<MkvMetadata>`
  - `metadata::subtitle_tracks(&MkvMetadata) -> Vec<&MkvTrack>`
  - `metadata::suggest_tracks(&MkvMetadata) -> TrackSuggestion`
  - `metadata::TrackSuggestion { chinese: Option<u64>, english: Option<u64>, needs_confirmation: bool, warnings: Vec<String> }`
  - `metadata::is_supported_text_codec(codec: &str) -> bool`

**Tests:**
- Parse an mkvmerge-like JSON object with extra unknown fields.
- Select `zh-Hans`/简体 despite an English named track appearing later.
- Select `en`/English and deprioritize SDH when a normal English track exists.
- Reject PGS as a text candidate and emit a warning when only image subtitles exist.
- Treat `language=zh` plus `track_name=繁体` as not Simplified.
- Accept MKVToolNix JSON even when the process exits with warning code 1, tested at the caller boundary.

- [x] **Step 1: Write the failing parsing and selection tests listed above**

Use inline JSON fixtures and assert exact selected track IDs.

- [x] **Step 2: Run the metadata tests to verify failure**

Run: `cargo test metadata`
Expected: FAIL because `metadata` does not exist.

- [x] **Step 3: Implement serde models and subtitle filtering**

Use `#[serde(default)]` so missing property fields do not invalidate the whole file. Normalize language and track-name values to lowercase for comparisons.

- [x] **Step 4: Implement candidate scoring**

Give matching language plus matching name highest priority, language-only next, and name-only lower. Apply negative scores for Traditional Chinese, SDH/CC, and forced/signs. Mark the result `needs_confirmation` when either side is missing or the best candidate is ambiguous.

- [x] **Step 5: Run metadata tests**

Run: `cargo test metadata`
Expected: PASS.

---

### Task 3: SRT and ASS Cue Parsing

**Files:**
- Create: `src/subtitle/mod.rs`
- Create: `src/subtitle/srt.rs`
- Create: `src/subtitle/ass.rs`
- Modify: `src/lib.rs`
- Test: unit tests inside the subtitle modules

**Interfaces:**
- Consumes: UTF-8 subtitle strings from extracted text tracks.
- Produces:
  - `subtitle::Cue { start_ms: u64, end_ms: u64, lines: Vec<String> }`
  - `subtitle::srt::parse(input: &str) -> anyhow::Result<Vec<Cue>>`
  - `subtitle::srt::write(cues: &[Cue]) -> String`
  - `subtitle::ass::parse(input: &str) -> anyhow::Result<Vec<Cue>>`

**Tests:**
- SRT round-trip with Chinese and multiple text lines.
- SRT input with CRLF and a UTF-8 BOM.
- Invalid SRT cue reports an error instead of being skipped silently.
- ASS dialogue `0:00:01.23,0:00:03.45` converts to `1230..3450` milliseconds.
- ASS `\N` becomes a newline and `{\i1}` style tags are removed.

- [x] **Step 1: Write the failing SRT tests**

Add the round-trip, BOM/CRLF, malformed-cue, and multi-line cases.

- [x] **Step 2: Run the SRT tests to verify failure**

Run: `cargo test subtitle::srt`
Expected: FAIL because the SRT parser does not exist.

- [x] **Step 3: Implement timestamp formatting/parsing and the SRT parser**

Strip one leading BOM, normalize CRLF, accept blank lines between blocks, preserve non-empty text lines, and require `start_ms < end_ms`.

- [x] **Step 4: Write the failing ASS tests**

Add a minimal `[Events]` section with `Format` and two `Dialogue:` rows.

- [x] **Step 5: Implement ASS Dialogue parsing**

Resolve columns from the `Format:` line, parse comma-separated fields while allowing commas in the text field, remove `{...}` override blocks, and translate `\N`/`\n` to line breaks.

- [x] **Step 6: Run subtitle parser tests**

Run: `cargo test subtitle`
Expected: PASS.

---

### Task 4: Bilingual Alignment and Atomic SRT Output

**Files:**
- Create: `src/subtitle/merge.rs`
- Create: `src/output.rs`
- Modify: `src/subtitle/mod.rs`
- Test: unit tests inside both modules

**Interfaces:**
- Consumes: `subtitle::Cue`.
- Produces:
  - `subtitle::merge::merge_bilingual(chinese: &[Cue], english: &[Cue]) -> MergeResult`
  - `subtitle::merge::MergeResult { cues: Vec<Cue>, matched: usize, chinese_only: usize, english_only: usize }`
  - `output::output_path(source: &Path) -> PathBuf`
  - `output::write_new_atomic(target: &Path, contents: &str) -> anyhow::Result<()>`

**Tests:**
- Equal-timestamp cues become Chinese text followed by English text.
- Partially overlapping cues match one-to-one.
- An unmatched Chinese cue and an unmatched English cue both remain.
- Two English cues overlapping one Chinese cue do not duplicate the same English cue.
- Output starts at index 1 and is ordered by start time.
- Existing target returns an error and remains byte-for-byte unchanged.
- A successful write leaves no temporary sibling file.

- [x] **Step 1: Write the failing merge tests**

Assert exact merged text, cue count, matching counts, and chronological order.

- [x] **Step 2: Run the merge tests to verify failure**

Run: `cargo test subtitle::merge`
Expected: FAIL because the merge module does not exist.

- [x] **Step 3: Implement overlap scoring and greedy one-to-one matching**

Score candidate pairs by overlap duration divided by the shorter cue duration, then subtract normalized start-time distance as a tie-breaker. Match highest scores first and consume each cue at most once. Use the Chinese cue interval for matched output.

- [x] **Step 4: Write the failing output-safety tests**

Use `tempfile::tempdir()` and assert existing files are rejected, final content is exact, and temporary files are absent after success.

- [x] **Step 5: Implement atomic create-new output**

Write to a unique sibling temporary file, flush it, then use `std::fs::hard_link`/rename semantics that cannot replace an existing target. Return an error naming the target on collision.

- [x] **Step 6: Run merge and output tests**

Run: `cargo test subtitle::merge output`
Expected: PASS.

---

### Task 5: MKV Extraction and Batch Job Pipeline

**Files:**
- Create: `src/pipeline.rs`
- Create: `src/jobs.rs`
- Modify: `src/lib.rs`
- Test: unit tests inside `pipeline.rs`; integration test `tests/pipeline_integration.rs`

**Interfaces:**
- Consumes: `ToolPaths`, `MkvMetadata`, track IDs, subtitle parsers, merge, and output functions.
- Produces:
  - `pipeline::scan_file(tools: &ToolPaths, path: &Path) -> anyhow::Result<MkvMetadata>`
  - `pipeline::process_file(tools: &ToolPaths, path: &Path, chinese_id: u64, english_id: u64) -> anyhow::Result<ProcessReport>`
  - `pipeline::ProcessReport { output: PathBuf, matched: usize, chinese_only: usize, english_only: usize }`
  - `jobs::JobRequest { source: PathBuf, chinese_id: u64, english_id: u64 }`
  - `jobs::JobEvent::{Started, Finished, Failed, Cancelled}`
  - `jobs::spawn(tools: ToolPaths, requests: Vec<JobRequest>, cancel: Arc<AtomicBool>) -> Receiver<JobEvent>`

- [x] **Step 1: Write failing pipeline tests using a temporary fake MKV**

Create a small fixture MKV during the test when `mkvmerge` is available; otherwise assert the test reports a skipped environment rather than passing a fake success. Cover successful bilingual output and missing output collision.

- [x] **Step 2: Run the pipeline test to verify failure**

Run: `cargo test --test pipeline_integration`
Expected: FAIL because the pipeline does not exist.

- [x] **Step 3: Implement metadata and extraction commands**

Run `mkvmerge -J <path>` and accept success plus warning exit code 1 if stdout parses as JSON. Run `mkvextract <path> tracks <zh-id>:<temp.srt> <en-id>:<temp.ass-or-srt>` in a per-file temporary directory. Choose the temporary extension from each track's codec.

- [x] **Step 4: Implement parsing, merging, and output**

Read each extracted file as UTF-8, choose the SRT or ASS parser from the track codec, merge cues, write SRT text, then call `write_new_atomic` at `output_path`.

- [x] **Step 5: Implement the background job loop**

Process requests sequentially in a spawned thread. Check the atomic cancel flag before each file and between external commands. Always send one terminal event per started job and clean up the per-file temporary directory.

- [ ] **Step 6: Run pipeline and job tests**

Run: `cargo test pipeline`
Run: `cargo test jobs`
Run: `cargo test --test pipeline_integration`
Expected: PASS, with the MKV integration case skipped only when MKVToolNix is unavailable.

---

### Task 6: Simple egui Interface and Release Build

**Files:**
- Create: `src/app.rs`
- Modify: `src/main.rs`
- Modify: `src/lib.rs`
- Create: `README.md`
- Test: unit tests inside `src/app.rs`; UI state tests without launching a window

**Interfaces:**
- Consumes: Tasks 1-5.
- Produces:
  - `app::AppState::load() -> AppState`
  - `AppState` fields for rows, selected tracks, tool settings, progress, cancellation, and last status.
  - `AppState::add_paths(&mut self, paths: &[PathBuf])`
  - `AppState::start_jobs(&mut self, ctx: &egui::Context)`
  - `AppState::handle_events(&mut self)`

**Tests:**
- Adding a directory adds only first-level `.mkv` files.
- Adding the same path twice does not duplicate a row.
- An invalid tool directory cannot be saved and leaves the previous config intact.
- A row whose tool scan failed can be rescanned after tools become valid.

**UI behavior:**
- One main window: add files, add folder, tool settings, start/cancel, file table, progress, status.
- Track dropdowns display label, language, codec, and ID.
- Configure `egui::FontDefinitions` from a Windows system CJK font before the first frame.
- Keep the job receiver and event processing on the UI thread.
- Disable start while running; report aggregate successes, skips, and failures.

- [x] **Step 1: Write failing app-state tests**

Use temporary directories containing dummy `.mkv`, `.mp4`, and nested `.mkv` files; assert only immediate MKV files are added.

- [x] **Step 2: Run app-state tests to verify failure**

Run: `cargo test app`
Expected: FAIL because `AppState` does not exist.

- [x] **Step 3: Implement UI state and event handling without drawing**

Keep scanning and processing outside the UI thread. Store a request ID per row so asynchronous results cannot update the wrong file.

- [x] **Step 4: Implement the single-window egui layout**

Use a compact top bar, a striped table-like list, per-row error text, one progress bar, and a settings window. Add no settings beyond the MKVToolNix directory.

- [x] **Step 5: Add Windows system CJK font loading and project README**

Load the first available Windows CJK font and document the build command, runtime dependency on MKVToolNix, portable `config.json` behavior, supported text subtitle codecs, and the PGS limitation.

- [x] **Step 6: Run formatting, linting, and all tests**

Run: `cargo fmt --check`
Run: `cargo clippy --all-targets -- -D warnings`
Run: `cargo test`
Expected: all commands exit 0.

- [x] **Step 7: Build and launch the release executable**

Run: `cargo build --release`
Run: `cargo run --release`
Expected: the GUI opens without opening a console window; the app writes only `<exe-dir>/config.json` when settings are saved.

---

## Final Verification

- [x] Run `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
- [x] Build `target/release/get-srt-gui.exe`.
- [x] Place MKV files with spaces and Chinese names in a temporary directory.
- [x] Generate a bilingual SRT and validate numbering, timestamps, Chinese-first text, and UTF-8 output.
- [x] Start with no saved tool path, configure MKVToolNix through the GUI, and confirm existing files rescan immediately.
- [x] Verify configuration location derives from the executable directory and round-trips portable JSON.
