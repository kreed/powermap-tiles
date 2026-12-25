-- Atomically swap `*_next` staging tables, materialized view, and indexes into
-- live `power_*_history` names so Martin serves on-demand history with zero downtime.
-- squawk-ignore-file ban-drop-table,ban-drop-view,renaming-table,renaming-object

BEGIN;

-- Serialize with continuous history outbox drains (SYNC_ADVISORY_LOCK_KEY).
SELECT pg_advisory_xact_lock(7065776572686973);

DROP MATERIALIZED VIEW IF EXISTS power_line_history_lowzoom;
DROP MATERIALIZED VIEW IF EXISTS power_point_history_lowzoom;
DROP TABLE IF EXISTS power_line_history;
DROP TABLE IF EXISTS power_point_history;
DROP TABLE IF EXISTS power_polygon_history;

ALTER TABLE power_line_history_next RENAME TO power_line_history;
ALTER TABLE power_point_history_next RENAME TO power_point_history;
ALTER TABLE power_polygon_history_next RENAME TO power_polygon_history;
ALTER MATERIALIZED VIEW power_line_history_lowzoom_next RENAME TO power_line_history_lowzoom;
ALTER MATERIALIZED VIEW power_point_history_lowzoom_next RENAME TO power_point_history_lowzoom;

ALTER INDEX power_line_history_next_40kv_idx RENAME TO power_line_history_40kv_idx;
ALTER INDEX power_line_history_next_geom_idx RENAME TO power_line_history_geom_idx;
ALTER INDEX power_line_history_next_open_idx RENAME TO power_line_history_open_idx;
ALTER INDEX power_point_history_next_area_join_idx RENAME TO power_point_history_area_join_idx;
ALTER INDEX power_point_history_next_major_idx RENAME TO power_point_history_major_idx;
ALTER INDEX power_point_history_next_geom_idx RENAME TO power_point_history_geom_idx;
ALTER INDEX power_point_history_next_open_idx RENAME TO power_point_history_open_idx;
ALTER INDEX power_polygon_history_next_geom_idx RENAME TO power_polygon_history_geom_idx;
ALTER INDEX power_polygon_history_next_open_idx RENAME TO power_polygon_history_open_idx;
ALTER INDEX power_line_history_lowzoom_next_uidx RENAME TO power_line_history_lowzoom_uidx;
ALTER INDEX power_line_history_lowzoom_next_z0_idx RENAME TO power_line_history_lowzoom_z0_idx;
ALTER INDEX power_line_history_lowzoom_next_z5_idx RENAME TO power_line_history_lowzoom_z5_idx;
ALTER INDEX power_point_history_lowzoom_next_uidx RENAME TO power_point_history_lowzoom_uidx;
ALTER INDEX power_point_history_lowzoom_next_z5_idx RENAME TO power_point_history_lowzoom_z5_idx;
ALTER INDEX power_point_history_lowzoom_next_z8_idx RENAME TO power_point_history_lowzoom_z8_idx;

DO $$
BEGIN
    IF to_regclass('public.power_history_dirty') IS NOT NULL THEN
        TRUNCATE power_history_dirty;
    END IF;
    IF to_regclass('public.powermap_meta') IS NOT NULL THEN
        INSERT INTO powermap_meta (key, value)
        VALUES
            ('history_lowzoom_refreshed_at', now()::text),
            ('history_point_lowzoom_refreshed_at', now()::text)
        ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
    END IF;
END $$;

COMMIT;
