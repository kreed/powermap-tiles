-- no-transaction
-- Partial GiST index on active substation/plant/generator points (excluding 40M+ towers/poles)
-- for Stage 3 grid membership inheritance.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_grid_attach_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('substation', 'plant', 'generator')
      AND NOT disused AND NOT construction;
