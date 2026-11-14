# One-command helpers for the desktop build.
# Requires GNU make (make on MSYS2/Git Bash, or mingw32-make on Windows).

CARGO ?= cargo

EXE :=
ifeq ($(OS),Windows_NT)
EXE := .exe
endif

DEBUG_BIN   := target/debug/get-srt-gui$(EXE)
RELEASE_BIN := target/release/get-srt-gui$(EXE)
RELEASE_LOG := target/release/logs
DEBUG_LOG   := target/debug/logs

.DEFAULT_GOAL := release
.PHONY: all build release run run-debug test test-release lint fmt fmt-check check clean distclean rebuild info open-log open-debug-log help

all: release

# Build the portable release exe used for normal use.
release:
	$(CARGO) build --release
	@echo "Built: $(RELEASE_BIN)"

# Debug build (keeps a console window, useful for diagnostics).
build:
	$(CARGO) build
	@echo "Built: $(DEBUG_BIN)"

# Build and run the release exe.
run:
	$(CARGO) run --release

# Build and run the debug exe (console stays visible).
run-debug:
	$(CARGO) run

test:
	$(CARGO) test

test-release:
	$(CARGO) test --release

lint:
	$(CARGO) clippy --all-targets -- -D warnings

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

# Everything CI would run, sequentially.
check:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --all-targets -- -D warnings
	$(CARGO) test
	@echo "All checks passed."

# Remove only this project's artifacts; compiled dependencies stay in target/.
clean:
	$(CARGO) clean -p get-srt-gui

# Remove the whole target/ directory. Dependencies must be recompiled, but
# downloaded crate sources in ~/.cargo/registry are still kept by Cargo.
distclean:
	$(CARGO) clean

rebuild: clean
	$(CARGO) build --release
	@echo "Rebuilt: $(RELEASE_BIN)"

info:
	@rustc -Vv
	@$(CARGO) -V
	@echo "Release binary: $(RELEASE_BIN)"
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
	@echo "  release          Build release exe (default)"
	@echo "  build            Build debug exe"
	@echo "  run              Build and run release exe"
	@echo "  run-debug        Build and run debug exe"
	@echo "  test             Run all tests"
	@echo "  test-release     Run tests with release optimizations"
	@echo "  lint             Run clippy with warnings as errors"
	@echo "  fmt              Format the source code"
	@echo "  fmt-check        Check formatting without changing files"
	@echo "  check            fmt-check + clippy + test"
	@echo "  clean            Remove this project's artifacts (keeps dependencies)"
	@echo "  distclean        Remove the whole target directory"
	@echo "  rebuild          clean + release build"
	@echo "  info             Show toolchain versions and paths"
	@echo "  open-log         Open the newest release log"
	@echo "  open-debug-log   Open the newest debug log"
