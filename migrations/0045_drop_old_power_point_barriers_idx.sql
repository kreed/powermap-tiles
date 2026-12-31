-- no-transaction
-- Drop old power_point_barriers_idx before renaming power_point_barriers_v2_idx into place.
DROP INDEX CONCURRENTLY IF EXISTS power_point_barriers_idx;
