-- no-transaction
-- Partial GiST index on active AC busbar/bay lines (~218k rows vs 3.18M power_line rows)
-- so Stage 1 substation detailed-yard classification avoids scanning distribution lines.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_line_busbar_bay_idx
    ON power_line USING gist (geom)
    WHERE kind IN ('line', 'cable')
      AND NOT is_dc AND NOT disused AND NOT construction
      AND COALESCE(line_subtype, '') IN ('busbar', 'bay');
