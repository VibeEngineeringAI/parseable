# cargo fmt skips the standalone benchmarks and these include! fragments.
RUST_FRAGMENTS := \
	crates/parseable-event-format/src/format/json/track_e.rs \
	crates/parseable-json/src/flatten/track_e.rs \
	crates/parseable-staging/src/reader/track_e.rs \
	src/parseable/streams/track_e.rs

.PHONY: fmt fmt-check
fmt: override FMT_FLAGS :=
fmt-check: override FMT_FLAGS := --check
fmt fmt-check:
	cargo fmt --all -- $(FMT_FLAGS)
	@for manifest in tools/*/Cargo.toml; do \
		cargo fmt --manifest-path "$$manifest" -- $(FMT_FLAGS) || exit $$?; \
	done
	rustfmt --edition 2024 $(FMT_FLAGS) $(RUST_FRAGMENTS)

# Run server
run:
	cd server && cargo run

# Helm template
template:
	helm template parseable \
	helm/parseable \
	-f helm/parseable/values.yaml

# Helm Upgrade
upgrade:
	helm upgrade --install \
	parseable --namespace parseable \
	--create-namespace \
	helm/parseable \
	-f helm/parseable/values.yaml
