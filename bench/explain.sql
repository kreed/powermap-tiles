-- Run EXPLAIN (ANALYZE, BUFFERS) on a single tile:
--   psql "$DATABASE_URL" -v z=8 -v x=60 -v y=105 -f bench/explain.sql

\echo '=== power_tile(:z, :x, :y) ==='
EXPLAIN (ANALYZE, BUFFERS)
SELECT octet_length(power_tile(:z, :x, :y)) AS tile_bytes;
