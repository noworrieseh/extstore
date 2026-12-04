# extstore — build, test and install.
#
#   make                 release build (target/release/extstore)
#   make test            all tests (unit + mount tests; needs macFUSE)
#   make test-unit       unit tests only
#   make test-NAME       one suite, e.g. make test-pins, make test-evict
#   make install         copy the binary to $(BINDIR) (default ~/.local/bin)
#   make uninstall       remove it again
#   make lint            clippy
#   make coverage        line coverage summary (cargo-llvm-cov)
#   make clean
#
# LaunchAgents run the binary from the path it had when `extstore setup`
# ran: run setup with the installed binary, and after `make install` restart
# a mount (umount it and `launchctl kickstart gui/$(id -u)/local.extstore.NAME`)
# to switch it to the new build.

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

.PHONY: all build debug test test-unit lint coverage coverage-html install uninstall clean help

all: build

build:
	$(CARGO) build $(CARGO_PROFILE)

debug:
	$(CARGO) build

test:
	$(CARGO) test

test-unit:
	EXTSTORE_SKIP_MOUNT_TESTS=1 $(CARGO) test --bins

# One integration suite: tests/NAME.rs.
test-%:
	$(CARGO) test --test $*

lint:
	$(CARGO) clippy --all-targets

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
	sed -n '2,12s/^# \{0,1\}//p' $(MAKEFILE_LIST)
