-- Phase 1a schema for the two-stage grid solver overhaul:
--   - Stage 1 electrical connectivity tables:
--       power_solved_circuit, power_solved_circuit_member, power_solved_circuit_edge
--   - Stage 2 weighted seam diagnostics:
--       power_grid_seams + colliding_seeds/seams columns on power_grid_stats
--   - Split-way circuit metadata on power_grid_line_split
--   - Convert power_circuit_summary from a materialized view to a regular indexed
--     table so Stage 1 (full and future real-time delta passes) can upsert
--     affected features immediately without full matview refreshes.
--
-- squawk-ignore-file require-concurrent-index-creation,ban-char-field,prefer-bigint-over-int

CREATE TABLE IF NOT EXISTS power_solved_circuit (
    circuit_id          bigint PRIMARY KEY,
    kind                text NOT NULL,
    is_synthetic        boolean NOT NULL,
    mode_reason         text,
    normally_open       boolean NOT NULL DEFAULT false,
    open_reason         text,
    grid_id             text,
    substation_osm_type char(1),
    substation_osm_id   bigint,
    bus_index           integer,
    bus_count           integer,
    max_voltage         integer,
    voltage_pretty      text,
    frequency           text,
    is_dc               boolean NOT NULL DEFAULT false,
    length_km           double precision NOT NULL DEFAULT 0.0,
    substation_names    text[],
    bbox                double precision[],
    anomaly_count       integer NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS power_solved_circuit_grid_idx
    ON power_solved_circuit (grid_id)
    WHERE grid_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS power_solved_circuit_sub_idx
    ON power_solved_circuit (substation_osm_type, substation_osm_id)
    WHERE substation_osm_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS power_solved_circuit_member (
    circuit_id  bigint NOT NULL,
    member_kind char(1) NOT NULL,
    osm_type    char(1) NOT NULL,
    osm_id      bigint NOT NULL,
    part_idx    bigint NOT NULL DEFAULT -1,
    PRIMARY KEY (circuit_id, member_kind, osm_type, osm_id, part_idx)
);

CREATE INDEX IF NOT EXISTS power_solved_circuit_member_lookup_idx
    ON power_solved_circuit_member (member_kind, osm_type, osm_id, part_idx);

CREATE TABLE IF NOT EXISTS power_solved_circuit_edge (
    circuit_a    bigint NOT NULL,
    circuit_b    bigint NOT NULL,
    link_kind    text NOT NULL,
    via_osm_type char(1),
    via_osm_id   bigint NOT NULL DEFAULT 0,
    weight       integer NOT NULL,
    PRIMARY KEY (circuit_a, circuit_b, link_kind, via_osm_id)
);

CREATE INDEX IF NOT EXISTS power_solved_circuit_edge_b_idx
    ON power_solved_circuit_edge (circuit_b);

CREATE TABLE IF NOT EXISTS power_grid_seams (
    seed_a       text NOT NULL,
    seed_b       text NOT NULL,
    corridor_idx integer NOT NULL,
    hop_idx      integer NOT NULL,
    element_kind text NOT NULL,
    circuit_id   bigint,
    osm_type     char(1),
    osm_id       bigint,
    reason       text NOT NULL,
    label        text,
    geom         geometry(Geometry, 3857) NOT NULL,
    bbox         double precision[],
    PRIMARY KEY (seed_a, seed_b, corridor_idx, hop_idx)
);

CREATE INDEX IF NOT EXISTS power_grid_seams_geom_idx
    ON power_grid_seams USING gist (geom);

DO $$
DECLARE
    cs_relkind "char";
    had_lowzoom boolean;
BEGIN
    IF to_regclass('public.power_grid_line_split') IS NOT NULL THEN
        ALTER TABLE power_grid_line_split ADD COLUMN IF NOT EXISTS circuit_ids text;
        ALTER TABLE power_grid_line_split ADD COLUMN IF NOT EXISTS circuits text;
    END IF;

    IF to_regclass('public.power_grid_stats') IS NOT NULL THEN
        ALTER TABLE power_grid_stats ADD COLUMN IF NOT EXISTS colliding_seeds text[];
        ALTER TABLE power_grid_stats ADD COLUMN IF NOT EXISTS seams jsonb;
    END IF;

    SELECT c.relkind INTO cs_relkind
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = 'public' AND c.relname = 'power_circuit_summary';

    IF cs_relkind = 'm' THEN
        had_lowzoom := (to_regclass('public.power_line_lowzoom') IS NOT NULL);

        DROP TABLE IF EXISTS power_circuit_summary_migrated;
        CREATE TABLE power_circuit_summary_migrated (
            member_kind char(1) NOT NULL,
            osm_type    char(1) NOT NULL,
            osm_id      bigint NOT NULL,
            circuit_ids text NOT NULL,
            circuits    text NOT NULL,
            PRIMARY KEY (member_kind, osm_type, osm_id)
        );

        INSERT INTO power_circuit_summary_migrated (member_kind, osm_type, osm_id, circuit_ids, circuits)
        SELECT member_kind, osm_type, osm_id, circuit_ids, circuits
        FROM power_circuit_summary;

        DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom;
        DROP MATERIALIZED VIEW power_circuit_summary;

        ALTER TABLE power_circuit_summary_migrated RENAME TO power_circuit_summary;
        ALTER INDEX power_circuit_summary_migrated_pkey RENAME TO power_circuit_summary_pkey;
        ANALYZE power_circuit_summary;

        IF had_lowzoom AND to_regclass('public.power_line') IS NOT NULL THEN
            CREATE MATERIALIZED VIEW power_line_lowzoom AS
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

            CREATE UNIQUE INDEX power_line_lowzoom_uidx
                ON power_line_lowzoom (id);
            CREATE INDEX power_line_lowzoom_z0_idx
                ON power_line_lowzoom USING gist (geom)
                WHERE max_voltage >= 200000 OR is_dc;
            CREATE INDEX power_line_lowzoom_z5_idx
                ON power_line_lowzoom USING gist (geom);
            ANALYZE power_line_lowzoom;
        END IF;
    ELSIF cs_relkind IS NULL THEN
        CREATE TABLE power_circuit_summary (
            member_kind char(1) NOT NULL,
            osm_type    char(1) NOT NULL,
            osm_id      bigint NOT NULL,
            circuit_ids text NOT NULL,
            circuits    text NOT NULL,
            PRIMARY KEY (member_kind, osm_type, osm_id)
        );
    END IF;
END
$$;
