.PHONY: check ci

check:
	scripts/check_policy.sh
	cargo fmt --all --check
	cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

ci: check
	cargo test --workspace --locked
