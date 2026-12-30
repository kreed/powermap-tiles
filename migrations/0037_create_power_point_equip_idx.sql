-- no-transaction
-- Partial GiST index on active substation equipment points (~446k rows) so Stage 1
-- detailed-yard classification and unsplit-line span checks avoid the 48M-row point index.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_equip_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('switch', 'transformer', 'compensator')
      AND NOT disused AND NOT construction;
