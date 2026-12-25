-- Replace the separate `/circuits` MVT views (`power_circuit_geom`,
-- `power_circuit_substation`, `power_circuit_tile`) with a single self-contained
-- `power_circuit_summary` view carrying `circuit_ids` + full relation JSON, and
-- expose `circuit_ids` on `power_line_lowzoom` for instant z0-z20 highlighting.
DO $$
BEGIN
    IF to_regclass('public.power_circuit') IS NOT NULL
       AND to_regclass('public.power_line') IS NOT NULL
       AND to_regclass('public.power_point') IS NOT NULL THEN

        IF to_regclass('public.power_circuit_summary') IS NULL
           OR NOT EXISTS (
               SELECT 1
               FROM pg_attribute
               WHERE attrelid = to_regclass('public.power_circuit_summary')
                 AND attname = 'circuit_ids'
                 AND NOT attisdropped
           ) THEN
            DROP MATERIALIZED VIEW IF EXISTS power_circuit_summary_next;

            CREATE MATERIALIZED VIEW power_circuit_summary_next AS
            WITH direct_members AS (
                SELECT
                    c.osm_id AS circuit_id,
                    m->>'type' AS mtype,
                    (m->>'id')::bigint AS mid,
                    COALESCE(m->>'role', '') AS role
                FROM power_circuit c
                CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
            ),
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
                    ST_Extent(l.geom)::geometry AS env,
                    round((sum(ST_Length(ST_Transform(l.geom, 4326)::geography)) / 1000.0)::numeric, 1)::double precision AS length_km
                FROM expanded_ways ew
                JOIN power_line l ON l.osm_id = ew.way_id
                GROUP BY ew.circuit_id
            ),
            sub_agg AS (
                SELECT
                    dm.circuit_id,
                    array_agg(DISTINCT p.name ORDER BY p.name) FILTER (WHERE p.name IS NOT NULL AND p.name <> '') AS substation_names,
                    ST_Extent(p.geom)::geometry AS env
                FROM direct_members dm
                JOIN power_point p
                  ON p.kind = 'substation'
                 AND p.osm_type = CASE dm.mtype WHEN 'w' THEN 'W'::char(1) WHEN 'r' THEN 'R'::char(1) END
                 AND p.osm_id = dm.mid
                WHERE dm.mtype IN ('w', 'r')
                  AND dm.role IN ('substation', 'sub_station', 'endpoint')
                GROUP BY dm.circuit_id
            ),
            circuit_info AS (
                SELECT
                    c.osm_id,
                    c.max_voltage,
                    c.name,
                    jsonb_strip_nulls(jsonb_build_object(
                        'id', c.osm_id,
                        'name', c.name,
                        'ref', c.ref,
                        'refs', c.refs,
                        'v', c.voltage_pretty,
                        'mv', c.max_voltage,
                        'freq', c.frequency,
                        'dc', NULLIF(c.is_dc, false),
                        'cables', c.cables,
                        'op', c.operator,
                        'op_wd', c.operator_wikidata,
                        'start', c.start_date,
                        'open', NULLIF(c.normally_open, false),
                        'const', NULLIF(c.construction, false),
                        'disused', NULLIF(c.disused, false),
                        'km', NULLIF(COALESCE(la.length_km, 0.0), 0.0),
                        'subs', CASE
                            WHEN sa.substation_names IS NOT NULL AND cardinality(sa.substation_names) > 0
                            THEN to_jsonb(sa.substation_names)
                        END,
                        'wd', c.wikidata,
                        'wp', c.wikipedia,
                        'web', c.website,
                        'bbox', CASE
                            WHEN COALESCE(la.env, sa.env) IS NOT NULL
                            THEN jsonb_build_array(
                                round(ST_XMin(ST_Transform(ST_SetSRID(COALESCE(la.env, sa.env), 3857), 4326))::numeric, 5),
                                round(ST_YMin(ST_Transform(ST_SetSRID(COALESCE(la.env, sa.env), 3857), 4326))::numeric, 5),
                                round(ST_XMax(ST_Transform(ST_SetSRID(COALESCE(la.env, sa.env), 3857), 4326))::numeric, 5),
                                round(ST_YMax(ST_Transform(ST_SetSRID(COALESCE(la.env, sa.env), 3857), 4326))::numeric, 5)
                            )
                        END
                    )) AS info
                FROM power_circuit c
                LEFT JOIN line_agg la ON la.circuit_id = c.osm_id
                LEFT JOIN sub_agg sa ON sa.circuit_id = c.osm_id
                WHERE la.env IS NOT NULL OR sa.env IS NOT NULL
            ),
            member_links AS (
                SELECT 'L'::char(1) AS member_kind, 'W'::char(1) AS osm_type, ew.way_id AS osm_id, ew.circuit_id
                FROM expanded_ways ew
                UNION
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
                ';' || string_agg(ci.osm_id::text, ';' ORDER BY ci.osm_id) || ';' AS circuit_ids,
                jsonb_agg(
                    ci.info
                    ORDER BY ci.max_voltage DESC NULLS LAST, ci.name NULLS LAST, ci.osm_id
                )::text AS circuits
            FROM member_links ml
            JOIN circuit_info ci ON ci.osm_id = ml.circuit_id
            GROUP BY ml.member_kind, ml.osm_type, ml.osm_id;

            CREATE UNIQUE INDEX power_circuit_summary_next_uidx
                ON power_circuit_summary_next (member_kind, osm_type, osm_id);
            ANALYZE power_circuit_summary_next;

            DROP MATERIALIZED VIEW IF EXISTS power_circuit_summary;
            ALTER MATERIALIZED VIEW power_circuit_summary_next RENAME TO power_circuit_summary;
            ALTER INDEX power_circuit_summary_next_uidx RENAME TO power_circuit_summary_uidx;
        END IF;

        IF to_regclass('public.power_line_lowzoom') IS NOT NULL
           AND NOT EXISTS (
               SELECT 1
               FROM pg_attribute
               WHERE attrelid = to_regclass('public.power_line_lowzoom')
                 AND attname = 'circuit_ids'
                 AND NOT attisdropped
           ) THEN
            DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom_next;

            CREATE MATERIALIZED VIEW power_line_lowzoom_next AS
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
                    cs.circuit_ids,
                    COALESCE(sp.geom, l.geom) AS geom
                FROM power_line l
                LEFT JOIN power_grid_line_split sp
                    ON sp.osm_id = l.osm_id
                LEFT JOIN power_grid_membership g
                    ON g.osm_type = 'W' AND g.osm_id = l.osm_id AND sp.osm_id IS NULL
                LEFT JOIN power_circuit_summary cs
                    ON cs.member_kind = 'L' AND cs.osm_type = 'W' AND cs.osm_id = l.osm_id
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

            CREATE UNIQUE INDEX power_line_lowzoom_next_uidx
                ON power_line_lowzoom_next (id);
            CREATE INDEX power_line_lowzoom_next_z0_idx
                ON power_line_lowzoom_next USING gist (geom)
                WHERE max_voltage >= 200000 OR is_dc;
            CREATE INDEX power_line_lowzoom_next_z5_idx
                ON power_line_lowzoom_next USING gist (geom);
            ANALYZE power_line_lowzoom_next;

            DROP MATERIALIZED VIEW power_line_lowzoom;
            ALTER MATERIALIZED VIEW power_line_lowzoom_next RENAME TO power_line_lowzoom;
            ALTER INDEX power_line_lowzoom_next_uidx RENAME TO power_line_lowzoom_uidx;
            ALTER INDEX power_line_lowzoom_next_z0_idx RENAME TO power_line_lowzoom_z0_idx;
            ALTER INDEX power_line_lowzoom_next_z5_idx RENAME TO power_line_lowzoom_z5_idx;
        END IF;
    END IF;

    DROP FUNCTION IF EXISTS power_circuit_tile(integer, integer, integer);
    DROP MATERIALIZED VIEW IF EXISTS power_circuit_substation;
    DROP MATERIALIZED VIEW IF EXISTS power_circuit_geom;
END
$$;
