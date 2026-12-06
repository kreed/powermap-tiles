# syntax=docker/dockerfile:1

FROM rust:1-trixie AS builder
WORKDIR /src/worker
COPY worker/Cargo.toml worker/Cargo.lock ./
COPY worker/src ./src
RUN cargo build --release

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        osm2pgsql \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /src/worker/target/release/powermap-worker /usr/local/bin/powermap-worker
COPY flex/ /app/flex/
COPY sql/ /app/sql/

EXPOSE 9101
ENTRYPOINT ["powermap-worker"]
CMD ["run"]
