-- squawk-ignore-file renaming-object
-- Rename replacement barriers index into canonical name matching sql/01_indexes.sql.
ALTER INDEX IF EXISTS power_point_barriers_v2_idx RENAME TO power_point_barriers_idx;
