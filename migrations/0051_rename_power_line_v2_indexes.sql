-- squawk-ignore-file renaming-object
-- Rename replacement line indexes into canonical names matching sql/01_indexes.sql.
ALTER INDEX IF EXISTS power_line_40kv_v2_idx RENAME TO power_line_40kv_idx;
ALTER INDEX IF EXISTS power_line_busbar_bay_v2_idx RENAME TO power_line_busbar_bay_idx;
