-- Lock-free materialized view for z0-z5 generalized high-voltage lines.
-- Refreshed every 15 minutes via: REFRESH MATERIALIZED VIEW CONCURRENTLY power_line_lowzoom;
--
-- Spatially bucketed (~500 km Web Mercator grid) and dumped to individual
-- LineStrings before simplification/subdivision so GEOS never processes an
-- entire global voltage class as a single giant MultiLineString.

DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_matviews
        WHERE schemaname = 'public'
          AND matviewname = 'power_line_lowzoom'
          AND definition NOT ILIKE '%st_dump%'
    ) THEN
        DROP MATERIALIZED VIEW power_line_lowzoom;
    END IF;
END
$$;

CREATE MATERIALIZED VIEW IF NOT EXISTS power_line_lowzoom AS
WITH merged AS (
    SELECT
        l.kind,
        COALESCE(l.max_voltage, 0) AS max_voltage,
        l.is_dc,
        l.construction,
        g.grid_id,
        (ST_Dump(ST_LineMerge(ST_Collect(l.geom)))).geom AS geom
    FROM power_line l
    LEFT JOIN power_grid_membership g
        ON g.osm_type = 'W' AND g.osm_id = l.osm_id
    WHERE l.kind IN ('line', 'cable')
      AND (l.max_voltage >= 100000 OR l.is_dc)
      AND NOT l.disused
    GROUP BY
        l.kind,
        COALESCE(l.max_voltage, 0),
        l.is_dc,
        l.construction,
        g.grid_id,
        floor(ST_X(ST_StartPoint(l.geom)) / 500000),
        floor(ST_Y(ST_StartPoint(l.geom)) / 500000)
),
subdivided AS (
    SELECT
        kind,
        max_voltage,
        is_dc,
        construction,
        grid_id,
        ST_Subdivide(
            ST_SimplifyPreserveTopology(geom, 500),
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
    grid_id,
    geom
FROM subdivided
WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom);

CREATE UNIQUE INDEX IF NOT EXISTS power_line_lowzoom_uidx
    ON power_line_lowzoom (id);

CREATE INDEX IF NOT EXISTS power_line_lowzoom_z0_idx
    ON power_line_lowzoom USING gist (geom)
    WHERE max_voltage >= 300000 OR is_dc;

CREATE INDEX IF NOT EXISTS power_line_lowzoom_z3_idx
    ON power_line_lowzoom USING gist (geom)
    WHERE max_voltage >= 100000 OR is_dc;
