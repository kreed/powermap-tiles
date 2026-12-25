-- Rebuild `power_circuit_summary` to include endpoint `subs` fallback labels
-- when a circuit relation has neither `name` nor `ref`.
DO $$
BEGIN
    IF to_regclass('public.power_circuit_geom') IS NOT NULL
       AND to_regclass('public.power_circuit_summary') IS NOT NULL
       AND NOT EXISTS (
           SELECT 1
           FROM pg_matviews
           WHERE schemaname = 'public'
             AND matviewname = 'power_circuit_summary'
             AND definition ILIKE '%substation_names%'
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

        CREATE UNIQUE INDEX power_circuit_summary_next_uidx
            ON power_circuit_summary_next (member_kind, osm_type, osm_id);
        ANALYZE power_circuit_summary_next;

        DROP MATERIALIZED VIEW power_circuit_summary;
        ALTER MATERIALIZED VIEW power_circuit_summary_next RENAME TO power_circuit_summary;
        ALTER INDEX power_circuit_summary_next_uidx RENAME TO power_circuit_summary_uidx;
    END IF;
END
$$;
