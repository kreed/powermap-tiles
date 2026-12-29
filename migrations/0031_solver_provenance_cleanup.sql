-- squawk-ignore-file ban-char-field
-- Stage 1 provenance cleanup:
--   - Persist orthogonal substation solver provenance (`power_solved_substation`:
--     role x detail + optional note) so even 0-bus substations (Converter · Coarse,
--     Transition, Standard · Coarse blocked by frequency conflict) have explicit
--     provenance in SQL and MVT tiles without re-parsing raw OSM tags.
--   - Persist `effective_km` (shared-pylon de-duplicated route length) on
--     `power_solved_circuit` so full and fast Stage 2 share one stats accumulator.

ALTER TABLE power_solved_circuit
    ADD COLUMN IF NOT EXISTS effective_km double precision NOT NULL DEFAULT 0.0;

UPDATE power_solved_circuit
SET effective_km = length_km
WHERE effective_km = 0.0 AND length_km > 0.0;

CREATE TABLE IF NOT EXISTS power_solved_substation (
    osm_type char(1) NOT NULL,
    osm_id   bigint NOT NULL,
    role     text NOT NULL,
    detail   text NOT NULL,
    note     text,
    PRIMARY KEY (osm_type, osm_id)
);
