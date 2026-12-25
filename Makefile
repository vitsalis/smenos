.PHONY: lint check ci

lint:
	python3 -B scripts/check.py --lint-only

check:
	python3 -B scripts/check.py $(if $(FULL),--full)

ci:
	python3 -B scripts/check.py --full
	cargo build --release --locked
	python3 -B scripts/metrics.py --release
