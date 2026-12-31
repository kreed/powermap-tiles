-- no-transaction
-- Build replacement partial GiST index covering transformer=variable_frequency (VFT)
-- alongside converter, normally_open switch, jumper=no, and line_management=cross.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_barriers_v2_idx
    ON power_point USING gist (geom)
    WHERE kind = 'converter'
       OR (kind = 'transformer' AND lower(trim(COALESCE(transformer, ''))) = 'variable_frequency')
       OR (osm_type = 'N' AND ((normally_open AND kind = 'switch') OR lower(trim(COALESCE(jumper, ''))) = 'no'))
       OR (
           osm_type = 'N'
           AND line_management IS NOT NULL
           AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
       );
