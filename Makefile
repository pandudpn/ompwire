.PHONY: install doctor lint run test chat

# Install from this checkout: the binary is built here and symlinked, so `make install` after a
# `git pull` needs no version bump and no reinstall step.
install:
	cargo build --release
	mkdir -p "$(HOME)/.local/bin"
	ln -sfn "$(CURDIR)/target/release/ompwire" "$(HOME)/.local/bin/ompwire"

doctor:
	ompwire doctor

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings

run:
	ompwire gateway start telegram

test:
	cargo test --workspace

chat:
	ompwire chat
