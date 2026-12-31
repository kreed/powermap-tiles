-- no-transaction
-- Drop old power_line_40kv_idx before renaming power_line_40kv_v2_idx into place.
DROP INDEX CONCURRENTLY IF EXISTS power_line_40kv_idx;
