export CARGO_TARGET_DIR ?= .cache/target
PACKAGE_ARCH ?= $(shell uname -m)
PACKAGE_NAME := nagi-linux-$(PACKAGE_ARCH)
DIST_DIR ?= .cache/dist

.PHONY: build release benchmark package lint clean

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
	install -Dm755 "$(CARGO_TARGET_DIR)/release/nagi" \
		"$$stage/$(PACKAGE_NAME)/bin/nagi"; \
	{ \
		printf 'Package: %s\n' "$(PACKAGE_NAME)"; \
		printf 'RUSTFLAGS: %s\n' "$${RUSTFLAGS:-<unset>}"; \
		rustc --version; \
	} > "$$stage/$(PACKAGE_NAME)/build-info.txt"; \
	tar -C "$$stage" --zstd -cf "$(DIST_DIR)/$(PACKAGE_NAME).tar.zst" "$(PACKAGE_NAME)"

clean:
	cargo clean

lint:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
