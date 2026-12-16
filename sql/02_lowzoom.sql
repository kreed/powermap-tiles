-- Lock-free materialized view for z0-z7 generalized transmission lines (>=40 kV + DC).
-- Refreshed every 15 minutes via: REFRESH MATERIALIZED VIEW CONCURRENTLY power_line_lowzoom;
--
-- Spatially bucketed (~500 km Web Mercator grid) and dumped to individual
-- LineStrings before simplification/subdivision so GEOS never processes an
-- entire global voltage class as a single giant MultiLineString.
-- Stores pre-subdivide line_length so sub-pixel stub filtering at low zooms
-- never drops short ST_Subdivide tail segments of long corridors.
--
-- Initial matview indexes run on bootstrap in multi-statement scripts:
-- squawk-ignore-file require-concurrent-index-creation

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
      AND (l.max_voltage >= 40000 OR l.is_dc)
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
        ST_Length(geom) AS line_length,
        ST_Subdivide(
            ST_SimplifyPreserveTopology(geom, 250),
            256
        ) AS geom
    FROM merged
    WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom)
),
hashed AS (
    SELECT
        md5(
            convert_to(
                kind || '|' || max_voltage::text || '|' || is_dc::text || '|'
                || construction::text || '|' || COALESCE(grid_id, '') || '|',
                'UTF8'
            ) || ST_AsBinary(geom)
        )::uuid AS id,
        kind,
        max_voltage,
        is_dc,
        construction,
        grid_id,
        line_length,
        geom
    FROM subdivided
    WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom)
)
SELECT DISTINCT ON (id)
    id,
    kind,
    max_voltage,
    is_dc,
    construction,
    grid_id,
    line_length,
    geom
FROM hashed
ORDER BY id, line_length DESC;

CREATE UNIQUE INDEX IF NOT EXISTS power_line_lowzoom_uidx
    ON power_line_lowzoom (id);

CREATE INDEX IF NOT EXISTS power_line_lowzoom_z0_idx
    ON power_line_lowzoom USING gist (geom)
    WHERE max_voltage >= 200000 OR is_dc;

CREATE INDEX IF NOT EXISTS power_line_lowzoom_z5_idx
    ON power_line_lowzoom USING gist (geom);
