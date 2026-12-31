-- no-transaction
-- Drop old power_line_busbar_bay_idx before renaming power_line_busbar_bay_v2_idx into place.
DROP INDEX CONCURRENTLY IF EXISTS power_line_busbar_bay_idx;
