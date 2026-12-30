-- no-transaction
-- Tiny partial GiST index covering only electrical barrier and line_management=cross
-- points (~4.4k rows planet-wide) so Stage 1 fetch avoids scanning 48M+ towers/poles.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_barriers_idx
    ON power_point USING gist (geom)
    WHERE kind = 'converter'
       OR (osm_type = 'N' AND ((normally_open AND kind = 'switch') OR lower(trim(COALESCE(jumper, ''))) = 'no'))
       OR (
           osm_type = 'N'
           AND line_management IS NOT NULL
           AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
       );
