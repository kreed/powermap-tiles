-- Lock-free materialized view for z0-z7 generalized transmission lines
-- (`power_line_lowzoom`, >=40 kV + DC). Refreshed every 15 minutes concurrently.
-- `power_circuit_summary` is a regular indexed table created in 01_indexes.sql
-- and maintained directly by the two-stage circuit/grid solver.
--
-- Initial matview indexes run on bootstrap in multi-statement scripts:
-- squawk-ignore-file require-concurrent-index-creation,ban-char-field

-- ---------------------------------------------------------------------------
-- power_line_lowzoom: z0-z7 generalized transmission lines (>=40 kV + DC).
-- Spatially bucketed (~500 km Web Mercator grid) and dumped to individual
-- LineStrings before simplification/subdivision so GEOS never processes an
-- entire global voltage class as a single giant MultiLineString.
-- Stores pre-subdivide line_length so sub-pixel stub filtering at low zooms
-- never drops short ST_Subdivide tail segments of long corridors.
-- ---------------------------------------------------------------------------
CREATE MATERIALIZED VIEW IF NOT EXISTS power_line_lowzoom AS
WITH line_parts AS (
    SELECT
        l.kind,
        COALESCE(l.max_voltage, 0) AS max_voltage,
        l.is_dc,
        l.construction,
        CASE WHEN sp.osm_id IS NOT NULL THEN sp.grid_id ELSE g.grid_id END AS grid_id,
        CASE
            WHEN sp.osm_id IS NOT NULL THEN
                CASE
                    WHEN sp.grid_ids IS NOT NULL AND cardinality(sp.grid_ids) > 1
                    THEN ';' || array_to_string(sp.grid_ids, ';') || ';'
                END
            ELSE
                CASE
                    WHEN g.grid_ids IS NOT NULL AND cardinality(g.grid_ids) > 1
                    THEN ';' || array_to_string(g.grid_ids, ';') || ';'
                END
        END AS grid_ids,
        COALESCE(sp.circuit_ids, cs.circuit_ids) AS circuit_ids,
        COALESCE(sp.geom, l.geom) AS geom
    FROM power_line l
    LEFT JOIN power_grid_line_split sp
        ON sp.osm_id = l.osm_id
    LEFT JOIN power_grid_membership g
        ON g.osm_type = 'W' AND g.osm_id = l.osm_id AND sp.osm_id IS NULL
    LEFT JOIN power_circuit_summary cs
        ON cs.member_kind = 'L' AND cs.osm_type = 'W' AND cs.osm_id = l.osm_id AND sp.osm_id IS NULL
    WHERE l.kind IN ('line', 'cable')
      AND (l.max_voltage >= 40000 OR l.is_dc)
      AND NOT l.disused
),
merged AS (
    SELECT
        kind,
        max_voltage,
        is_dc,
        construction,
        grid_id,
        grid_ids,
        circuit_ids,
        (ST_Dump(ST_LineMerge(ST_Collect(geom)))).geom AS geom
    FROM line_parts
    GROUP BY
        kind,
        max_voltage,
        is_dc,
        construction,
        grid_id,
        grid_ids,
        circuit_ids,
        floor(ST_X(ST_StartPoint(geom)) / 500000),
        floor(ST_Y(ST_StartPoint(geom)) / 500000)
),
subdivided AS (
    SELECT
        kind,
        max_voltage,
        is_dc,
        construction,
        grid_id,
        grid_ids,
        circuit_ids,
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
                || construction::text || '|' || COALESCE(grid_id, '') || '|'
                || COALESCE(grid_ids, '') || '|' || COALESCE(circuit_ids, '') || '|',
                'UTF8'
            ) || ST_AsBinary(geom)
        )::uuid AS id,
        kind,
        max_voltage,
        is_dc,
        construction,
        grid_id,
        grid_ids,
        circuit_ids,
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
    grid_ids,
    circuit_ids,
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
