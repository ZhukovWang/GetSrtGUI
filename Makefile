# One-command helpers for the desktop build.
# Requires GNU make (make on MSYS2/Git Bash, or mingw32-make on Windows).

CARGO ?= cargo

EXE :=
ifeq ($(OS),Windows_NT)
EXE := .exe
endif

DIST_DIR    := dist
DEBUG_BIN   := target/debug/get-srt-gui$(EXE)
RELEASE_BIN := target/release/get-srt-gui$(EXE)
DIST_BIN    := $(DIST_DIR)/get-srt-gui$(EXE)
RELEASE_LOG := target/release/logs
DEBUG_LOG   := target/debug/logs

.DEFAULT_GOAL := release
.PHONY: all build release run run-debug test test-release lint fmt fmt-check check prune dist preview clean distclean rebuild info open-log open-debug-log help

all: release

# Build the release exe, copy it to dist/, then prune regenerable caches.
release:
	$(CARGO) build --release
	@$(MAKE) --no-print-directory dist prune
	@echo "Built: $(DIST_BIN)"

# Copy the release exe into dist/ for easy pickup.
dist:
ifeq ($(OS),Windows_NT)
	@powershell -NoProfile -ExecutionPolicy Bypass -File scripts/windows.ps1 -Action dist -Source $(RELEASE_BIN) -Dest $(DIST_BIN)
else
	@mkdir -p $(DIST_DIR)
	@cp -f $(RELEASE_BIN) $(DIST_BIN)
	@echo "Copied: $(DIST_BIN)"
endif

# Debug build (keeps a console window, useful for diagnostics).
build:
	$(CARGO) build
	@$(MAKE) --no-print-directory prune
	@echo "Built: $(DEBUG_BIN)"

# Build and run the release exe, then copy and prune.
run:
	$(CARGO) run --release
	@$(MAKE) --no-print-directory dist prune

# Build and run the debug exe (console stays visible).
run-debug:
	$(CARGO) run
	@$(MAKE) --no-print-directory prune

# Tests cover lib/bins/tests only; examples/slint_preview.rs stays unbuilt.
test:
	$(CARGO) test --lib --tests
	@$(MAKE) --no-print-directory prune

test-release:
	$(CARGO) test --release --lib --tests
	@$(MAKE) --no-print-directory prune

lint:
	$(CARGO) clippy --lib --bins --tests -- -D warnings
	@$(MAKE) --no-print-directory prune

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

# Everything CI would run, sequentially.
check: fmt-check lint test
	@echo "All checks passed."

# Run the Slint preview example on demand, then remove its 400 MB artifact.
preview:
	$(CARGO) run --example slint_preview
	@$(MAKE) --no-print-directory prune

# Remove incremental caches, example binaries, pdb files and stale copies of
# this project's own binaries. Dependency artifacts are kept so the next build
# stays incremental; use distclean after upgrading dependencies.
prune:
ifeq ($(OS),Windows_NT)
	@powershell -NoProfile -ExecutionPolicy Bypass -File scripts/windows.ps1 -Action prune
else
	@rm -rf target/*/incremental target/*/examples
	@find target -type f -name '*.pdb' -delete 2>/dev/null || true
	@for dir in target/*/deps; do \
		[ -d "$$dir" ] || continue; \
		for stem in get_srt_gui pipeline_integration; do \
			ls -1t "$$dir"/$$stem-* 2>/dev/null | grep -E "/$$stem-[0-9a-f]+$$" | tail -n +2 | while IFS= read -r stale; do rm -f -- "$$stale"; done; \
		done; \
	done
	@echo "Pruned intermediate artifacts."
endif

# Remove only this project's artifacts; compiled dependencies stay in target/.
clean:
	$(CARGO) clean -p get-srt-gui

# Remove target/ and dist/. Run after upgrading dependencies (for example
# Slint 1.18 -> 1.19): Cargo never deletes old dependency versions by itself.
distclean:
	$(CARGO) clean
ifeq ($(OS),Windows_NT)
	@powershell -NoProfile -ExecutionPolicy Bypass -File scripts/windows.ps1 -Action distclean
else
	@rm -rf $(DIST_DIR)
endif

rebuild: clean
	$(CARGO) build --release
	@$(MAKE) --no-print-directory dist prune
	@echo "Rebuilt: $(DIST_BIN)"

info:
	@rustc -Vv
	@$(CARGO) -V
	@echo "Release binary: $(RELEASE_BIN)"
	@echo "Copied binary:  $(DIST_BIN)"
	@echo "Release log dir: $(RELEASE_LOG)"

ifeq ($(OS),Windows_NT)
WIN_RELEASE_LOG := $(subst /,\,$(RELEASE_LOG))
WIN_DEBUG_LOG   := $(subst /,\,$(DEBUG_LOG))
open-log:
	@powershell -NoProfile -Command "$$log = Get-ChildItem '$(WIN_RELEASE_LOG)' -Filter *.log -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1; if ($$log) { Start-Process notepad.exe -ArgumentList $$log.FullName } else { Write-Host 'Log not found in $(WIN_RELEASE_LOG)' }"
open-debug-log:
	@powershell -NoProfile -Command "$$log = Get-ChildItem '$(WIN_DEBUG_LOG)' -Filter *.log -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1; if ($$log) { Start-Process notepad.exe -ArgumentList $$log.FullName } else { Write-Host 'Log not found in $(WIN_DEBUG_LOG)' }"
else
open-log:
	@log=$$(ls -t "$(RELEASE_LOG)"/*.log 2>/dev/null | head -n 1); if [ -n "$$log" ]; then xdg-open "$$log"; else echo "Log not found in $(RELEASE_LOG)"; fi
open-debug-log:
	@log=$$(ls -t "$(DEBUG_LOG)"/*.log 2>/dev/null | head -n 1); if [ -n "$$log" ]; then xdg-open "$$log"; else echo "Log not found in $(DEBUG_LOG)"; fi
endif

help:
	@echo "Usage: make [target]"
	@echo ""
	@echo "  release          Build release exe, copy to dist/, then prune"
	@echo "  build            Build debug exe"
	@echo "  run              Build and run release exe"
	@echo "  run-debug        Build and run debug exe"
	@echo "  test             Run unit and integration tests"
	@echo "  test-release     Run tests with release optimizations"
	@echo "  lint             Run clippy with warnings as errors"
	@echo "  fmt              Format the source code"
	@echo "  fmt-check        Check formatting without changing files"
	@echo "  check            fmt-check + clippy + test"
	@echo "  preview          Run the Slint preview example"
	@echo "  prune            Remove caches and stale binaries (keeps dependencies)"
	@echo "  clean            Remove this project's artifacts (keeps dependencies)"
	@echo "  distclean        Remove target/ and dist/ (run after dependency upgrades)"
	@echo "  rebuild          clean + release build"
	@echo "  info             Show toolchain versions and paths"
	@echo "  open-log         Open the newest release log"
	@echo "  open-debug-log   Open the newest debug log"
