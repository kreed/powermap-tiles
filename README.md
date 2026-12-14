# powermap-tiles

Vector tile backend and deployable appliance for worldwide OpenStreetMap electricity infrastructure with minutely updates.

## Architecture

- **`flex/power.lua`**: `osm2pgsql` v2 Flex output schema producing three unified EPSG:3857 tables (`power_line`, `power_point` with `pole_of_inaccessibility` labels and `type=site` centroids, and lean `power_polygon` fills).
- **`migrations/`**: One-time, imperative SQL migrations embedded via `sqlx::migrate!` and tracked by version + checksum in `_sqlx_migrations` (never edit a migration after it merges).
- **`sql/`**: Declarative, repeatable PostGIS 3.6 / PostgreSQL 18 definitions re-applied idempotently on every worker startup (edited in place):
  - `01_indexes.sql`: Partial GiST indexes and `power_grid_membership` sidecar table.
  - `02_lowzoom.sql`: Lock-free `power_line_lowzoom` materialized view (`z0–z5`).
  - `03_tile_function.sql`: Martin `power_tile(z, x, y)` MVT function (`z0–z14`, overzoomed by clients to `z20+`).
  - `04_history_tile_function.sql`: Martin `power_history_tile(z, x, y)` MVT function (`z0–z14`) serving temporal full-history tiles on demand with live schema parity.
- **`src/worker/`**: Rust daemon (`powermap-worker`) + `osm2pgsql` v2 container handling unified PBF/`.osh.pbf` bootstrap, `sqlx` migrations, 60-second `osm2pgsql-replication` updates, 15-minute `REFRESH MATERIALIZED VIEW CONCURRENTLY power_line_lowzoom`, synchronous grid membership, and Prometheus `/metrics` + `/healthz`/`/readyz`.
- **`src/history/`**: Rust ETL (`powermap-history`, also invoked in-process during unified `.osh.pbf` bootstrap) extracting OSM full-history power infrastructure into PostGIS staging tables and atomically swapping them into production (`sql/history/`).
- **`charts/powermap/`**: Cloud-agnostic OCI Helm chart (`martin` + `powermap-worker` + flatnodes PVC + optional `Ingress`), with `files/martin.yaml` shared by both Helm and `docker-compose.yml`.
- **`bench/`**: Stratified `k6` tile-generation load test (`tiles.json` for planet, `tiles-luxembourg.json` for CI/local) and `EXPLAIN (ANALYZE, BUFFERS)` helper.

## Local Development

```bash
# Run Rust unit tests & lints
just test
just clippy

# Boot PostGIS 18 + worker (Luxembourg extract) + Martin on :3000
just up

# Run k6 load test against local Martin
just bench-local
```
