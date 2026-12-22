-- Preserve OSM compensator=* subtype (e.g. synchronous_condenser, statcom,
-- shunt_capacitor, series_reactor) on power_point and power_point_history.

ALTER TABLE power_point ADD COLUMN IF NOT EXISTS compensator text;

DO $$
BEGIN
    IF to_regclass('public.power_point_history') IS NOT NULL THEN
        ALTER TABLE power_point_history ADD COLUMN IF NOT EXISTS compensator text;
    END IF;
END
$$;
