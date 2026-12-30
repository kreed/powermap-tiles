-- squawk-ignore-file ban-drop-function,ban-drop-table,ban-drop-column
-- Drop persisted seam corridors, tile layer function, grid stats seams column,
-- and unused min-cut edge weight column.
DROP FUNCTION IF EXISTS power_tile_seams(integer, geometry);
DROP TABLE IF EXISTS power_grid_seams;
ALTER TABLE IF EXISTS power_grid_stats DROP COLUMN IF EXISTS seams;
ALTER TABLE IF EXISTS power_solved_circuit_edge DROP COLUMN IF EXISTS weight;
