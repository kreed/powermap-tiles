-- Persist WGS84 junction coordinates on solved circuit edges so MVT summaries
-- can expose clickable per-bay junction points without a separate API.

ALTER TABLE power_solved_circuit_edge
    ADD COLUMN IF NOT EXISTS via_lon double precision,
    ADD COLUMN IF NOT EXISTS via_lat double precision;
