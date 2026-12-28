# Forge — development shortcuts
#
# GUI: the Blood client (`apps/blood`, `forge-blood`, macOS only); the terminal
# editor `forge-editor` is Blood too (`apps/editor`). Rust daemon and workspace
# live under `crates/`. Canonical gate: `scripts/dev check`
# (also `make check`).
#
# Quick start:
#   make run             # Blood client on recorded fixture data
#   make run-live        # Blood client against the daemon FORGE_SOCKET names
#   make open-blood      # build a review bundle and open it (own data)
#   make package         # release bundle in dist/macos
#
SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c

ROOT        := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
DAEMON_DBG  := $(ROOT)/target/debug/forge-daemon
DAEMON_REL  := $(ROOT)/target/release/forge-daemon
ICNS        := $(ROOT)/assets/icon/forge.icns

UNAME_S := $(shell uname -s)
IS_DARWIN := $(if $(filter Darwin,$(UNAME_S)),1,)

# xcrun can pick an SDK newer than this ld; scripts/macos-sdk skips those.
ifeq ($(IS_DARWIN),1)
SDKROOT := $(shell "$(ROOT)/scripts/macos-sdk")
ifeq ($(strip $(SDKROOT)),)
$(error no linker-compatible macOS SDK — see scripts/macos-sdk)
endif
export SDKROOT
endif

.DEFAULT_GOAL := help

.PHONY: help dev daemon run run-live build build-rust build-daemon build-blood \
        build-editor app-blood open-blood test check check-blood check-editor \
        check-fast fmt clippy clean clean-rust clean-blood package dist install-local info

help: ## Show this help
	@printf 'Forge make targets (macOS=%s)\n\n' "$(UNAME_S)"
	@awk 'BEGIN {FS = ":.*##"; printf "Usage: make <target>\n\nTargets:\n"} \
		/^[a-zA-Z0-9_.-]+:.*##/ { printf "  %-22s %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

dev: run-live ## Alias for run-live

daemon: ## Run forge-daemon in the foreground with an isolated scratch home
	"$(ROOT)/scripts/dev" daemon

run: ## Run the Blood client on recorded fixture data (no daemon)
	"$(ROOT)/scripts/dev" blood fixture

run-live: ## Run the Blood client against the daemon FORGE_SOCKET names
	"$(ROOT)/scripts/dev" blood run

build: build-rust build-blood build-editor ## Build the workspace, the Blood client and forge-editor

build-rust: ## `cargo build --workspace`
	cargo build --workspace

build-daemon: ## Build forge-daemon only (debug)
	cargo build -p daemon --bin forge-daemon

build-blood: ## Release build of the Blood client (`forge-blood`)
	"$(ROOT)/scripts/dev" blood build --release

build-editor: ## Release build of forge-editor (`apps/editor`)
	"$(ROOT)/scripts/dev" editor build

app-blood: ## Build dist/blood/Forge Node Blood.app with its own daemon and data
	"$(ROOT)/scripts/blood-app"

open-blood: ## Build Forge Node Blood.app and open it
	"$(ROOT)/scripts/blood-app" --open

test: ## `cargo test --workspace` plus the Blood client and forge-editor gates
	cargo test --workspace
	"$(ROOT)/scripts/dev" blood check
	"$(ROOT)/scripts/dev" editor check
	"$(ROOT)/scripts/dev" editor conformance

check: ## Full gate: root workspace + Bun plugin + Blood client + forge-editor
	"$(ROOT)/scripts/dev" check

check-blood: ## Blood gate: generated tables, type-check and tests for apps/blood
	"$(ROOT)/scripts/dev" blood check

check-editor: ## forge-editor gate: unit tests, then the black-box suite against the built binary
	"$(ROOT)/scripts/dev" editor check
	"$(ROOT)/scripts/dev" editor conformance

check-fast: ## Root workspace + Bun plugin, no Blood client or forge-editor
	"$(ROOT)/scripts/dev" check --root-only

fmt: ## `cargo fmt --all`
	cargo fmt --all

clippy: ## `cargo clippy --workspace --all-targets -- -D warnings`
	cargo clippy --workspace --all-targets -- -D warnings

clean: clean-rust clean-blood ## Remove Rust and Blood build artifacts

clean-rust: ## `cargo clean`
	cargo clean

clean-blood: ## Remove the Blood client's and forge-editor's target directories
	rm -rf "$(ROOT)/apps/blood/target" "$(ROOT)/apps/editor/target"

package: ## Release Forge Node.app (`scripts/package-macos`)
ifndef IS_DARWIN
	$(error package requires macOS)
endif
	"$(ROOT)/scripts/package-macos"

dist: ## Release tarball (`scripts/dist build`)
ifndef IS_DARWIN
	$(error dist requires macOS)
endif
	"$(ROOT)/scripts/dist" build

install-local: ## Build release, replace the local app, and relaunch it
ifndef IS_DARWIN
	$(error install-local requires macOS)
endif
	"$(ROOT)/scripts/dist" local

info: ## Print resolved paths and toolchain
	@printf 'ROOT=%s\n' "$(ROOT)"
	@printf 'UNAME_S=%s\n' "$(UNAME_S)"
	@printf 'SDKROOT=%s\n' "$${SDKROOT:-<unset>}"
	@printf 'DAEMON_DBG=%s\n' "$(DAEMON_DBG)"
	@printf 'DAEMON_REL=%s\n' "$(DAEMON_REL)"
	@command -v cargo >/dev/null && cargo --version || printf 'cargo: not found\n'
	@PATH="$$HOME/.blood/bin:$$PATH"; command -v blood >/dev/null && blood --version || printf 'blood: not found\n'
