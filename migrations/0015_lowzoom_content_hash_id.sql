-- Zero-downtime atomic swap of existing low-zoom materialized views from
-- `row_number() OVER ()` (bigint) to deterministic content-hash `uuid` IDs
-- with `DISTINCT ON (id)` deduplication so lock-free refreshes only mutate
-- changed segments instead of rewriting the entire view and GiST indexes.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_attribute
        WHERE attrelid = to_regclass('public.power_line_lowzoom')
          AND attname = 'id'
          AND NOT attisdropped
          AND atttypid <> 'uuid'::regtype
    ) THEN
        DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom_next;

        CREATE MATERIALIZED VIEW power_line_lowzoom_next AS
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

    IF EXISTS (
        SELECT 1
        FROM pg_attribute
        WHERE attrelid = to_regclass('public.power_line_history_lowzoom')
          AND attname = 'id'
          AND NOT attisdropped
          AND atttypid <> 'uuid'::regtype
    ) AND to_regclass('public.power_line_history') IS NOT NULL THEN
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
              AND (l.max_voltage IS NULL OR l.max_voltage >= 40000 OR l.is_dc)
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
    END IF;
END
$$;
