# powermap-tiles

Vector tile backend and deployable appliance for worldwide OpenStreetMap electricity infrastructure with minutely updates.

## Architecture

- **`flex/power.lua`**: `osm2pgsql` v2 Flex output schema producing three unified EPSG:3857 tables (`power_line`, `power_point` with `pole_of_inaccessibility` labels and `type=site` centroids, and lean `power_polygon` fills).
- **`migrations/`**: One-time, imperative SQL migrations embedded via `sqlx::migrate!` and tracked by version + checksum in `_sqlx_migrations` (never edit a migration after it merges).
- **`sql/`**: Declarative, repeatable PostGIS 3.6 / PostgreSQL 18 definitions re-applied idempotently on every worker startup (edited in place):
  - `01_indexes.sql`: Partial GiST indexes and `power_grid_membership` sidecar table.
  - `02_lowzoom.sql`: Lock-free `power_line_lowzoom` materialized view (`z0–z5`).
  - `03_tile_function.sql`: Martin `power_tile(z, x, y)` MVT function (`z0–z14`, overzoomed by clients to `z20+`).
- **`worker/`**: Single Rust daemon (`powermap-worker`) + `osm2pgsql` v2 container handling initial PBF bootstrap, `sqlx` migrations, 60-second `osm2pgsql-replication` updates, 15-minute `REFRESH MATERIALIZED VIEW CONCURRENTLY power_line_lowzoom`, and Prometheus `/metrics` + `/healthz`/`/readyz`.
- **`charts/powermap/`**: Cloud-agnostic OCI Helm chart (`martin` + `powermap-worker` + flatnodes PVC + optional `Ingress`), with `files/martin.yaml` shared by both Helm and `docker-compose.yml`.
- **`bench/`**: Stratified `k6` tile-generation load test (`tiles.json` for planet, `tiles-luxembourg.json` for CI/local) and `EXPLAIN (ANALYZE, BUFFERS)` helper.

## `migrations/` vs `sql/`

`powermap-worker` runs `migrations/` first and `sql/` second on every startup (and after initial `osm2pgsql` bootstrap):

- **Put it in `migrations/` (`NNNN_description.sql`)** when it is a **one-time state transition** on existing databases:
  - `ALTER TABLE` changes to tables owned by `flex/power.lua` (`ADD COLUMN`, `DROP COLUMN`, type changes)
  - Data backfills or cleanups
  - Dropping/rebuilding objects PostgreSQL cannot update in place (such as materialized views) before `sql/` recreates them
- **Put it in `sql/`** when it is a **declarative, repeatable definition** that should stay in sync with code without adding a numbered migration per edit:
  - Functions (`CREATE OR REPLACE FUNCTION power_tile(...)`)
  - Sidecar tables, partial indexes, and materialized view definitions (`CREATE ... IF NOT EXISTS`)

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
