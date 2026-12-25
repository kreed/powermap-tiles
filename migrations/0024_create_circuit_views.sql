-- Create derived circuit relation materialized views (`power_circuit_geom`,
-- `power_circuit_summary`, `power_circuit_substation`) before `03_tile_function.sql`
-- and `07_circuits.sql` are applied on startup.
DO $$
BEGIN
    IF to_regclass('public.power_circuit') IS NOT NULL
       AND to_regclass('public.power_line') IS NOT NULL
       AND to_regclass('public.power_point') IS NOT NULL
       AND to_regclass('public.power_polygon') IS NOT NULL THEN

        IF to_regclass('public.power_circuit_geom') IS NULL THEN
            CREATE MATERIALIZED VIEW power_circuit_geom AS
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

            CREATE UNIQUE INDEX power_circuit_geom_uidx
                ON power_circuit_geom (osm_id);
            CREATE INDEX power_circuit_geom_idx
                ON power_circuit_geom USING gist (geom)
                WHERE geom IS NOT NULL;
            ANALYZE power_circuit_geom;
        END IF;

        IF to_regclass('public.power_circuit_summary') IS NULL THEN
            CREATE MATERIALIZED VIEW power_circuit_summary AS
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
                SELECT
                    'L'::char(1) AS member_kind,
                    'W'::char(1) AS osm_type,
                    dm.mid AS osm_id,
                    dm.circuit_id
                FROM direct_members dm
                WHERE dm.mtype = 'w'
                  AND dm.role NOT IN ('substation', 'sub_station', 'endpoint')
                UNION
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

            CREATE UNIQUE INDEX power_circuit_summary_uidx
                ON power_circuit_summary (member_kind, osm_type, osm_id);
            ANALYZE power_circuit_summary;
        END IF;

        IF to_regclass('public.power_circuit_substation') IS NULL THEN
            CREATE MATERIALIZED VIEW power_circuit_substation AS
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

            CREATE UNIQUE INDEX power_circuit_substation_uidx
                ON power_circuit_substation (circuit_id, osm_type, osm_id);
            CREATE INDEX power_circuit_substation_pt_idx
                ON power_circuit_substation USING gist (pt);
            CREATE INDEX power_circuit_substation_poly_idx
                ON power_circuit_substation USING gist (poly)
                WHERE poly IS NOT NULL;
            ANALYZE power_circuit_substation;
        END IF;
    END IF;
END
$$;
