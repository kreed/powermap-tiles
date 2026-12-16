-- Add multi-grid membership (`grid_ids text[]`) for shared-pylon multi-circuit
-- ways and dual-grid substations/plants, plus `power_grid_line_split` for
-- unsplit ways spanning interior electrical barriers.
-- Also performs a zero-downtime swap of `power_line_lowzoom` when present so
-- z0-z7 tiles immediately project `grid_ids` and honor split line geometries.

CREATE TABLE IF NOT EXISTS power_grid_line_split (
    osm_id   bigint NOT NULL,
    part_idx bigint NOT NULL,
    grid_id  text,
    grid_ids text[],
    geom     geometry(LineString, 3857) NOT NULL,
    PRIMARY KEY (osm_id, part_idx)
);

DO $$
BEGIN
    IF to_regclass('public.power_grid_membership') IS NOT NULL THEN
        ALTER TABLE power_grid_membership ADD COLUMN IF NOT EXISTS grid_ids text[];
    END IF;

    IF to_regclass('public.power_line_lowzoom') IS NOT NULL
       AND NOT EXISTS (
           SELECT 1
           FROM pg_attribute
           WHERE attrelid = to_regclass('public.power_line_lowzoom')
             AND attname = 'grid_ids'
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
                COALESCE(sp.geom, l.geom) AS geom
            FROM power_line l
            LEFT JOIN power_grid_line_split sp
                ON sp.osm_id = l.osm_id
            LEFT JOIN power_grid_membership g
                ON g.osm_type = 'W' AND g.osm_id = l.osm_id AND sp.osm_id IS NULL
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
                (ST_Dump(ST_LineMerge(ST_Collect(geom)))).geom AS geom
            FROM line_parts
            GROUP BY
                kind,
                max_voltage,
                is_dc,
                construction,
                grid_id,
                grid_ids,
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
                        || COALESCE(grid_ids, '') || '|',
                        'UTF8'
                    ) || ST_AsBinary(geom)
                )::uuid AS id,
                kind,
                max_voltage,
                is_dc,
                construction,
                grid_id,
                grid_ids,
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
END
$$;
