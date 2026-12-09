.DEFAULT_GOAL := help

CARGO ?= cargo

MSRV ?= 1.89.0

.PHONY: help fmt fmt-check check clippy test benchmarks query-benchmark doc build release verify msrv npm-test changelog changelog-release clean

help: ## Show available targets
	@awk 'BEGIN {FS = ":.*## "; printf "Foremerge development targets:\n"} /^[a-zA-Z_-]+:.*## / {printf "  %-17s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

fmt: ## Format Rust sources
	$(CARGO) fmt --all

fmt-check: ## Check Rust formatting without changing files
	$(CARGO) fmt --all -- --check

check: ## Type-check every target and feature
	$(CARGO) check --workspace --all-targets --all-features

clippy: ## Run Clippy and fail on warnings
	$(CARGO) clippy --workspace --all-targets --all-features -- -D warnings

test: ## Run all tests
	$(CARGO) test --workspace --all-targets --all-features

benchmarks: ## Execute all five committed benchmark scenarios
	$(CARGO) test --test benchmark_scenarios -- --nocapture

query-benchmark: ## Run the optimized query harness at documented scales
	$(CARGO) run --release --example query_benchmark -- 500 5000 20000

query-smoke: ## Execute the query harness once, the way CI does
	$(CARGO) run --quiet --example query_benchmark -- 200

doc: ## Build documentation and fail on warnings
	RUSTDOCFLAGS="-D warnings" $(CARGO) doc --workspace --all-features --no-deps

build: ## Build debug binaries
	$(CARGO) build --workspace --all-targets --all-features

release: ## Build an optimized release binary
	$(CARGO) build --workspace --all-features --release

msrv: ## Run clippy and tests on the pinned MSRV toolchain, as CI does
	rustup toolchain list | grep -q '^$(MSRV)' || rustup toolchain install $(MSRV) --profile minimal --component clippy,rustfmt
	rustup run $(MSRV) $(CARGO) clippy --workspace --all-targets --all-features -- -D warnings
	rustup run $(MSRV) $(CARGO) test --workspace --all-targets --all-features

npm-test: ## Test the npm launcher and package builder (needs Node 18+, tar, zip)
	npm test --prefix npm/foremerge
	node --test npm/scripts/build.test.mjs

changelog: ## Print the next release's changelog sections from changelog.d/
	$(CARGO) run --quiet --example changelog -- preview

changelog-release: ## Fold changelog.d/ into CHANGELOG.md: VERSION=x.y.z [DATE=YYYY-MM-DD]
	@test -n "$(VERSION)" || { echo "usage: make changelog-release VERSION=x.y.z [DATE=YYYY-MM-DD]" >&2; exit 2; }
	$(CARGO) run --quiet --example changelog -- release $(VERSION) $(DATE)

verify: fmt-check check clippy test query-smoke doc ## Run the local release gate
# `query-smoke` is here because `cargo test` only ever *compiles* the example.
# A schema change broke its seed and every local gate stayed green while CI failed.

clean: ## Remove Cargo build output
	$(CARGO) clean
