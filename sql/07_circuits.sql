-- Derived materialized views and on-demand Martin MVT function (`/circuits/{z}/{x}/{y}`)
-- for OSM power circuit relations (`type=power + power=circuit` and legacy `type=route + route=power`,
-- treated identically).
--
-- Refreshed concurrently alongside `power_line_lowzoom` every 15 minutes.
-- Initial matview indexes run on bootstrap in multi-statement scripts:
-- squawk-ignore-file require-concurrent-index-creation,ban-char-field

-- ---------------------------------------------------------------------------
-- 1. power_circuit_geom: merged geometry, geodesic length, bbox, endpoint
--    substation names, and full relation metadata per circuit relation.
-- ---------------------------------------------------------------------------
CREATE MATERIALIZED VIEW IF NOT EXISTS power_circuit_geom AS
WITH direct_members AS (
    SELECT
        c.osm_id AS circuit_id,
        m->>'type' AS mtype,
        (m->>'id')::bigint AS mid,
        COALESCE(m->>'role', '') AS role
    FROM power_circuit c
    CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
),
-- Expand direct line ways plus 1 level of nested section/line sub-relations
expanded_ways AS (
    SELECT circuit_id, mid AS way_id
    FROM direct_members
    WHERE mtype = 'w'
      AND role NOT IN ('substation', 'sub_station', 'endpoint')
    UNION
    SELECT dm.circuit_id, (cm->>'id')::bigint AS way_id
    FROM direct_members dm
    JOIN power_circuit child ON child.osm_id = dm.mid
    CROSS JOIN LATERAL jsonb_array_elements(COALESCE(child.members, '[]'::jsonb)) AS cm
    WHERE dm.mtype = 'r'
      AND dm.role NOT IN ('substation', 'sub_station', 'endpoint')
      AND cm->>'type' = 'w'
      AND COALESCE(cm->>'role', '') NOT IN ('substation', 'sub_station', 'endpoint')
),
line_agg AS (
    SELECT
        ew.circuit_id,
        ST_LineMerge(ST_Collect(l.geom)) AS geom,
        round((sum(ST_Length(ST_Transform(l.geom, 4326)::geography)) / 1000.0)::numeric, 1)::double precision AS length_km
    FROM expanded_ways ew
    JOIN power_line l ON l.osm_id = ew.way_id
    GROUP BY ew.circuit_id
),
sub_agg AS (
    SELECT
        dm.circuit_id,
        array_agg(DISTINCT p.name ORDER BY p.name) FILTER (WHERE p.name IS NOT NULL AND p.name <> '') AS substation_names,
        ST_Collect(p.geom) AS sub_geom
    FROM direct_members dm
    JOIN power_point p
      ON p.kind = 'substation'
     AND p.osm_type = CASE dm.mtype WHEN 'w' THEN 'W'::char(1) WHEN 'r' THEN 'R'::char(1) END
     AND p.osm_id = dm.mid
    WHERE dm.mtype IN ('w', 'r')
      AND dm.role IN ('substation', 'sub_station', 'endpoint')
    GROUP BY dm.circuit_id
)
SELECT
    c.osm_id,
    c.construction,
    c.disused,
    c.normally_open,
    c.max_voltage,
    c.voltage_pretty,
    c.frequency,
    c.is_dc,
    c.cables,
    c.name,
    c.ref,
    c.refs,
    c.operator,
    c.operator_wikidata,
    c.start_date,
    c.wikidata,
    c.wikipedia,
    c.website,
    COALESCE(la.length_km, 0.0)::double precision AS length_km,
    sa.substation_names,
    CASE
        WHEN COALESCE(la.geom, sa.sub_geom) IS NOT NULL
         AND NOT ST_IsEmpty(COALESCE(la.geom, sa.sub_geom))
        THEN jsonb_build_array(
            round(ST_XMin(ST_Transform(ST_Envelope(COALESCE(la.geom, sa.sub_geom)), 4326))::numeric, 5),
            round(ST_YMin(ST_Transform(ST_Envelope(COALESCE(la.geom, sa.sub_geom)), 4326))::numeric, 5),
            round(ST_XMax(ST_Transform(ST_Envelope(COALESCE(la.geom, sa.sub_geom)), 4326))::numeric, 5),
            round(ST_YMax(ST_Transform(ST_Envelope(COALESCE(la.geom, sa.sub_geom)), 4326))::numeric, 5)
        )::text
    END AS bbox,
    la.geom
