# syntax=docker/dockerfile:1

ARG OSM2PGSQL_VERSION=2.3.1
ARG MARTIN_VERSION=2.1.0
ARG PMTILES_VERSION=1.31.2

FROM ghcr.io/maplibre/martin:${MARTIN_VERSION} AS martin

FROM rust:1-trixie AS rust-builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src
COPY worker/Cargo.toml worker/build.rs ./worker/
COPY worker/src ./worker/src
COPY history/Cargo.toml ./history/
COPY history/src ./history/src
RUN cargo build --release --bin powermap

FROM debian:trixie-slim AS osm2pgsql-builder
ARG OSM2PGSQL_VERSION
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        cmake \
        curl \
        g++ \
        libboost-dev \
        libbz2-dev \
        libexpat1-dev \
        liblua5.3-dev \
        libpq-dev \
        libproj-dev \
        ninja-build \
        nlohmann-json3-dev \
        pkg-config \
        zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
RUN curl -fsSL "https://github.com/osm2pgsql-dev/osm2pgsql/archive/refs/tags/${OSM2PGSQL_VERSION}.tar.gz" \
        | tar -xz \
    && cmake -S "osm2pgsql-${OSM2PGSQL_VERSION}" -B build -G Ninja \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX=/usr/local \
        -DBUILD_TESTS=OFF \
        -DWITH_PROJ=ON \
    && cmake --build build --target osm2pgsql \
    && install -m 0755 build/osm2pgsql /usr/local/bin/osm2pgsql \
    && install -m 0755 "osm2pgsql-${OSM2PGSQL_VERSION}/scripts/osm2pgsql-replication" /usr/local/bin/osm2pgsql-replication

FROM debian:trixie-slim AS pmtiles-builder
ARG PMTILES_VERSION
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
    && rm -rf /var/lib/apt/lists/* \
    && arch="$(case "${TARGETARCH}" in amd64) echo x86_64 ;; arm64) echo arm64 ;; *) echo "unsupported arch: ${TARGETARCH}" >&2; exit 1 ;; esac)" \
    && curl -fsSL "https://github.com/protomaps/go-pmtiles/releases/download/v${PMTILES_VERSION}/go-pmtiles_${PMTILES_VERSION}_Linux_${arch}.tar.gz" \
        | tar -xz -C /usr/local/bin pmtiles \
    && chmod 0755 /usr/local/bin/pmtiles

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        libbz2-1.0 \
        libexpat1 \
        liblua5.3-0 \
        libpq5 \
        libproj25 \
        osmium-tool \
        python3-psycopg2 \
        python3-pyosmium \
        python3-requests \
        zlib1g \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=osm2pgsql-builder /usr/local/bin/osm2pgsql /usr/local/bin/osm2pgsql
COPY --from=osm2pgsql-builder /usr/local/bin/osm2pgsql-replication /usr/local/bin/osm2pgsql-replication
COPY --from=martin /usr/local/bin/martin /usr/local/bin/martin
COPY --from=pmtiles-builder /usr/local/bin/pmtiles /usr/local/bin/pmtiles
COPY --from=rust-builder /src/target/release/powermap /usr/local/bin/powermap
RUN ln -s powermap /usr/local/bin/powermap-worker \
    && ln -s powermap /usr/local/bin/powermap-history
COPY flex/ /app/flex/
COPY sql/ /app/sql/

EXPOSE 9101
ENTRYPOINT ["powermap-worker"]
CMD ["run"]
