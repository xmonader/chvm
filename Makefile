MUSL_TARGET := x86_64-unknown-linux-musl
TARGET_DIR := $(or $(CARGO_TARGET_DIR),target)
BIN_DIR := $(TARGET_DIR)/$(MUSL_TARGET)/release

# Where `make install` puts things. DESTDIR stages the same layout elsewhere,
# for packaging.
PREFIX ?= /usr/local
DESTDIR ?=
bindir := $(DESTDIR)$(PREFIX)/bin
completiondir := $(DESTDIR)$(PREFIX)/share/bash-completion/completions

# Detect if we need sudo/doas
SUDO ?= $(shell if [ "$$(id -u)" -ne 0 ]; then \
            if command -v doas >/dev/null 2>&1; then echo "doas"; \
            elif command -v sudo >/dev/null 2>&1; then echo "sudo"; \
            fi; \
        fi)
# Staging needs no privileges.
INSTALL_SUDO = $(if $(DESTDIR),,$(SUDO))

SHELL_SCRIPTS = $(wildcard tests/*.sh scripts/*.sh scripts/*.bash dockers/*.sh dockers/*/*.sh)

.PHONY: all build build-debug release dist test unit-test integration-test check fmt fmt-check clippy lint \
       shellcheck audit deny ci clean \
       install install-user install-doas-completion uninstall uninstall-user not-elevated completions doctor prune \
       docker-build docker-build-alpine docker-build-ubuntu docker-build-nginx docker-build-redis docker-build-ssh

# Default target
all: build

# Build all binaries statically linked with musl. Run as root, chvm refuses a
# chvm-init that others can write to, which is what cargo leaves with umask 002.
build:
	cargo build --workspace --release --target $(MUSL_TARGET)
	chmod go-w $(BIN_DIR)/chvm $(BIN_DIR)/chvm-init

# Build debug binaries (also statically linked)
build-debug:
	cargo build --workspace --target $(MUSL_TARGET)

# Alias for build
release: build

# Build the release tarball and its checksum in dist/
dist:
	bash scripts/package-release.sh

# Run unit tests
unit-test:
	cargo test --workspace

# Run integration tests. Builds as you, then elevates itself (needs root + KVM).
# Select suites with: make integration-test SUITES="04 21"
integration-test:
	bash tests/run_tests.sh $(SUITES)

# Run all tests: unit + integration
test: unit-test integration-test

# Run cargo check (fast compile check)
check:
	cargo check --workspace

# Format code
fmt:
	cargo fmt --all

# Format check (CI)
fmt-check:
	cargo fmt --all -- --check

# Run clippy lints
clippy:
	cargo clippy --workspace --all-targets -- -D warnings

# Everything that checks the sources without running them
lint: fmt-check clippy

shellcheck:
	shellcheck -x -S warning $(SHELL_SCRIPTS)

# Known vulnerabilities in the locked dependencies (needs cargo-audit)
audit:
	cargo audit

# Licenses, advisories, bans and sources, see deny.toml (needs cargo-deny)
deny:
	cargo deny check

# What has to pass before a merge
ci: lint unit-test build

# --- Installation ---

# Building as root would leave root-owned files in the target directory.
not-elevated:
	@if [ "$$(id -u)" -eq 0 ] && [ -n "$${SUDO_USER:-}$${DOAS_USER:-}" ]; then \
	    echo "Run make as your own user: it builds as you and elevates only to copy files." >&2; exit 1; \
	fi

completions: build
	PATH="$(abspath $(BIN_DIR)):$$PATH" COMPLETE=bash chvm > $(BIN_DIR)/chvm.bash

# System-wide install, on sudo's secure_path. chvm-init goes next to chvm: that
# is the first place chvm looks, whatever PREFIX is, and it refuses helpers
# that others can write to.
install: not-elevated build completions
	$(INSTALL_SUDO) install -d -m 0755 $(bindir) $(completiondir)
	$(INSTALL_SUDO) install -m 0755 $(BIN_DIR)/chvm $(BIN_DIR)/chvm-init $(bindir)/
	$(INSTALL_SUDO) install -m 0644 $(BIN_DIR)/chvm.bash $(completiondir)/chvm

uninstall:
	$(INSTALL_SUDO) rm -f $(bindir)/chvm $(bindir)/chvm-init $(completiondir)/chvm

# Per-user install. sudo does not search ~/.cargo/bin: use sudo "$$(command -v chvm)".
install-user: not-elevated build completions
	install -D -m 0755 $(BIN_DIR)/chvm "$(HOME)/.cargo/bin/chvm"
	@# `chvm setup` may have given ~/.chvm to root.
	if mkdir -p "$(HOME)/.chvm/bin" 2>/dev/null && [ -w "$(HOME)/.chvm/bin" ]; then \
	    install -m 0755 $(BIN_DIR)/chvm-init "$(HOME)/.chvm/bin/chvm-init"; \
	else \
	    $(SUDO) install -D -m 0755 $(BIN_DIR)/chvm-init "$(HOME)/.chvm/bin/chvm-init"; \
	fi
	install -D -m 0644 $(BIN_DIR)/chvm.bash "$(HOME)/.local/share/bash-completion/completions/chvm"

uninstall-user:
	rm -f "$(HOME)/.cargo/bin/chvm" "$(HOME)/.local/share/bash-completion/completions/chvm"
	rm -f "$(HOME)/.chvm/bin/chvm-init" 2>/dev/null || $(SUDO) rm -f "$(HOME)/.chvm/bin/chvm-init"

# Opt-in: completes `doas chvm ...`. Refuses to replace another doas completion.
install-doas-completion:
	@dest="$(HOME)/.local/share/bash-completion/completions/doas"; \
	if [ -e "$$dest" ] && ! cmp -s scripts/doas-completion.bash "$$dest"; then \
	    echo "$$dest already exists; remove it first to replace it." >&2; exit 1; \
	fi; \
	install -D -m 0644 scripts/doas-completion.bash "$$dest"

# Run chvm doctor
doctor: build
	$(SUDO) $(BIN_DIR)/chvm doctor

# Prune stopped VMs and clean stale resources
prune: build
	$(SUDO) $(BIN_DIR)/chvm prune

# Clean build artifacts
clean:
	cargo clean

# --- Docker example images ---

DOCKER_DIR := dockers

# Build all example Docker images
docker-build: docker-build-alpine docker-build-ubuntu docker-build-nginx docker-build-redis docker-build-ssh

# Build individual images
docker-build-alpine:
	docker build -t localhost/chvm-alpine-hello:latest $(DOCKER_DIR)/alpine-hello

docker-build-ubuntu:
	docker build -t localhost/chvm-ubuntu-dev:latest $(DOCKER_DIR)/ubuntu-dev

docker-build-nginx:
	docker build -t localhost/chvm-nginx-web:latest $(DOCKER_DIR)/nginx-web

docker-build-redis:
	docker build -t localhost/chvm-redis-cache:latest $(DOCKER_DIR)/redis-cache

docker-build-ssh:
	docker build -t localhost/chvm-alpine-ssh:latest $(DOCKER_DIR)/alpine-ssh
