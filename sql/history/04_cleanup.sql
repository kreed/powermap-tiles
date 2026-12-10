-- Drop ephemeral historical tables and materialized view after `martin cp`
-- completes so the shared production Postgres cluster reclaims scratch storage.
-- squawk-ignore-file ban-drop-view,ban-drop-table

DROP MATERIALIZED VIEW IF EXISTS power_line_history_lowzoom;
DROP TABLE IF EXISTS power_line_history;
DROP TABLE IF EXISTS power_point_history;
