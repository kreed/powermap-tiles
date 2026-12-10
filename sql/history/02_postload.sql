-- Post-COPY spatial indexes and low-zoom generalized materialized view for
-- historical power intervals. Mirrors sql/01_indexes.sql and sql/02_lowzoom.sql.
-- squawk-ignore-file require-concurrent-index-creation

CREATE INDEX IF NOT EXISTS power_line_history_geom_idx
    ON power_line_history USING gist (geom);

CREATE INDEX IF NOT EXISTS power_point_history_z5_idx
    ON power_point_history USING gist (geom)
    WHERE (kind = 'substation' AND (max_voltage >= 200000 OR is_dc))
       OR (kind = 'plant' AND capacity > 300000000);

CREATE INDEX IF NOT EXISTS power_point_history_z8_idx
    ON power_point_history USING gist (geom)
    WHERE (kind = 'substation' AND (max_voltage >= 40000 OR is_dc))
       OR (kind = 'plant' AND capacity > 30000000);

CREATE INDEX IF NOT EXISTS power_point_history_geom_idx
    ON power_point_history USING gist (geom);

-- Generalized z0-z7 transmission + unknown-voltage corridors grouped by
-- visual attributes + [vf, vt) so adjacent ways from the same day merge via
-- ST_LineMerge before simplification and subdivision.
CREATE MATERIALIZED VIEW IF NOT EXISTS power_line_history_lowzoom AS
WITH merged AS (
    SELECT
        l.kind,
        l.max_voltage,
        l.is_dc,
        l.construction,
        l.disused,
        l.vf,
        l.vt,
        (ST_Dump(ST_LineMerge(ST_Collect(l.geom)))).geom AS geom
    FROM power_line_history l
    WHERE l.kind IN ('line', 'cable')
      AND (l.max_voltage IS NULL OR l.max_voltage >= 40000)
    GROUP BY
        l.kind,
        l.max_voltage,
        l.is_dc,
        l.construction,
        l.disused,
        l.vf,
        l.vt,
        floor(ST_X(ST_StartPoint(l.geom)) / 500000),
        floor(ST_Y(ST_StartPoint(l.geom)) / 500000)
),
subdivided AS (
    SELECT
        kind,
        max_voltage,
        is_dc,
        construction,
        disused,
        vf,
        vt,
        ST_Length(geom) AS line_length,
        ST_Subdivide(
            ST_SimplifyPreserveTopology(geom, 250),
            256
        ) AS geom
    FROM merged
    WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom)
)
SELECT
    row_number() OVER () AS id,
    kind,
    max_voltage,
    is_dc,
    construction,
    disused,
    vf,
    vt,
    line_length,
    geom
FROM subdivided
WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom);

CREATE INDEX IF NOT EXISTS power_line_history_lowzoom_z0_idx
    ON power_line_history_lowzoom USING gist (geom)
    WHERE max_voltage >= 200000 OR is_dc;

CREATE INDEX IF NOT EXISTS power_line_history_lowzoom_z5_idx
    ON power_line_history_lowzoom USING gist (geom);

ANALYZE power_line_history;
ANALYZE power_point_history;
ANALYZE power_line_history_lowzoom;
