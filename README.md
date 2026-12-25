# powermap-tiles

Vector tile backend and deployable appliance for worldwide OpenStreetMap electricity infrastructure with minutely live and continuous historical updates.

## Architecture

- **`flex/power.lua`**: `osm2pgsql` v2 Flex output schema producing four EPSG:3857 tables (`power_line`, `power_point` with `pole_of_inaccessibility` labels and `type=site` centroids, lean `power_polygon` fills, and `power_circuit` relations).
- **`migrations/`**: One-time, imperative SQL migrations embedded via `sqlx::migrate!` and tracked by version + checksum in `_sqlx_migrations` (never edit a migration after it merges).
- **`sql/`**: Declarative, repeatable PostGIS 3.7 / PostgreSQL 19 definitions re-applied idempotently on every worker startup (edited in place):
  - `00_helpers.sql`: Shared zoom-tier visibility, simplification, and buffer helpers.
  - `01_indexes.sql`: Partial GiST indexes and `power_grid_membership` sidecar table.
  - `02_lowzoom.sql`: Lock-free `power_line_lowzoom` materialized view (`z0–z7`).
  - `03_tile_function.sql`: Martin `power_tile(z, x, y)` MVT function (`z0–z14`, overzoomed by clients to `z20+`).
  - `04_history_tile_function.sql`: Martin `power_history_tile(z, x, y)` MVT function (`z0–z14`) serving temporal full-history tiles on demand with live schema parity.
  - `05_history_outbox.sql`: `power_history_dirty` outbox table and statement-level triggers capturing live `osm2pgsql` mutations for continuous history sync.
  - `06_grid_outbox.sql`: `power_grid_dirty` outbox table and triggers for accelerated synchronous grid recomputation.
  - `07_circuits.sql`: Circuit relation materialized views (`power_circuit_geom`, `power_circuit_summary`, `power_circuit_substation`) and Martin `power_circuit_tile(z, x, y)` MVT function (`/circuits/{z}/{x}/{y}`).
- **`src/worker/`**: Rust daemon (`powermap-worker run`) + `osm2pgsql` v2 container handling unified `.osm.pbf`/`.osh.pbf` bootstrap, `sqlx` migrations, 60-second `osm2pgsql-replication` updates, 5-minute continuous history sync, 15-minute `power_line_lowzoom` and 6-hour `power_{line,point}_history_lowzoom` concurrent refreshes, 6-hour synchronous grid membership, Prometheus `/metrics` + `/healthz`/`/readyz`, and operational maintenance commands under `powermap-worker ctl <status|query|backfill|compute-grids|refresh-lowzoom|sync-history|cluster-history|trace-seams>`.
- **`src/history/`**: Full-history `.osh.pbf` ETL (`powermap-worker history build|extract|load`, also invoked in-process during unified `.osh.pbf` bootstrap) and continuous outbox sync engine (`powermap-worker ctl sync-history [--reconcile] [--refresh-lowzoom]`).
- **`charts/powermap/`**: Cloud-agnostic OCI Helm chart (`martin` + `powermap-worker` + flatnodes/scratch PVCs + optional `Ingress`), with `files/martin.yaml` shared by both Helm and `docker-compose.yml`.
- **`bench/`**: Stratified `k6` tile-generation load test (`tiles.json` for planet, `tiles-luxembourg.json` for CI/local) and `EXPLAIN (ANALYZE, BUFFERS)` helper.

## Local Development

```bash
# Run Rust unit tests & lints
just test
just clippy

# Boot PostGIS + worker (Luxembourg extract) + Martin on :3000
just up

# Run k6 load test against local Martin
just bench-local
```
