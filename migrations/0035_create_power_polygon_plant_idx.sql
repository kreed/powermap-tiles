-- no-transaction
-- Partial GiST index on active plant polygons for Stage 3 grid inheritance.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_polygon_plant_idx
    ON power_polygon USING gist (geom)
    WHERE kind = 'plant' AND NOT disused AND NOT construction;
