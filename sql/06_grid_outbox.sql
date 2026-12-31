-- Outbox table and statement-level triggers capturing topology- and circuit-relevant
-- osm2pgsql mutations on power_line, power_point, power_polygon, and power_circuit
-- for real-time Stage 1 circuit delta passes and fast Stage 2 grid updates.
-- Idempotent: safe to re-run on worker startup.
-- squawk-ignore-file ban-char-field

CREATE TABLE IF NOT EXISTS power_grid_dirty (
    table_kind  char(1)     NOT NULL, -- 'L' (line), 'P' (point), 'G' (polygon), 'C' (circuit)
    osm_type    char(1)     NOT NULL, -- 'N', 'W', 'R'
    osm_id      bigint      NOT NULL,
    geom        geometry(Geometry, 3857),
    way_ids     bigint[],
    dirty_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (table_kind, osm_type, osm_id)
);

CREATE OR REPLACE FUNCTION power_grid_mark_line_dirty()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, geom, dirty_at)
    SELECT 'L', 'W', r.osm_id, ST_Collect(r.geom), now()
    FROM changed_rows r
    WHERE (r.kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND (r.max_voltage >= 40000 OR r.is_dc))
       OR COALESCE(r.line_subtype, '') IN ('busbar', 'bay')
       OR r.normally_open
       OR lower(trim(COALESCE(r.transmission_system, ''))) = 'switchable'
       OR (
            r.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
            AND NOT r.is_dc
            AND EXISTS (
                SELECT 1 FROM power_polygon s
                WHERE s.kind = 'substation'
                  AND NOT s.disused AND NOT s.construction
                  AND s.geom && r.geom
                  AND ST_Covers(s.geom, r.geom)
            )
          )
    GROUP BY r.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        geom     = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_grid_mark_line_dirty_upd()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, geom, dirty_at)
    SELECT
        'L',
        'W',
        n.osm_id,
        ST_Collect(
            CASE
                WHEN ST_OrderingEquals(n.geom, o.geom) THEN n.geom
                ELSE ST_Collect(o.geom, n.geom)
            END
        ),
        now()
    FROM new_rows n
    JOIN old_rows o ON o.osm_id = n.osm_id
    WHERE (
            (n.kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND (n.max_voltage >= 40000 OR n.is_dc))
            OR COALESCE(n.line_subtype, '') IN ('busbar', 'bay')
            OR n.normally_open
            OR lower(trim(COALESCE(n.transmission_system, ''))) = 'switchable'
            OR (
                n.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
                AND NOT n.is_dc
                AND EXISTS (
                    SELECT 1 FROM power_polygon s
                    WHERE s.kind = 'substation'
                      AND NOT s.disused AND NOT s.construction
                      AND s.geom && n.geom
                      AND ST_Covers(s.geom, n.geom)
                )
            )
            OR (o.kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND (o.max_voltage >= 40000 OR o.is_dc))
            OR COALESCE(o.line_subtype, '') IN ('busbar', 'bay')
            OR o.normally_open
            OR lower(trim(COALESCE(o.transmission_system, ''))) = 'switchable'
            OR (
                o.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
                AND NOT o.is_dc
                AND EXISTS (
                    SELECT 1 FROM power_polygon s
                    WHERE s.kind = 'substation'
                      AND NOT s.disused AND NOT s.construction
                      AND s.geom && o.geom
                      AND ST_Covers(s.geom, o.geom)
                )
            )
          )
      AND (
            n.kind IS DISTINCT FROM o.kind
            OR n.line_subtype IS DISTINCT FROM o.line_subtype
            OR n.max_voltage IS DISTINCT FROM o.max_voltage
            OR n.voltages IS DISTINCT FROM o.voltages
            OR n.frequency IS DISTINCT FROM o.frequency
            OR n.is_dc IS DISTINCT FROM o.is_dc
            OR n.operator IS DISTINCT FROM o.operator
            OR n.disused IS DISTINCT FROM o.disused
            OR n.construction IS DISTINCT FROM o.construction
            OR n.normally_open IS DISTINCT FROM o.normally_open
            OR n.transmission_system IS DISTINCT FROM o.transmission_system
            OR NOT ST_OrderingEquals(n.geom, o.geom)
          )
    GROUP BY n.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        geom     = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_grid_mark_point_dirty()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, geom, dirty_at)
    SELECT 'P', r.osm_type, r.osm_id, ST_Collect(r.geom), now()
    FROM changed_rows r
    WHERE r.kind IN ('converter', 'transformer', 'switch', 'compensator', 'substation', 'plant')
       OR (r.osm_type = 'N' AND lower(trim(COALESCE(r.jumper, ''))) = 'no')
       OR (
            r.osm_type = 'N'
            AND r.line_management IS NOT NULL
            AND 'cross' = ANY(string_to_array(lower(replace(r.line_management, ' ', '')), ';'))
          )
    GROUP BY r.osm_type, r.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        geom     = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_grid_mark_point_dirty_upd()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, geom, dirty_at)
    SELECT
        'P',
        n.osm_type,
        n.osm_id,
        ST_Collect(
            CASE
                WHEN ST_OrderingEquals(n.geom, o.geom) THEN n.geom
                ELSE ST_Collect(o.geom, n.geom)
            END
        ),
        now()
    FROM new_rows n
    JOIN old_rows o ON o.osm_type = n.osm_type AND o.osm_id = n.osm_id
    WHERE (
            n.kind IN ('converter', 'transformer', 'switch', 'compensator', 'substation', 'plant')
            OR o.kind IN ('converter', 'transformer', 'switch', 'compensator', 'substation', 'plant')
            OR (n.osm_type = 'N' AND lower(trim(COALESCE(n.jumper, ''))) = 'no')
            OR (o.osm_type = 'N' AND lower(trim(COALESCE(o.jumper, ''))) = 'no')
            OR (
                n.osm_type = 'N' AND n.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(n.line_management, ' ', '')), ';'))
            )
            OR (
                o.osm_type = 'N' AND o.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(o.line_management, ' ', '')), ';'))
            )
          )
      AND (
            n.kind IS DISTINCT FROM o.kind
            OR n.transformer IS DISTINCT FROM o.transformer
            OR n.normally_open IS DISTINCT FROM o.normally_open
            OR n.jumper IS DISTINCT FROM o.jumper
            OR n.line_management IS DISTINCT FROM o.line_management
            OR n.disused IS DISTINCT FROM o.disused
            OR n.construction IS DISTINCT FROM o.construction
            OR NOT ST_OrderingEquals(n.geom, o.geom)
          )
    GROUP BY n.osm_type, n.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        geom     = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_grid_mark_polygon_dirty()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, geom, dirty_at)
    SELECT 'G', r.osm_type, r.osm_id, ST_Collect(r.geom), now()
    FROM changed_rows r
    WHERE r.kind IN ('substation', 'plant')
    GROUP BY r.osm_type, r.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        geom     = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_grid_mark_polygon_dirty_upd()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, geom, dirty_at)
    SELECT
        'G',
        n.osm_type,
        n.osm_id,
        ST_Collect(
            CASE
                WHEN ST_OrderingEquals(n.geom, o.geom) THEN n.geom
                ELSE ST_Collect(o.geom, n.geom)
            END
        ),
        now()
    FROM new_rows n
    JOIN old_rows o ON o.osm_type = n.osm_type AND o.osm_id = n.osm_id
    WHERE (n.kind IN ('substation', 'plant') OR o.kind IN ('substation', 'plant'))
      AND (
            n.kind IS DISTINCT FROM o.kind
            OR n.substation IS DISTINCT FROM o.substation
            OR n.disused IS DISTINCT FROM o.disused
            OR n.construction IS DISTINCT FROM o.construction
            OR NOT ST_OrderingEquals(n.geom, o.geom)
          )
    GROUP BY n.osm_type, n.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        geom     = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_grid_mark_circuit_dirty()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, way_ids, dirty_at)
    SELECT
        'C',
        'R',
        r.osm_id,
        COALESCE(
            (
                SELECT array_agg(DISTINCT wid)
                FROM changed_rows cr
                CROSS JOIN LATERAL unnest(cr.way_ids) AS wid
                WHERE cr.osm_id = r.osm_id
            ),
            ARRAY[]::bigint[]
        ),
        now()
    FROM changed_rows r
    GROUP BY r.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        way_ids = COALESCE(
            (
                SELECT array_agg(DISTINCT wid)
                FROM unnest(
                    COALESCE(power_grid_dirty.way_ids, ARRAY[]::bigint[])
                    || COALESCE(EXCLUDED.way_ids, ARRAY[]::bigint[])
                ) AS wid
            ),
            ARRAY[]::bigint[]
        ),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_grid_mark_circuit_dirty_upd()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_grid_dirty') IS NULL THEN
        RETURN NULL;
    END IF;

    INSERT INTO power_grid_dirty (table_kind, osm_type, osm_id, way_ids, dirty_at)
    SELECT
        'C',
        'R',
        n.osm_id,
        COALESCE(
            (
                SELECT array_agg(DISTINCT wid)
                FROM new_rows nr
                JOIN old_rows orw ON orw.osm_id = nr.osm_id
                CROSS JOIN LATERAL unnest(
                    COALESCE(orw.way_ids, ARRAY[]::bigint[])
                    || COALESCE(nr.way_ids, ARRAY[]::bigint[])
                ) AS wid
                WHERE nr.osm_id = n.osm_id
            ),
            ARRAY[]::bigint[]
        ),
        now()
    FROM new_rows n
    JOIN old_rows o ON o.osm_id = n.osm_id
    WHERE n.kind IS DISTINCT FROM o.kind
       OR n.construction IS DISTINCT FROM o.construction
       OR n.disused IS DISTINCT FROM o.disused
       OR n.normally_open IS DISTINCT FROM o.normally_open
       OR n.max_voltage IS DISTINCT FROM o.max_voltage
       OR n.voltages IS DISTINCT FROM o.voltages
       OR n.frequency IS DISTINCT FROM o.frequency
       OR n.is_dc IS DISTINCT FROM o.is_dc
       OR n.cables IS DISTINCT FROM o.cables
       OR n.transmission_system IS DISTINCT FROM o.transmission_system
       OR n.name IS DISTINCT FROM o.name
       OR n.ref IS DISTINCT FROM o.ref
       OR n.refs IS DISTINCT FROM o.refs
       OR n.operator IS DISTINCT FROM o.operator
       OR n.operator_wikidata IS DISTINCT FROM o.operator_wikidata
       OR n.start_date IS DISTINCT FROM o.start_date
       OR n.wikidata IS DISTINCT FROM o.wikidata
       OR n.wikipedia IS DISTINCT FROM o.wikipedia
       OR n.website IS DISTINCT FROM o.website
       OR n.way_ids IS DISTINCT FROM o.way_ids
       OR n.members IS DISTINCT FROM o.members
    GROUP BY n.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        way_ids = COALESCE(
            (
                SELECT array_agg(DISTINCT wid)
                FROM unnest(
                    COALESCE(power_grid_dirty.way_ids, ARRAY[]::bigint[])
                    || COALESCE(EXCLUDED.way_ids, ARRAY[]::bigint[])
                ) AS wid
            ),
            ARRAY[]::bigint[]
        ),
        dirty_at = EXCLUDED.dirty_at;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER power_line_grid_dirty_ins
    AFTER INSERT ON power_line
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_line_dirty();

