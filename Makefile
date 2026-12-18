# Copyright (c) 2026 Andrew Selkirk
# SPDX-License-Identifier: MIT

# extstore — build, test and install.
#
#   make                 release build (target/release/extstore)
#   make test            all tests (unit + mount tests; needs macFUSE)
#   make test-unit       unit tests only
#   make test-NAME       one suite, e.g. make test-pins, make test-evict
#   make universal       release build for arm64 + x86_64 (target/universal/extstore)
#   make install         copy the binary to $(BINDIR) (default ~/.local/bin)
#   make uninstall       remove it again
#   make lint            clippy
#   make fmt             format the code (make fmt-check: check only, as CI does)
#   make coverage        line coverage summary (cargo-llvm-cov)
#   make clean
#
# The LaunchAgent runs the binary from the path it had when `extstore setup`
# ran: run setup with the installed binary, and after `make install` run
# `extstore agent restart` (or `extstore restart NAME` for one mount) to
# switch to the new build.

PREFIX  ?= $(HOME)/.local
BINDIR  ?= $(PREFIX)/bin
PROFILE ?= release

CARGO ?= cargo
# build.rs runs pkg-config to find macFUSE's libfuse3.
export PATH := $(PATH):/opt/homebrew/bin:/usr/local/bin

ifeq ($(PROFILE),release)
CARGO_PROFILE := --release
else
CARGO_PROFILE :=
endif
BIN := target/$(if $(filter release,$(PROFILE)),release,debug)/extstore

.PHONY: all build universal debug test test-unit lint fmt fmt-check coverage coverage-html install uninstall clean help

all: build

build:
	$(CARGO) build $(CARGO_PROFILE)

debug:
	$(CARGO) build

# Needs `rustup target add aarch64-apple-darwin x86_64-apple-darwin`.
# macFUSE's libfuse3 is already universal, so pkg-config may "cross" here.
universal:
	PKG_CONFIG_ALLOW_CROSS=1 $(CARGO) build --release --locked --target aarch64-apple-darwin
	PKG_CONFIG_ALLOW_CROSS=1 $(CARGO) build --release --locked --target x86_64-apple-darwin
	mkdir -p target/universal
	lipo -create -output target/universal/extstore \
		target/aarch64-apple-darwin/release/extstore \
		target/x86_64-apple-darwin/release/extstore
	lipo -info target/universal/extstore

# Mount tests skip themselves (and pass) where macFUSE is missing; here they
# must run, so a machine that cannot run them fails instead.
test:
	EXTSTORE_REQUIRE_MOUNT_TESTS=1 $(CARGO) test

test-unit:
	EXTSTORE_SKIP_MOUNT_TESTS=1 $(CARGO) test --bins

# One integration suite: tests/NAME.rs.
test-%:
	EXTSTORE_REQUIRE_MOUNT_TESTS=1 $(CARGO) test --test $*

lint:
	$(CARGO) clippy --all-targets

fmt:
	$(CARGO) fmt

fmt-check:
	$(CARGO) fmt --check

# Needs `cargo install cargo-llvm-cov` and `rustup component add llvm-tools-preview`.
coverage:
	$(CARGO) llvm-cov --summary-only

coverage-html:
	$(CARGO) llvm-cov --html
	@echo "open target/llvm-cov/html/index.html"

install: build
	install -d "$(DESTDIR)$(BINDIR)"
	install -m 755 "$(BIN)" "$(DESTDIR)$(BINDIR)/extstore"
	echo "installed $(DESTDIR)$(BINDIR)/extstore"

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/extstore"

clean:
	$(CARGO) clean

help:
	sed -n '2,14s/^# \{0,1\}//p' $(MAKEFILE_LIST)
