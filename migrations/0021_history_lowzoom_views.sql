-- Drop unrendered unknown-voltage (`max_voltage IS NULL`) lines from
-- `power_line_history_lowzoom` (style hides `< 40 kV`/unknown lines below z8)
-- and add compact `power_point_history_lowzoom` for z5-z9 major substations & plants.
DO $$
BEGIN
    IF to_regclass('public.power_line_history') IS NOT NULL
       AND to_regclass('public.power_line_history_lowzoom') IS NOT NULL
       AND EXISTS (
           SELECT 1
           FROM pg_matviews
           WHERE schemaname = 'public'
             AND matviewname = 'power_line_history_lowzoom'
             AND definition ILIKE '%max_voltage IS NULL%'
       ) THEN
        DROP MATERIALIZED VIEW IF EXISTS power_line_history_lowzoom_next;

        CREATE MATERIALIZED VIEW power_line_history_lowzoom_next AS
        WITH merged AS (
            SELECT
                l.kind,
                l.max_voltage,
                l.is_dc,
                l.construction,
                l.vf,
                l.vt,
                (ST_Dump(ST_LineMerge(ST_Collect(l.geom)))).geom AS geom
            FROM power_line_history l
            WHERE l.kind IN ('line', 'cable')
              AND (l.max_voltage >= 40000 OR l.is_dc)
              AND NOT l.disused
            GROUP BY
                l.kind,
                l.max_voltage,
                l.is_dc,
                l.construction,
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
                vf,
                vt,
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
                        kind || '|' || COALESCE(max_voltage::text, '') || '|' || is_dc::text || '|'
                        || construction::text || '|' || vf::text || '|' || vt::text || '|',
                        'UTF8'
                    ) || ST_AsBinary(geom)
                )::uuid AS id,
                kind,
                max_voltage,
                is_dc,
                construction,
                vf,
                vt,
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
            vf,
            vt,
            line_length,
            geom
        FROM hashed
        ORDER BY id, line_length DESC;

        CREATE UNIQUE INDEX power_line_history_lowzoom_next_uidx
            ON power_line_history_lowzoom_next (id);
        CREATE INDEX power_line_history_lowzoom_next_z0_idx
            ON power_line_history_lowzoom_next USING gist (geom)
            WHERE max_voltage >= 200000 OR is_dc;
        CREATE INDEX power_line_history_lowzoom_next_z5_idx
            ON power_line_history_lowzoom_next USING gist (geom);

        ANALYZE power_line_history_lowzoom_next;

        DROP MATERIALIZED VIEW power_line_history_lowzoom;
        ALTER MATERIALIZED VIEW power_line_history_lowzoom_next RENAME TO power_line_history_lowzoom;
        ALTER INDEX power_line_history_lowzoom_next_uidx RENAME TO power_line_history_lowzoom_uidx;
        ALTER INDEX power_line_history_lowzoom_next_z0_idx RENAME TO power_line_history_lowzoom_z0_idx;
        ALTER INDEX power_line_history_lowzoom_next_z5_idx RENAME TO power_line_history_lowzoom_z5_idx;

        IF to_regclass('public.powermap_meta') IS NOT NULL THEN
            INSERT INTO powermap_meta (key, value)
            VALUES ('history_lowzoom_refreshed_at', now()::text)
            ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
        END IF;
    END IF;

    IF to_regclass('public.power_point_history') IS NOT NULL
       AND to_regclass('public.power_point_history_lowzoom') IS NULL THEN
        DROP MATERIALIZED VIEW IF EXISTS power_point_history_lowzoom_next;

        CREATE MATERIALIZED VIEW power_point_history_lowzoom_next AS
        WITH deduped AS (
            SELECT DISTINCT ON (p.osm_type, p.osm_id, p.vf)
                p.osm_type,
                p.osm_id,
                p.kind,
                p.substation,
                p.location,
                p.construction,
                p.disused,
                p.max_voltage,
                p.voltage_pretty,
                p.frequency,
                p.is_dc,
                p.fuel,
                p.capacity,
                p.capacity_pretty,
                p.name,
                p.ref,
                p.refs,
                p.operator,
                p.operator_wikidata,
                p.start_date,
                p.wikidata,
                p.wikipedia,
                p.website,
                p.vf,
                p.vt,
                p.geom
            FROM power_point_history p
            WHERE (p.kind = 'substation' AND (p.max_voltage >= 40000 OR p.is_dc))
               OR (p.kind = 'plant' AND NOT p.disused AND p.capacity > 30000000)
            ORDER BY p.osm_type, p.osm_id, p.vf, p.vt DESC
        )
        SELECT *
        FROM deduped
        ORDER BY geom;

        CREATE UNIQUE INDEX power_point_history_lowzoom_next_uidx
            ON power_point_history_lowzoom_next (osm_type, osm_id, vf);
        CREATE INDEX power_point_history_lowzoom_next_z5_idx
            ON power_point_history_lowzoom_next USING gist (geom)
            WHERE (kind = 'substation' AND (max_voltage >= 200000 OR is_dc))
               OR (kind = 'plant' AND NOT disused AND capacity > 300000000);
        CREATE INDEX power_point_history_lowzoom_next_z8_idx
            ON power_point_history_lowzoom_next USING gist (geom);

        ANALYZE power_point_history_lowzoom_next;

        ALTER MATERIALIZED VIEW power_point_history_lowzoom_next RENAME TO power_point_history_lowzoom;
        ALTER INDEX power_point_history_lowzoom_next_uidx RENAME TO power_point_history_lowzoom_uidx;
        ALTER INDEX power_point_history_lowzoom_next_z5_idx RENAME TO power_point_history_lowzoom_z5_idx;
        ALTER INDEX power_point_history_lowzoom_next_z8_idx RENAME TO power_point_history_lowzoom_z8_idx;

        IF to_regclass('public.powermap_meta') IS NOT NULL THEN
            INSERT INTO powermap_meta (key, value)
            VALUES ('history_point_lowzoom_refreshed_at', now()::text)
            ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
        END IF;
    END IF;
END
$$;
