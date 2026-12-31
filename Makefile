ADDR ?= 127.0.0.1:8090
DB ?= weight-tracker.db
# The zone the morning/evening split is judged in. The Deployment sets the
# same; without it the split follows this machine's own zone.
TZ ?= Europe/London

.PHONY: run run-accounts build test test-zones check lint fmt clean help

help:
	@echo "make run        - run locally on $(ADDR), always signed in, in $(TZ)"
	@echo "make run-accounts - the same, signing in with 'make run' in the accounts repo"
	@echo "make build      - release build into target/release/"
	@echo "make check      - everything CI runs: rustfmt, clippy, tests, tests in other zones"
	@echo "make test       - cargo test"
	@echo "make test-zones - the tests again under four zones, as CI runs them"
	@echo "make lint       - cargo clippy, warnings as errors"
	@echo "make fmt        - cargo fmt"
	@echo "make clean      - remove build output and the local dev database"

run:
	TZ=$(TZ) cargo run -- --addr $(ADDR) --db $(DB) --dev

# The token is the one the accounts repo's dev-apps.json has the hash of.
run-accounts:
	mkdir -p target/dev && printf weight-tracker-dev-token > target/dev/accounts-token
	PUBLIC_URL=http://localhost:8090 ACCOUNTS_URL=http://localhost:8098 \
	ACCOUNTS_API_URL=http://127.0.0.1:8099 ACCOUNTS_TOKEN_FILE=target/dev/accounts-token \
	TZ=$(TZ) cargo run -- --addr 127.0.0.1:8090 --db $(DB) --pprof-addr 127.0.0.1:6062

build:
	cargo build --release

test:
	cargo test --locked

# A half-hour and a 45-minute offset among them, where a timezone assumption
# would show.
test-zones:
	@for tz in Europe/London America/New_York Australia/Sydney Asia/Kathmandu; do \
		echo "TZ=$$tz"; TZ=$$tz cargo test --locked -q || exit 1; \
	done

# Mirrors the CI workflow, so a green 'make check' locally means a green CI.
check:
	cargo fmt --check
	$(MAKE) lint
	$(MAKE) test
	$(MAKE) test-zones

fmt:
	cargo fmt

lint:
	cargo clippy --locked --all-targets -- -D warnings

clean:
	cargo clean
	rm -f $(DB) $(DB)-wal $(DB)-shm
