export CARGO_TARGET_DIR ?= .cache/target
PACKAGE_ARCH ?= $(shell uname -m)
PACKAGE_NAME := nagi-linux-$(PACKAGE_ARCH)
DIST_DIR ?= .cache/dist
PREFIX ?= /usr/local
DESTDIR ?=

ifndef NAGI_GIT_VERSION
export NAGI_GIT_VERSION := $(shell git describe --long --tags --always --dirty 2>/dev/null || printf unknown)
endif

.PHONY: build release benchmark package install install-only lint clean

build:
	cargo build --locked

release:
	cargo build --locked --release

benchmark:
	cargo build --locked --release --features benchmark

package: release
	mkdir -p .cache "$(DIST_DIR)"
	set -eu; \
	stage=$$(mktemp -d .cache/package.XXXXXX); \
	trap 'rm -rf "$$stage"' EXIT; \
	$(MAKE) install-only DESTDIR="$$stage" PREFIX="/$(PACKAGE_NAME)"; \
	{ \
		printf 'Package: %s\n' "$(PACKAGE_NAME)"; \
		printf 'Build: %s\n' "$$NAGI_GIT_VERSION"; \
		printf 'RUSTFLAGS: %s\n' "$${RUSTFLAGS:-<unset>}"; \
		rustc --version; \
	} > "$$stage/$(PACKAGE_NAME)/build-info.txt"; \
	tar -C "$$stage" --zstd -cf "$(DIST_DIR)/$(PACKAGE_NAME).tar.zst" "$(PACKAGE_NAME)"

install: release
	$(MAKE) install-only

install-only:
	install -Dm755 "$(CARGO_TARGET_DIR)/release/nagi" \
		"$(DESTDIR)$(PREFIX)/bin/nagi"
	install -Dm644 resources/config/example.kdl \
		"$(DESTDIR)$(PREFIX)/share/nagi/example.kdl"
	install -Dm644 resources/wayland-sessions/nagi.desktop \
		"$(DESTDIR)$(PREFIX)/share/wayland-sessions/nagi.desktop"
	install -Dm644 resources/systemd/user/nagi-session.target \
		"$(DESTDIR)$(PREFIX)/lib/systemd/user/nagi-session.target"
	install -Dm644 resources/xdg-desktop-portal/nagi-portals.conf \
		"$(DESTDIR)$(PREFIX)/share/xdg-desktop-portal/nagi-portals.conf"

clean:
	cargo clean

lint:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
