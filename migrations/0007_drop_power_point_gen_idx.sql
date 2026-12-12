-- no-transaction
-- Drop legacy unused power_point_gen_idx (superseded by power_point_z10_idx).
DROP INDEX CONCURRENTLY IF EXISTS power_point_gen_idx;