CREATE OR REPLACE TRIGGER power_line_grid_dirty_upd
    AFTER UPDATE ON power_line
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_line_dirty_upd();

CREATE OR REPLACE TRIGGER power_line_grid_dirty_del
    AFTER DELETE ON power_line
    REFERENCING OLD TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_line_dirty();

CREATE OR REPLACE TRIGGER power_point_grid_dirty_ins
    AFTER INSERT ON power_point
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_point_dirty();

CREATE OR REPLACE TRIGGER power_point_grid_dirty_upd
    AFTER UPDATE ON power_point
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_point_dirty_upd();

CREATE OR REPLACE TRIGGER power_point_grid_dirty_del
    AFTER DELETE ON power_point
    REFERENCING OLD TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_point_dirty();

CREATE OR REPLACE TRIGGER power_polygon_grid_dirty_ins
    AFTER INSERT ON power_polygon
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_polygon_dirty();

CREATE OR REPLACE TRIGGER power_polygon_grid_dirty_upd
    AFTER UPDATE ON power_polygon
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_polygon_dirty_upd();

CREATE OR REPLACE TRIGGER power_polygon_grid_dirty_del
    AFTER DELETE ON power_polygon
    REFERENCING OLD TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_polygon_dirty();

CREATE OR REPLACE TRIGGER power_circuit_grid_dirty_ins
    AFTER INSERT ON power_circuit
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_circuit_dirty();

CREATE OR REPLACE TRIGGER power_circuit_grid_dirty_upd
    AFTER UPDATE ON power_circuit
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_circuit_dirty_upd();

CREATE OR REPLACE TRIGGER power_circuit_grid_dirty_del
    AFTER DELETE ON power_circuit
    REFERENCING OLD TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_grid_mark_circuit_dirty();