FROM power_circuit c
LEFT JOIN line_agg la ON la.circuit_id = c.osm_id
LEFT JOIN sub_agg sa ON sa.circuit_id = c.osm_id
WHERE la.geom IS NOT NULL OR sa.sub_geom IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS power_circuit_geom_uidx
    ON power_circuit_geom (osm_id);

CREATE INDEX IF NOT EXISTS power_circuit_geom_idx
    ON power_circuit_geom USING gist (geom)
    WHERE geom IS NOT NULL;

-- ---------------------------------------------------------------------------
-- 2. power_circuit_summary: lightweight per-feature circuit list joined by
--    power_tile_lines (`member_kind = 'L'`) and power_tile_points (`'S'`).
-- ---------------------------------------------------------------------------
CREATE MATERIALIZED VIEW IF NOT EXISTS power_circuit_summary AS
WITH direct_members AS (
    SELECT
        c.osm_id AS circuit_id,
        m->>'type' AS mtype,
        (m->>'id')::bigint AS mid,
        COALESCE(m->>'role', '') AS role
    FROM power_circuit c
    CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
),
member_links AS (
    -- Direct line ways
    SELECT
        'L'::char(1) AS member_kind,
        'W'::char(1) AS osm_type,
        dm.mid AS osm_id,
        dm.circuit_id
    FROM direct_members dm
    WHERE dm.mtype = 'w'
      AND dm.role NOT IN ('substation', 'sub_station', 'endpoint')
    UNION
    -- 1-level nested section/line sub-relation ways
    SELECT
        'L'::char(1) AS member_kind,
        'W'::char(1) AS osm_type,
        (cm->>'id')::bigint AS osm_id,
        dm.circuit_id
    FROM direct_members dm
    JOIN power_circuit child ON child.osm_id = dm.mid
    CROSS JOIN LATERAL jsonb_array_elements(COALESCE(child.members, '[]'::jsonb)) AS cm
    WHERE dm.mtype = 'r'
      AND dm.role NOT IN ('substation', 'sub_station', 'endpoint')
      AND cm->>'type' = 'w'
      AND COALESCE(cm->>'role', '') NOT IN ('substation', 'sub_station', 'endpoint')
    UNION
    -- Endpoint/member substations (closed ways & multipolygon relations)
    SELECT
        'S'::char(1) AS member_kind,
        CASE dm.mtype WHEN 'w' THEN 'W'::char(1) ELSE 'R'::char(1) END AS osm_type,
        dm.mid AS osm_id,
        dm.circuit_id
    FROM direct_members dm
    WHERE dm.mtype IN ('w', 'r')
      AND dm.role IN ('substation', 'sub_station', 'endpoint')
)
SELECT
    ml.member_kind,
    ml.osm_type,
    ml.osm_id,
    jsonb_agg(
        jsonb_strip_nulls(jsonb_build_object(
            'id', cg.osm_id,
            'name', cg.name,
            'ref', cg.ref,
            'subs', CASE
                WHEN cg.name IS NULL
                 AND cg.ref IS NULL
                 AND cg.substation_names IS NOT NULL
                 AND cardinality(cg.substation_names) > 0
                THEN to_jsonb(cg.substation_names)
            END,
            'v', cg.voltage_pretty,
            'mv', cg.max_voltage,
            'km', NULLIF(cg.length_km, 0.0),
            'bbox', cg.bbox::jsonb
        ))
        ORDER BY cg.max_voltage DESC NULLS LAST, cg.name NULLS LAST, cg.osm_id
    )::text AS circuits
FROM member_links ml
JOIN power_circuit_geom cg ON cg.osm_id = ml.circuit_id
GROUP BY ml.member_kind, ml.osm_type, ml.osm_id;

