.PHONY: build release lint clean

build:
	cargo build --locked

release:
	cargo build --locked --release

clean:
	cargo clean

lint:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
