.PHONY: build lint

build:
	cargo build --locked

lint:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