CREATE UNIQUE INDEX IF NOT EXISTS power_circuit_summary_uidx
    ON power_circuit_summary (member_kind, osm_type, osm_id);

-- ---------------------------------------------------------------------------
-- 3. power_circuit_substation: endpoint substation geometries per circuit for
--    highlighting substations alongside the selected circuit line.
-- ---------------------------------------------------------------------------
CREATE MATERIALIZED VIEW IF NOT EXISTS power_circuit_substation AS
WITH sub_links AS (
    SELECT DISTINCT
        c.osm_id AS circuit_id,
        CASE m->>'type' WHEN 'w' THEN 'W'::char(1) ELSE 'R'::char(1) END AS osm_type,
        (m->>'id')::bigint AS osm_id
    FROM power_circuit c
    CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
    WHERE m->>'type' IN ('w', 'r')
      AND COALESCE(m->>'role', '') IN ('substation', 'sub_station', 'endpoint')
)
SELECT DISTINCT ON (sl.circuit_id, sl.osm_type, sl.osm_id)
    sl.circuit_id,
    sl.osm_type,
    sl.osm_id,
    p.substation,
    p.max_voltage,
    p.voltage_pretty,
    p.frequency,
    p.is_dc,
    p.name,
    p.geom AS pt,
    poly.geom AS poly
FROM sub_links sl
JOIN power_circuit_geom cg ON cg.osm_id = sl.circuit_id
JOIN power_point p
  ON p.kind = 'substation'
 AND p.osm_type = sl.osm_type
 AND p.osm_id = sl.osm_id
LEFT JOIN power_polygon poly
  ON poly.kind = 'substation'
 AND poly.osm_type = sl.osm_type
 AND poly.osm_id = sl.osm_id
ORDER BY sl.circuit_id, sl.osm_type, sl.osm_id;

CREATE UNIQUE INDEX IF NOT EXISTS power_circuit_substation_uidx
    ON power_circuit_substation (circuit_id, osm_type, osm_id);

CREATE INDEX IF NOT EXISTS power_circuit_substation_pt_idx
    ON power_circuit_substation USING gist (pt);

CREATE INDEX IF NOT EXISTS power_circuit_substation_poly_idx
    ON power_circuit_substation USING gist (poly)
    WHERE poly IS NOT NULL;

-- ---------------------------------------------------------------------------
-- 4. Martin PostGIS MVT function source: /circuits/{z}/{x}/{y}
--    Fetched on demand only when a user highlights/inspects a circuit relation.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_circuit_tile(z integer, x integer, y integer)
RETURNS bytea
LANGUAGE plpgsql
STABLE
PARALLEL SAFE
AS $$
DECLARE
    bounds       geometry;
    mvt_unit     double precision;
    simplify_tol double precision;
    buf          integer;
    mvt_lines    bytea;
    mvt_sub_pts  bytea;
    mvt_sub_poly bytea;
