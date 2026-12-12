-- no-transaction
-- Create a single z10-z12 partial GiST index matching power_tile_points
-- (skipping tower/pole equipment nodes) without blocking live queries.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_z10_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('substation', 'plant', 'generator');
