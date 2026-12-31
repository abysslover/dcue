set shell := ["bash", "-euo", "pipefail", "-c"]

check:
	cargo check --all-targets

test:
	cargo test -- --test-threads=2

public-guard:
	cargo test --test public_guard

build-release:
	cargo build --release --bin dcue

install: build-release
	mkdir -p "${HOME}/.local/bin"
	cp "${CARGO_TARGET_DIR:-target}/release/dcue" "${HOME}/.local/bin/.dcue.new.$$"
	chmod 755 "${HOME}/.local/bin/.dcue.new.$$"
	mv -f "${HOME}/.local/bin/.dcue.new.$$" "${HOME}/.local/bin/dcue"
