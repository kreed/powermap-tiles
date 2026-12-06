.PHONY: check test fmt clippy up down bench-local bench-remote

COMPOSE ?= podman compose
BASE_URL ?= http://localhost:3000

check:
	cargo check --manifest-path worker/Cargo.toml

test:
	cargo test --manifest-path worker/Cargo.toml

fmt:
	cargo fmt --manifest-path worker/Cargo.toml

clippy:
	cargo clippy --manifest-path worker/Cargo.toml --all-targets -- -D warnings

up:
	$(COMPOSE) up --build

down:
	$(COMPOSE) down -v

bench-local:
	podman run --rm --network=host -v $(CURDIR)/bench:/bench:ro \
		-e BASE_URL=$(BASE_URL) -e CORPUS=/bench/tiles-luxembourg.json \
		grafana/k6:latest run /bench/loadtest.js

bench-remote:
	podman run --rm -v $(CURDIR)/bench:/bench:ro \
		-e BASE_URL=$(BASE_URL) -e CORPUS=/bench/tiles.json \
		grafana/k6:latest run /bench/loadtest.js
