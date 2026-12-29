-- Outbox table and statement-level triggers capturing topology-relevant
-- osm2pgsql mutations on power_line, power_point, power_polygon, and
-- power_circuit for accelerated synchronous grid recomputation.
-- Idempotent: safe to re-run on worker startup (`apply-sql`).

CREATE TABLE IF NOT EXISTS power_grid_dirty (
    table_kind  text        NOT NULL, -- 'L' (line), 'P' (point), 'G' (polygon), 'C' (circuit)
    osm_type    text        NOT NULL, -- 'N', 'W', 'R'
    osm_id      bigint      NOT NULL,
    is_barrier  boolean     NOT NULL DEFAULT false,
    high_signal boolean     NOT NULL DEFAULT false,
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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, geom, dirty_at
    )
    SELECT
        'L',
        'W',
        r.osm_id,
        bool_or(r.normally_open OR lower(trim(COALESCE(r.transmission_system, ''))) = 'switchable'),
        bool_or(r.normally_open OR lower(trim(COALESCE(r.transmission_system, ''))) = 'switchable'),
        ST_Collect(r.geom),
        now()
    FROM changed_rows r
    WHERE (r.kind IN ('line', 'cable') AND (r.max_voltage >= 40000 OR r.is_dc))
       OR COALESCE(r.line_subtype, '') IN ('busbar', 'bay')
       OR r.normally_open
       OR lower(trim(COALESCE(r.transmission_system, ''))) = 'switchable'
    GROUP BY r.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        geom        = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at    = EXCLUDED.dirty_at;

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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, geom, dirty_at
    )
    SELECT
        'L',
        'W',
        n.osm_id,
        bool_or(
            n.normally_open
            OR o.normally_open
            OR lower(trim(COALESCE(n.transmission_system, ''))) = 'switchable'
            OR lower(trim(COALESCE(o.transmission_system, ''))) = 'switchable'
        ),
        bool_or(
            n.normally_open
            OR o.normally_open
            OR lower(trim(COALESCE(n.transmission_system, ''))) = 'switchable'
            OR lower(trim(COALESCE(o.transmission_system, ''))) = 'switchable'
        ),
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
            (n.kind IN ('line', 'cable') AND (n.max_voltage >= 40000 OR n.is_dc))
            OR COALESCE(n.line_subtype, '') IN ('busbar', 'bay')
            OR n.normally_open
            OR lower(trim(COALESCE(n.transmission_system, ''))) = 'switchable'
            OR (o.kind IN ('line', 'cable') AND (o.max_voltage >= 40000 OR o.is_dc))
            OR COALESCE(o.line_subtype, '') IN ('busbar', 'bay')
            OR o.normally_open
            OR lower(trim(COALESCE(o.transmission_system, ''))) = 'switchable'
          )
      AND (
            n.kind IS DISTINCT FROM o.kind
            OR n.line_subtype IS DISTINCT FROM o.line_subtype
            OR n.max_voltage IS DISTINCT FROM o.max_voltage
            OR n.frequency IS DISTINCT FROM o.frequency
            OR n.is_dc IS DISTINCT FROM o.is_dc
            OR n.disused IS DISTINCT FROM o.disused
            OR n.construction IS DISTINCT FROM o.construction
            OR n.normally_open IS DISTINCT FROM o.normally_open
            OR n.transmission_system IS DISTINCT FROM o.transmission_system
            OR NOT ST_OrderingEquals(n.geom, o.geom)
          )
    GROUP BY n.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        geom        = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at    = EXCLUDED.dirty_at;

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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, geom, dirty_at
    )
    SELECT
        'P',
        r.osm_type,
        r.osm_id,
        bool_or(
            r.kind = 'converter'
            OR (
                r.osm_type = 'N'
                AND r.normally_open
                AND r.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                r.osm_type = 'N'
                AND r.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(r.line_management, ' ', '')), ';'))
            )
        ),
        bool_or(
            r.kind = 'converter'
            OR (
                r.osm_type = 'N'
                AND r.normally_open
                AND r.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                r.osm_type = 'N'
                AND r.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(r.line_management, ' ', '')), ';'))
            )
        ),
        ST_Collect(r.geom),
        now()
    FROM changed_rows r
    WHERE r.kind IN ('converter', 'transformer')
       OR (
            r.osm_type = 'N'
            AND r.normally_open
            AND r.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
          )
       OR (
            r.osm_type = 'N'
            AND r.line_management IS NOT NULL
            AND 'cross' = ANY(string_to_array(lower(replace(r.line_management, ' ', '')), ';'))
          )
    GROUP BY r.osm_type, r.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        geom        = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at    = EXCLUDED.dirty_at;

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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, geom, dirty_at
    )
    SELECT
        'P',
        n.osm_type,
        n.osm_id,
        bool_or(
            n.kind = 'converter'
            OR o.kind = 'converter'
            OR (
                n.osm_type = 'N'
                AND n.normally_open
                AND n.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                o.osm_type = 'N'
                AND o.normally_open
                AND o.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                n.osm_type = 'N'
                AND n.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(n.line_management, ' ', '')), ';'))
            )
            OR (
                o.osm_type = 'N'
                AND o.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(o.line_management, ' ', '')), ';'))
            )
        ),
        bool_or(
            n.kind = 'converter'
            OR o.kind = 'converter'
            OR (
                n.osm_type = 'N'
                AND n.normally_open
                AND n.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                o.osm_type = 'N'
                AND o.normally_open
                AND o.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                n.osm_type = 'N'
                AND n.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(n.line_management, ' ', '')), ';'))
            )
            OR (
                o.osm_type = 'N'
                AND o.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(o.line_management, ' ', '')), ';'))
            )
        ),
        ST_Collect(n.geom),
        now()
    FROM new_rows n
    JOIN old_rows o ON o.osm_type = n.osm_type AND o.osm_id = n.osm_id
    WHERE (
            n.kind IN ('converter', 'transformer')
            OR (
                n.osm_type = 'N'
                AND n.normally_open
                AND n.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                n.osm_type = 'N'
                AND n.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(n.line_management, ' ', '')), ';'))
            )
            OR o.kind IN ('converter', 'transformer')
            OR (
                o.osm_type = 'N'
                AND o.normally_open
                AND o.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole')
            )
            OR (
                o.osm_type = 'N'
                AND o.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(o.line_management, ' ', '')), ';'))
            )
          )
      AND (
            n.kind IS DISTINCT FROM o.kind
            OR n.normally_open IS DISTINCT FROM o.normally_open
            OR n.line_management IS DISTINCT FROM o.line_management
            OR n.disused IS DISTINCT FROM o.disused
            OR n.construction IS DISTINCT FROM o.construction
            OR NOT ST_OrderingEquals(n.geom, o.geom)
          )
    GROUP BY n.osm_type, n.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        geom        = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at    = EXCLUDED.dirty_at;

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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, geom, dirty_at
    )
    SELECT
        'G',
        r.osm_type,
        r.osm_id,
        bool_or(power_substation_has_any(r.substation, ARRAY['converter'])),
        bool_or(power_substation_has_any(r.substation, ARRAY['converter'])),
        ST_Collect(r.geom),
        now()
    FROM changed_rows r
    WHERE r.kind = 'substation'
    GROUP BY r.osm_type, r.osm_id
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        geom        = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at    = EXCLUDED.dirty_at;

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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, geom, dirty_at
    )
    SELECT
        'G',
        n.osm_type,
        n.osm_id,
        bool_or(
            (n.kind = 'substation' AND power_substation_has_any(n.substation, ARRAY['converter']))
            OR (o.kind = 'substation' AND power_substation_has_any(o.substation, ARRAY['converter']))
        ),
        bool_or(
            (n.kind = 'substation' AND power_substation_has_any(n.substation, ARRAY['converter']))
            OR (o.kind = 'substation' AND power_substation_has_any(o.substation, ARRAY['converter']))
        ),
        ST_Collect(
            CASE
                WHEN ST_OrderingEquals(n.geom, o.geom) THEN n.geom
                ELSE ST_Collect(o.geom, n.geom)
            END
        ),
        now()
    FROM new_rows n
    JOIN old_rows o ON o.osm_type = n.osm_type AND o.osm_id = n.osm_id
    WHERE (n.kind = 'substation' OR o.kind = 'substation')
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
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        geom        = COALESCE(EXCLUDED.geom, power_grid_dirty.geom),
        dirty_at    = EXCLUDED.dirty_at;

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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, way_ids, dirty_at
    )
    SELECT
        'C',
        'R',
        r.osm_id,
        bool_or(r.normally_open OR lower(trim(COALESCE(r.transmission_system, ''))) = 'switchable'),
        bool_or(r.normally_open OR lower(trim(COALESCE(r.transmission_system, ''))) = 'switchable'),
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
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        way_ids     = COALESCE(
            (
                SELECT array_agg(DISTINCT wid)
                FROM unnest(
                    COALESCE(power_grid_dirty.way_ids, ARRAY[]::bigint[])
                    || COALESCE(EXCLUDED.way_ids, ARRAY[]::bigint[])
                ) AS wid
            ),
            ARRAY[]::bigint[]
        ),
        dirty_at    = EXCLUDED.dirty_at;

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

    INSERT INTO power_grid_dirty (
        table_kind, osm_type, osm_id, is_barrier, high_signal, way_ids, dirty_at
    )
    SELECT
        'C',
        'R',
        n.osm_id,
        bool_or(
            n.normally_open
            OR o.normally_open
            OR lower(trim(COALESCE(n.transmission_system, ''))) = 'switchable'
            OR lower(trim(COALESCE(o.transmission_system, ''))) = 'switchable'
        ),
        bool_or(
            n.normally_open
            OR o.normally_open
            OR lower(trim(COALESCE(n.transmission_system, ''))) = 'switchable'
            OR lower(trim(COALESCE(o.transmission_system, ''))) = 'switchable'
        ),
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
       OR n.voltage_pretty IS DISTINCT FROM o.voltage_pretty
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
        is_barrier  = power_grid_dirty.is_barrier OR EXCLUDED.is_barrier,
        high_signal = power_grid_dirty.high_signal OR EXCLUDED.high_signal,
        way_ids     = COALESCE(
            (
                SELECT array_agg(DISTINCT wid)
                FROM unnest(
                    COALESCE(power_grid_dirty.way_ids, ARRAY[]::bigint[])
                    || COALESCE(EXCLUDED.way_ids, ARRAY[]::bigint[])
                ) AS wid
            ),
            ARRAY[]::bigint[]
        ),
        dirty_at    = EXCLUDED.dirty_at;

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
