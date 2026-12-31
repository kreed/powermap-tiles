-- Baseline schema bootstrap for powermap-tiles.
-- Live OSM tables (`power_line`, `power_point`, `power_polygon`, `power_circuit`)
-- are created by `osm2pgsql` (`flex/power.lua`), historical archive tables/views by
-- `sql/history/01..03_*.sql`, and solver sidecars, indexes, matviews, tile
-- functions, and outbox triggers declaratively by `sql/00..06_*.sql`.

CREATE EXTENSION IF NOT EXISTS postgis;

CREATE TABLE IF NOT EXISTS powermap_meta (
    key   text PRIMARY KEY,
    value text NOT NULL
);
