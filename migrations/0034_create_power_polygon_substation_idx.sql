-- no-transaction
-- Partial GiST index on active substation polygons so Stage 1 substation endpoint
-- matching and Stage 3 transition attachment avoid scanning plant/solar/switchgear polygons.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_polygon_substation_idx
    ON power_polygon USING gist (geom)
    WHERE kind = 'substation' AND NOT disused AND NOT construction;
