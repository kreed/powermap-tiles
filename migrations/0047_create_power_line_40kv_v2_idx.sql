-- no-transaction
-- Build replacement partial GiST index covering all conductor kinds at >=40 kV or DC
-- now that flex/power.lua preserves raw OSM line/minor_line/cable/minor_cable kinds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_line_40kv_v2_idx
    ON power_line USING gist (geom)
    WHERE kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND (max_voltage >= 40000 OR is_dc);
