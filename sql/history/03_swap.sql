-- Atomically swap `*_next` staging tables, materialized view, and indexes into
-- live `power_*_history` names so Martin serves on-demand history with zero downtime.
-- squawk-ignore-file ban-drop-table,ban-drop-view,renaming-table,renaming-object

BEGIN;

DROP MATERIALIZED VIEW IF EXISTS power_line_history_lowzoom;
DROP TABLE IF EXISTS power_line_history;
DROP TABLE IF EXISTS power_point_history;
DROP TABLE IF EXISTS power_polygon_history;

ALTER TABLE power_line_history_next RENAME TO power_line_history;
ALTER TABLE power_point_history_next RENAME TO power_point_history;
ALTER TABLE power_polygon_history_next RENAME TO power_polygon_history;
ALTER MATERIALIZED VIEW power_line_history_lowzoom_next RENAME TO power_line_history_lowzoom;

ALTER INDEX power_line_history_next_40kv_idx RENAME TO power_line_history_40kv_idx;
ALTER INDEX power_line_history_next_geom_idx RENAME TO power_line_history_geom_idx;
ALTER INDEX power_line_history_next_open_idx RENAME TO power_line_history_open_idx;
ALTER INDEX power_point_history_next_join_idx RENAME TO power_point_history_join_idx;
ALTER INDEX power_point_history_next_z5_idx RENAME TO power_point_history_z5_idx;
ALTER INDEX power_point_history_next_z8_idx RENAME TO power_point_history_z8_idx;
ALTER INDEX power_point_history_next_major_idx RENAME TO power_point_history_major_idx;
ALTER INDEX power_point_history_next_geom_idx RENAME TO power_point_history_geom_idx;
ALTER INDEX power_point_history_next_open_idx RENAME TO power_point_history_open_idx;
ALTER INDEX power_polygon_history_next_geom_idx RENAME TO power_polygon_history_geom_idx;
ALTER INDEX power_polygon_history_next_open_idx RENAME TO power_polygon_history_open_idx;
ALTER INDEX power_line_history_lowzoom_next_uidx RENAME TO power_line_history_lowzoom_uidx;
ALTER INDEX power_line_history_lowzoom_next_z0_idx RENAME TO power_line_history_lowzoom_z0_idx;
ALTER INDEX power_line_history_lowzoom_next_z5_idx RENAME TO power_line_history_lowzoom_z5_idx;

COMMIT;
