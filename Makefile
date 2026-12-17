# jellyfs build helpers. `make help` lists the targets.

CARGO   ?= cargo
PREFIX  ?= /usr/local
BINDIR  ?= $(PREFIX)/bin
DOCDIR  ?= $(PREFIX)/share/doc/jellyfs
DESTDIR ?=

BIN := target/release/jellyfs

# Windows cross-build with llvm-mingw (no Microsoft SDK needed). Releases are
# built for x86_64-pc-windows-msvc by GitHub Actions; this target is for local
# builds and checks.
WIN_TARGET := x86_64-pc-windows-gnullvm
WIN_EXE    := target/$(WIN_TARGET)/release/jellyfs.exe
LLVM_MINGW ?= /opt/llvm-mingw/llvm-mingw-ucrt
WIN_ENV    := PATH="$(LLVM_MINGW)/bin:$$PATH" \
	CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER=x86_64-w64-mingw32-clang \
	CC_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang \
	AR_x86_64_pc_windows_gnullvm=llvm-ar \
	BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_gnullvm="--sysroot=$(LLVM_MINGW)/generic-w64-mingw32 -I$(LLVM_MINGW)/generic-w64-mingw32/include"

.PHONY: all build debug test e2e fmt fmt-check clippy lint check install uninstall package archinstall warn-uncommitted windows-setup windows windows-lint windows-test clean fclean help

all: build ## Build the release binary (default)

build: ## Build the release binary
	$(CARGO) build --release

debug: ## Build the debug binary
	$(CARGO) build

test: ## Run unit and integration tests
	$(CARGO) test

e2e: ## Run the end-to-end FUSE tests (needs /dev/fuse and fusermount3)
	$(CARGO) test --features e2e --test e2e

fmt: ## Format the code
	$(CARGO) fmt

fmt-check: ## Check formatting
	$(CARGO) fmt --check

clippy: ## Lint, warnings as errors
	$(CARGO) clippy --all-targets -- -D warnings

lint: fmt-check clippy ## Formatting and lint checks

check: lint test ## Every gate a commit must pass: fmt, clippy, tests

install: build ## Install the binary and README under $(DESTDIR)$(PREFIX)
	install -Dm755 $(BIN) "$(DESTDIR)$(BINDIR)/jellyfs"
	install -Dm644 README.md "$(DESTDIR)$(DOCDIR)/README.md"

uninstall: ## Remove what `install` installed
	rm -f "$(DESTDIR)$(BINDIR)/jellyfs" "$(DESTDIR)$(DOCDIR)/README.md"
	-rmdir "$(DESTDIR)$(DOCDIR)" 2>/dev/null

# makepkg builds the checkout's HEAD commit (uncommitted changes are left out),
# from a copy of the PKGBUILD in target/makepkg: its clones, build tree and
# package go there, and its pkgver rewrite does not touch the tracked PKGBUILD.
MAKEPKG_DIR := target/makepkg
MAKEPKG_LOCAL = mkdir -p $(MAKEPKG_DIR) && \
	cp packaging/archlinux/PKGBUILD $(MAKEPKG_DIR)/ && \
	cd $(MAKEPKG_DIR) && \
	JELLYFS_GIT_SOURCE="git+file://$(CURDIR)\#commit=$$(git rev-parse HEAD)" \
	makepkg

warn-uncommitted:
	@git diff --quiet HEAD -- . ':!packaging/archlinux/PKGBUILD' || \
		echo "warning: uncommitted changes are not packaged, only HEAD ($$(git rev-parse --short HEAD))"

package: warn-uncommitted ## Build the Arch Linux package from this checkout's HEAD
	$(MAKEPKG_LOCAL) -f

archinstall: warn-uncommitted ## Build the Arch package from this checkout's HEAD and install it (sudo)
	$(MAKEPKG_LOCAL) -sif

windows-setup: ## Add rustup's Windows target (llvm-mingw must be in $(LLVM_MINGW))
	rustup target add $(WIN_TARGET)

windows: windows-setup ## Cross-build the static jellyfs.exe with llvm-mingw
	$(WIN_ENV) $(CARGO) build --release --locked --target $(WIN_TARGET)
	@echo "built $(WIN_EXE)"

windows-test: windows-setup ## Run the unit and integration tests of the Windows build under Wine
	$(WIN_ENV) CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_RUNNER=wine $(CARGO) test --locked --target $(WIN_TARGET)

windows-lint: windows-setup ## Lint the Windows build, warnings as errors
	$(WIN_ENV) $(CARGO) clippy --all-targets --features e2e --target $(WIN_TARGET) -- -D warnings

clean: ## Remove jellyfs's own build outputs, keep the compiled dependencies
	$(CARGO) clean --package jellyfs
	$(CARGO) clean --package jellyfs --release

fclean: ## Remove every build output, dependencies included, and makepkg's files
	$(CARGO) clean
	cd packaging/archlinux && rm -rf src pkg jellyfs *.pkg.tar*

help: ## List the targets
	@grep -E '^[a-z0-9-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  %-14s %s\n", $$1, $$2}'
