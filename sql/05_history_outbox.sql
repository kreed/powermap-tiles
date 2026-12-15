-- Outbox table and statement-level triggers capturing live osm2pgsql mutations on
-- power_line, power_point, and power_polygon for throttled continuous history sync.
-- Idempotent: safe to re-run on worker startup (`apply-sql`).
-- squawk-ignore-file ban-char-field

CREATE TABLE IF NOT EXISTS power_history_dirty (
    table_kind char(1) NOT NULL, -- 'L' (line), 'P' (point), 'G' (polygon)
    osm_type   char(1) NOT NULL, -- 'N', 'W', 'R'
    osm_id     bigint  NOT NULL,
    dirty_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (table_kind, osm_type, osm_id)
);

CREATE OR REPLACE FUNCTION power_history_mark_line_dirty()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_line_history') IS NULL THEN
        RETURN NULL;
    END IF;
    INSERT INTO power_history_dirty (table_kind, osm_type, osm_id, dirty_at)
    SELECT DISTINCT 'L', 'W', osm_id, now()
    FROM changed_rows
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET dirty_at = EXCLUDED.dirty_at;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_history_mark_point_dirty()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_point_history') IS NULL THEN
        RETURN NULL;
    END IF;
    INSERT INTO power_history_dirty (table_kind, osm_type, osm_id, dirty_at)
    SELECT DISTINCT 'P', osm_type, osm_id, now()
    FROM changed_rows
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET dirty_at = EXCLUDED.dirty_at;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION power_history_mark_polygon_dirty()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF to_regclass('public.power_polygon_history') IS NULL THEN
        RETURN NULL;
    END IF;
    INSERT INTO power_history_dirty (table_kind, osm_type, osm_id, dirty_at)
    SELECT DISTINCT 'G', osm_type, osm_id, now()
    FROM changed_rows
    ON CONFLICT (table_kind, osm_type, osm_id)
    DO UPDATE SET dirty_at = EXCLUDED.dirty_at;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER power_line_history_dirty_ins
    AFTER INSERT ON power_line
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_line_dirty();

CREATE OR REPLACE TRIGGER power_line_history_dirty_upd
    AFTER UPDATE ON power_line
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_line_dirty();

CREATE OR REPLACE TRIGGER power_line_history_dirty_del
    AFTER DELETE ON power_line
    REFERENCING OLD TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_line_dirty();

CREATE OR REPLACE TRIGGER power_point_history_dirty_ins
    AFTER INSERT ON power_point
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_point_dirty();

CREATE OR REPLACE TRIGGER power_point_history_dirty_upd
    AFTER UPDATE ON power_point
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_point_dirty();

CREATE OR REPLACE TRIGGER power_point_history_dirty_del
    AFTER DELETE ON power_point
    REFERENCING OLD TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_point_dirty();

CREATE OR REPLACE TRIGGER power_polygon_history_dirty_ins
    AFTER INSERT ON power_polygon
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_polygon_dirty();

CREATE OR REPLACE TRIGGER power_polygon_history_dirty_upd
    AFTER UPDATE ON power_polygon
    REFERENCING NEW TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_polygon_dirty();

CREATE OR REPLACE TRIGGER power_polygon_history_dirty_del
    AFTER DELETE ON power_polygon
    REFERENCING OLD TABLE AS changed_rows
    FOR EACH STATEMENT
    EXECUTE FUNCTION power_history_mark_polygon_dirty();
