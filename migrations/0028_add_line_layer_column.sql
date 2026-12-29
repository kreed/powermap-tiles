-- Preserve OSM layer=* integer (-5..5) on power_line and power_line_history
-- for vertical z-tiering of overhead lines, junctions, and equipment.
-- squawk-ignore-file prefer-bigint-over-int

ALTER TABLE power_line ADD COLUMN IF NOT EXISTS layer integer;

DO $$
BEGIN
    IF to_regclass('public.power_line_history') IS NOT NULL THEN
        ALTER TABLE power_line_history ADD COLUMN IF NOT EXISTS layer integer;
    END IF;
END
$$;
