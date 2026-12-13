-- no-transaction
-- Drop duplicate power_poly_geom_idx (osm2pgsql Flex auto-creates power_polygon_geom_idx).
DROP INDEX CONCURRENTLY IF EXISTS power_poly_geom_idx;
