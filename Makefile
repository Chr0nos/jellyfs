# jellyfs build helpers. `make help` lists the targets.

CARGO   ?= cargo
PREFIX  ?= /usr/local
BINDIR  ?= $(PREFIX)/bin
DOCDIR  ?= $(PREFIX)/share/doc/jellyfs
DESTDIR ?=

BIN := target/release/jellyfs

# Windows cross-build: the same MSVC target as the release workflow.
WIN_TARGET := x86_64-pc-windows-msvc
WIN_EXE    := target/$(WIN_TARGET)/release/jellyfs.exe

.PHONY: all build debug test e2e fmt fmt-check clippy lint check install uninstall package archinstall windows-setup windows windows-lint clean fclean help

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

package: ## Build the Arch Linux package (packaging/archlinux)
	cd packaging/archlinux && makepkg -f

archinstall: ## Build the Arch Linux package and install it with pacman (asks for sudo)
	cd packaging/archlinux && makepkg -sif

windows-setup: ## Install what the Windows targets need: rustup's MSVC target and cargo-xwin
	rustup target add $(WIN_TARGET)
	$(CARGO) install --locked cargo-xwin

windows: ## Cross-build the static jellyfs.exe (the first run downloads Microsoft's CRT and SDK)
	$(CARGO) xwin build --release --locked --target $(WIN_TARGET)
	@echo "built $(WIN_EXE)"

windows-lint: ## Lint the Windows build, warnings as errors
	$(CARGO) xwin clippy --all-targets --features e2e --target $(WIN_TARGET) -- -D warnings

clean: ## Remove jellyfs's own build outputs, keep the compiled dependencies
	$(CARGO) clean --package jellyfs
	$(CARGO) clean --package jellyfs --release

fclean: ## Remove every build output, dependencies included, and makepkg's files
	$(CARGO) clean
	cd packaging/archlinux && rm -rf src pkg jellyfs *.pkg.tar*

help: ## List the targets
	@grep -E '^[a-z0-9-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  %-14s %s\n", $$1, $$2}'
