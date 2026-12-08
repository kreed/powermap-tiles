# syntax=docker/dockerfile:1

ARG OSM2PGSQL_VERSION=2.3.1

FROM rust:1-trixie AS rust-builder
WORKDIR /src/worker
COPY migrations /src/migrations
COPY worker/Cargo.toml worker/Cargo.lock worker/build.rs ./
COPY worker/src ./src
RUN cargo build --release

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

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        libbz2-1.0 \
        libexpat1 \
        liblua5.3-0 \
        libpq5 \
        libproj25 \
        python3-psycopg2 \
        python3-pyosmium \
        python3-requests \
        zlib1g \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=osm2pgsql-builder /usr/local/bin/osm2pgsql /usr/local/bin/osm2pgsql
COPY --from=osm2pgsql-builder /usr/local/bin/osm2pgsql-replication /usr/local/bin/osm2pgsql-replication
COPY --from=rust-builder /src/worker/target/release/powermap-worker /usr/local/bin/powermap-worker
COPY flex/ /app/flex/
COPY sql/ /app/sql/

EXPOSE 9101
ENTRYPOINT ["powermap-worker"]
CMD ["run"]
