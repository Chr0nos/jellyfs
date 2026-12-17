# jellyfs build helpers. `make help` lists the targets.

CARGO   ?= cargo
PREFIX  ?= /usr/local
BINDIR  ?= $(PREFIX)/bin
DOCDIR  ?= $(PREFIX)/share/doc/jellyfs
DESTDIR ?=

BIN := target/release/jellyfs

.PHONY: all build debug test e2e fmt fmt-check clippy lint check install uninstall package archinstall clean fclean help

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

clean: ## Remove jellyfs's own build outputs, keep the compiled dependencies
	$(CARGO) clean --package jellyfs
	$(CARGO) clean --package jellyfs --release

fclean: ## Remove every build output, dependencies included, and makepkg's files
	$(CARGO) clean
	cd packaging/archlinux && rm -rf src pkg jellyfs *.pkg.tar*

help: ## List the targets
	@grep -E '^[a-z0-9-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  %-12s %s\n", $$1, $$2}'
