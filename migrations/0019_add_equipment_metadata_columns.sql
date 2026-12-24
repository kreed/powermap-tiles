-- Preserve OSM switch=* subtype (circuit_breaker, disconnector, ...),
-- transformer=* subtype (main, distribution, generator, ...), and rating=*
-- (e.g. 150 MVA, 50 Mvar) on power_point and power_point_history.

ALTER TABLE power_point ADD COLUMN IF NOT EXISTS switch text;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS transformer text;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS rating text;

DO $$
BEGIN
    IF to_regclass('public.power_point_history') IS NOT NULL THEN
        ALTER TABLE power_point_history ADD COLUMN IF NOT EXISTS switch text;
        ALTER TABLE power_point_history ADD COLUMN IF NOT EXISTS transformer text;
        ALTER TABLE power_point_history ADD COLUMN IF NOT EXISTS rating text;
    END IF;
END
$$;
