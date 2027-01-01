# powermap-tiles

Vector tile backend and deployable appliance for worldwide OpenStreetMap electricity infrastructure with minutely live and continuous historical updates.

## Architecture

- **`flex/power.lua`**: `osm2pgsql` v2 Flex output schema producing four EPSG:3857 tables (`power_line`, `power_point` with `pole_of_inaccessibility` labels and `type=site` centroids, lean `power_polygon` fills, and `power_circuit` relations).
- **`migrations/`**: One-time, imperative SQL migrations embedded via `sqlx::migrate!` and tracked by version + checksum in `_sqlx_migrations` (never edit a migration after it merges). Fresh bootstraps stamp `_sqlx_migrations` at head without running historical upgrade patches. Strictly reserved for additive/altering DDL on **stateful** tables (`power_line`, `power_point`, `power_polygon`, `power_circuit`, `power_*_history`, `powermap_meta`) — never put indexes, materialized views, SQL functions, triggers, or derived solver tables here.
- **`sql/`**: Declarative, repeatable PostGIS 3.6+ / PostgreSQL 18+ definitions (edited in place) reconciled automatically on every worker startup using `powermap_meta` fingerprints (`schema_solver`, `schema_mv:*`, `schema_idx:*`): changed or removed table indexes are built/swapped/dropped `CONCURRENTLY`, changed low-zoom materialized views are rebuilt via `*_next` and atomically renamed before installing tile functions, and changed derived solver sidecar schemas automatically reset and trigger a fresh grid solve:
  - `00_helpers.sql`: Shared zoom-tier visibility, simplification, and buffer helpers.
  - `01_indexes.sql`: Partial GiST indexes and grid-solver sidecar tables (`power_solved_circuit`, `power_solved_circuit_member`, `power_solved_circuit_edge`, `power_solved_substation`, `power_grid_membership`, `power_grid_line_split`, `power_grid_stats`, `power_circuit_summary`).
  - `02_lowzoom.sql`: Lock-free `power_line_lowzoom` (`z0–z7`) materialized view.
  - `03_tile_function.sql`: Martin `power_tile(z, x, y)` MVT function (`z0–z14`, overzoomed by clients to `z20+`), emitting `power-line`, `power-point`, `power-portal`, `power-polygon`, `power-polygon-outline`, and `power-junction`.
  - `04_history_tile_function.sql`: Martin `power_history_tile(z, x, y)` MVT function (`z0–z14`) serving temporal full-history tiles on demand with live schema parity.
  - `05_history_outbox.sql`: `power_history_dirty` outbox table and statement-level triggers capturing live `osm2pgsql` mutations for continuous history sync.
  - `06_grid_outbox.sql`: `power_grid_dirty` outbox table and triggers capturing line, point, polygon, and circuit mutations for real-time Stage 1 delta and fast Stage 2 grid updates.
- **`src/worker/`**: Rust daemon (`powermap-worker run`) + `osm2pgsql` v2 container handling unified `.osm.pbf`/`.osh.pbf` bootstrap, `sqlx` migrations, 60-second `osm2pgsql-replication` updates, real-time Stage 1 delta + fast Stage 2 grid updates with scoped Stage 3 feature inheritance, 5-minute continuous history sync, 15-minute `power_line_lowzoom` and 6-hour `power_{line,point}_history_lowzoom` concurrent refreshes, 6-hour full synchronous grid reconciliation, Prometheus `/metrics` + `/healthz`/`/readyz`, and operational maintenance commands under `powermap-worker ctl <status|query|backfill|compute-grids|refresh-lowzoom|sync-history|cluster-history>`.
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
