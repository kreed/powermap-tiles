-- no-transaction
-- Drop legacy unfiltered power_point_z10_idx (superseded by power_point_z10_cap_idx).
DROP INDEX CONCURRENTLY IF EXISTS power_point_z10_idx;
