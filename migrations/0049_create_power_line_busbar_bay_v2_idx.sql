-- no-transaction
-- Build replacement partial GiST index covering all conductor kinds with busbar/bay subtypes.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_line_busbar_bay_v2_idx
    ON power_line USING gist (geom)
    WHERE kind IN ('line', 'minor_line', 'cable', 'minor_cable')
      AND NOT is_dc AND NOT disused AND NOT construction
      AND COALESCE(line_subtype, '') IN ('busbar', 'bay');