BEGIN
    IF z < 0 OR z > 14 THEN
        RETURN ''::bytea;
    END IF;

    IF to_regclass('public.power_circuit_geom') IS NULL THEN
        RETURN ''::bytea;
    END IF;

    bounds       := ST_TileEnvelope(z, x, y);
    mvt_unit     := power_mvt_unit(z);
    simplify_tol := power_line_simplify_tol(z, mvt_unit);
    buf          := power_line_buffer(z);

    SELECT ST_AsMVT(q, 'circuit-line', 4096, 'geom') INTO mvt_lines
    FROM (
        SELECT
            cg.osm_id,
            'R'::text AS osm_type,
            'circuit'::text AS kind,
            cg.construction,
            cg.disused,
            cg.normally_open,
            cg.max_voltage,
            cg.voltage_pretty,
            cg.frequency,
            cg.is_dc,
            cg.cables,
            cg.name,
            cg.ref,
            cg.refs::text AS refs,
            cg.operator,
            cg.operator_wikidata,
            cg.start_date,
            cg.wikidata,
            cg.wikipedia,
            cg.website,
            cg.length_km,
            CASE
                WHEN cg.substation_names IS NOT NULL AND cardinality(cg.substation_names) > 0
                THEN to_json(cg.substation_names)::text
            END AS substations,
            cg.bbox,
            ST_AsMVTGeom(
                CASE
                    WHEN simplify_tol > 0 THEN ST_Simplify(cg.geom, simplify_tol)
                    ELSE cg.geom
                END,
                bounds,
                4096,
                buf,
                true
            ) AS geom
        FROM power_circuit_geom cg
        WHERE cg.geom IS NOT NULL
          AND cg.geom && bounds
        ORDER BY cg.max_voltage NULLS FIRST, cg.osm_id
    ) q
    WHERE q.geom IS NOT NULL;

    IF z >= 5 THEN
        SELECT ST_AsMVT(q, 'circuit-substation-point', 4096, 'geom') INTO mvt_sub_pts
        FROM (
            SELECT
                s.circuit_id,
                s.osm_type AS sub_osm_type,
                s.osm_id AS sub_osm_id,
                s.name AS sub_name,
                s.max_voltage AS sub_max_voltage,
                s.voltage_pretty AS sub_voltage_pretty,
                s.is_dc AS sub_is_dc,
                power_substation_is_hvdc(s.substation, s.frequency, s.is_dc) AS sub_is_hvdc,
                cg.osm_id,
                'R'::text AS osm_type,
                'circuit'::text AS kind,
                cg.construction,
                cg.disused,
                cg.normally_open,
                cg.max_voltage,
                cg.voltage_pretty,
                cg.frequency,
                cg.is_dc,
                cg.cables,
                cg.name,
                cg.ref,
                cg.refs::text AS refs,
                cg.operator,
                cg.operator_wikidata,
                cg.start_date,
                cg.wikidata,
                cg.wikipedia,
                cg.website,
                cg.length_km,
                CASE
                    WHEN cg.substation_names IS NOT NULL AND cardinality(cg.substation_names) > 0
                    THEN to_json(cg.substation_names)::text
                END AS substations,
                cg.bbox,
                ST_AsMVTGeom(s.pt, bounds, 4096, 128, true) AS geom
            FROM power_circuit_substation s
            JOIN power_circuit_geom cg ON cg.osm_id = s.circuit_id
            WHERE s.pt && bounds
            ORDER BY s.max_voltage NULLS FIRST, s.circuit_id
        ) q
        WHERE q.geom IS NOT NULL;
    END IF;

    IF z >= 11 THEN
        SELECT ST_AsMVT(q, 'circuit-substation-polygon', 4096, 'geom') INTO mvt_sub_poly
        FROM (
            SELECT
                s.circuit_id,
                s.osm_type,
                s.osm_id,
                s.name,
                s.max_voltage,
                s.is_dc,
                power_substation_is_hvdc(s.substation, s.frequency, s.is_dc) AS is_hvdc,
                ST_AsMVTGeom(s.poly, bounds, 4096, 2, true) AS geom
            FROM power_circuit_substation s
            WHERE s.poly IS NOT NULL
              AND s.poly && bounds
        ) q
        WHERE q.geom IS NOT NULL;
    END IF;

    RETURN COALESCE(mvt_lines, ''::bytea)
        || COALESCE(mvt_sub_pts, ''::bytea)
        || COALESCE(mvt_sub_poly, ''::bytea);
END;
$$;

COMMENT ON FUNCTION power_circuit_tile(integer, integer, integer) IS $tj${
  "description": "ΩSM (ohmsm.org) — On-demand OpenStreetMap power circuit relation geometries and endpoint substations",
  "minzoom": 0,
  "maxzoom": 14,
  "attribution": "© OpenStreetMap contributors",
  "vector_layers": [
    {"id": "circuit-line", "minzoom": 0, "maxzoom": 14, "fields": {}},
    {"id": "circuit-substation-point", "minzoom": 5, "maxzoom": 14, "fields": {}},
    {"id": "circuit-substation-polygon", "minzoom": 11, "maxzoom": 14, "fields": {}}
  ]
}$tj$;
