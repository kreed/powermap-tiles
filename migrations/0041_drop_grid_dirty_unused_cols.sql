-- squawk-ignore-file ban-drop-column
-- Drop unused legacy columns from power_grid_dirty.
ALTER TABLE IF EXISTS power_grid_dirty
    DROP COLUMN IF EXISTS is_barrier,
    DROP COLUMN IF EXISTS high_signal;
