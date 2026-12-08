compose := env("COMPOSE", "podman compose")
base_url := env("BASE_URL", "http://localhost:3000")

# List available recipes
default:
    @just --list

# Check Rust worker compilation
check:
    cargo check --manifest-path worker/Cargo.toml

# Run Rust worker unit tests
test:
    cargo test --manifest-path worker/Cargo.toml

# Format Rust worker code
fmt:
    cargo fmt --manifest-path worker/Cargo.toml

# Run Clippy with warnings denied
clippy:
    cargo clippy --manifest-path worker/Cargo.toml --all-targets --all-features -- -D warnings

# Lint SQL and migrations with squawk (PostgreSQL parser + migration safety rules)
sql-lint:
    squawk migrations/*.sql sql/*.sql

# Run synthetic E2E integration tests against a bootstrapped database (set E2E_DATABASE_URL)
test-e2e:
    cargo test --manifest-path worker/Cargo.toml --features e2e --test e2e -- --nocapture

# Boot local PostGIS 18 + worker (Luxembourg extract) + Martin on :3000
up:
    {{compose}} up --build

# Tear down local stack and volumes
down:
    {{compose}} down -v

# Run k6 load test against local Martin (Luxembourg corpus)
bench-local:
    podman run --rm --network=host -v {{justfile_directory()}}/bench:/bench:ro,Z \
        -e BASE_URL={{base_url}} -e CORPUS=/bench/tiles-luxembourg.json \
        docker.io/grafana/k6:latest run /bench/loadtest.js

# Run k6 load test against a remote Martin instance (planet corpus)
bench-remote url=base_url:
    podman run --rm -v {{justfile_directory()}}/bench:/bench:ro,Z \
        -e BASE_URL={{url}} -e CORPUS=/bench/tiles.json \
        docker.io/grafana/k6:latest run /bench/loadtest.js
