-- no-transaction
-- Replace the unused power_point_major_idx (substations+plants only) and
-- power_point_gen_idx (generators only) with a single partial GiST index
-- matching power_tile_points' z10-z12 query (skipping towers/poles/equipment).
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_z10_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('substation', 'plant', 'generator');

DROP INDEX CONCURRENTLY IF EXISTS power_point_major_idx;
DROP INDEX CONCURRENTLY IF EXISTS power_point_gen_idx;
