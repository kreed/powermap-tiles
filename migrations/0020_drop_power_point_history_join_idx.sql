-- no-transaction
-- Drop redundant legacy 3-kind history join index (superseded by power_point_history_area_join_idx).
DROP INDEX CONCURRENTLY IF EXISTS power_point_history_join_idx;
