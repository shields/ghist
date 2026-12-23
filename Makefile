# Copyright © 2026 Michael Shields
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

.DEFAULT_GOAL := build

# package.json pins Bun as its platform builds. Recipes run this machine's as
# $(BUN) because GNU Make 3.81, which macOS ships, finds a recipe's command on
# the PATH it started with; the scripts that recipes run get the exported PATH.
BUN_BUILD := bun-$(shell uname -sm | LC_ALL=C tr 'A-Z ' 'a-z-' | sed 's/arm64/aarch64/; s/x86_64/x64/')
BUN := $(CURDIR)/node_modules/@oven/$(BUN_BUILD)/bin/bun
BUN_VERSION := $(or $(shell sed -n 's/.*"@oven\/$(BUN_BUILD)":[[:space:]]*"\([^"]*\)".*/\1/p' package.json),none)
export PATH := $(dir $(BUN)):$(PATH)

# Every target that runs Bun depends on bun-install, which runs on every make:
# bun install finds what is out of date and changes nothing otherwise. bun.lock
# is a prerequisite because, with no lockfile, bun install --frozen-lockfile
# installs whatever it resolves and succeeds. CI bootstraps from packageManager,
# so it must equal the pinned version. The install runs the pinned build when it
# is current and otherwise a Bun from outside node_modules, since the build it
# replaces may be broken or too old to read bun.lock. Its report goes to stderr
# so that stdout carries only the output of the targets that depend on it. bun
# install only warns when a download fails and keeps an older build, so the
# version is checked afterwards. The recipe deletes nothing in node_modules,
# since another make's install may be writing the build.
.PHONY: bun-install
bun-install: bun.lock
	@grep -q '"packageManager":[[:space:]]*"bun@$(BUN_VERSION)"' package.json || { echo "package.json must pin @oven/$(BUN_BUILD) and set packageManager to bun@ that version." >&2; exit 1; }
	@if test "$$($(BUN) --version 2>/dev/null)" = "$(BUN_VERSION)"; then $(BUN) install --frozen-lockfile >&2; else PATH='$(subst ','\'',$(subst $(dir $(BUN)):,,$(PATH)))' bun install --frozen-lockfile >&2; fi
	@test "$$($(BUN) --version 2>/dev/null)" = "$(BUN_VERSION)" || { echo "bun install did not install Bun $(BUN_VERSION) at $(BUN). Remove node_modules/@oven/$(BUN_BUILD)/package.json and run make again; if that fails, run bun pm cache rm first." >&2; exit 1; }

.PHONY: setup build install test lint fmt coverage print-nightly run clean publish publish-dry-run bench

NIGHTLY := nightly-2026-10-06

export BENCH_REPO ?= .
export BENCH_REV ?= HEAD~100..HEAD
export GHIST_BIN := $(CURDIR)/target/release/ghist

setup: bun-install

build:
	cargo build --release

install:
	cargo install --path .

test:
	cargo test --all-targets

lint: bun-install actions-lock-verify-local
	bash -n completions/ghist.bash
	zsh -n completions/ghist.zsh
	zsh -n tests/it/common/completion.zsh
	ruby -wc packaging/homebrew/formula.rb.in
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	$(BUN) fmt --no-script --no-config --check

fmt: bun-install
	cargo fmt
	$(BUN) fmt --no-script --no-config

coverage:
	cargo +$(NIGHTLY) llvm-cov --fail-under-lines 100 --ignore-filename-regex '(^|/)tests/'

print-nightly:
	@echo $(NIGHTLY)

run:
	cargo run --release -- $(ARGS)

clean:
	cargo clean

publish publish-dry-run:
	@set -e; \
	src=$$(pwd); \
	tmp=$$(mktemp -d); \
	trap 'rm -rf "$$tmp"' EXIT INT TERM; \
	git archive HEAD | tar -x -C "$$tmp"; \
	ver=$$(gitcalver prepare-publish --prefix 0. --manifest "$$tmp/Cargo.toml" --source-dir "$$src"); \
	$(if $(findstring dry,$@),echo "Would publish version $$ver";) \
	cd "$$tmp"; \
	CARGO_TARGET_DIR="$$src/target" cargo check --quiet; \
	CARGO_TARGET_DIR="$$src/target" cargo publish $(if $(findstring dry,$@),--dry-run,)

bench: build
	hyperfine --warmup 3 --runs 10 \
		--command-name 'ghist: first page' 'cd "$$BENCH_REPO" && "$$GHIST_BIN" | head -n 40 >/dev/null' \
		--command-name 'git: first page' 'cd "$$BENCH_REPO" && git --no-pager log --graph --pretty=fuller --topo-order | head -n 40 >/dev/null'
	hyperfine --warmup 3 --runs 10 \
		--command-name 'ghist: full history' 'cd "$$BENCH_REPO" && "$$GHIST_BIN" >/dev/null' \
		--command-name 'git: full history' 'cd "$$BENCH_REPO" && git --no-pager log --graph --pretty=fuller --topo-order >/dev/null'
	hyperfine --warmup 3 --runs 10 \
		--command-name 'ghist: patches' 'cd "$$BENCH_REPO" && "$$GHIST_BIN" -p "$$BENCH_REV" >/dev/null' \
		--command-name 'git: patches' 'cd "$$BENCH_REPO" && git --no-pager log --graph --pretty=fuller --topo-order --no-diff-merges -p "$$BENCH_REV" >/dev/null'
	hyperfine --warmup 3 --runs 10 \
		--command-name 'ghist: stats' 'cd "$$BENCH_REPO" && "$$GHIST_BIN" --stat "$$BENCH_REV" >/dev/null' \
		--command-name 'git: stats' 'cd "$$BENCH_REPO" && git --no-pager log --graph --pretty=fuller --topo-order --no-diff-merges --stat "$$BENCH_REV" >/dev/null'

.PHONY: actions-lock-install actions-lock actions-lock-verify-local actions-lock-verify

# `gh extension install` leaves an installed extension unchanged, and `--force`
# upgrades an out-of-date one to the latest release, unpinned. Remove it first.
actions-lock-install:
	installed=$$(gh extension list) && \
		if printf '%s\n' "$$installed" | grep -q '^gh actions-lock[[:space:]]'; then gh extension remove actions-lock; fi
	gh extension install github/gh-actions-lock --pin v0.5.1

actions-lock:
	gh actions-lock --no-interactive

actions-lock-verify-local:
	gh actions-lock --verify-local

actions-lock-verify:
	gh actions-lock --verify
