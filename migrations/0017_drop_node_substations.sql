-- Drop node-only substations (`osm_type = 'N', kind = 'substation'`) from live,
-- history, and grid membership tables to match `flex/power.lua` and
-- `src/history/extract.rs` (substations are imported only from closed ways,
-- multipolygon relations, and `type=site` relations).

DO $$
BEGIN
    IF to_regclass('public.power_grid_membership') IS NOT NULL
       AND to_regclass('public.power_point') IS NOT NULL THEN
        DELETE FROM power_grid_membership m
        USING power_point p
        WHERE m.osm_type = 'N'
          AND p.osm_type = 'N'
          AND p.osm_id = m.osm_id
          AND p.kind = 'substation';
    END IF;

    IF to_regclass('public.power_point') IS NOT NULL THEN
        DELETE FROM power_point
        WHERE osm_type = 'N'
          AND kind = 'substation';
    END IF;

    IF to_regclass('public.power_point_history') IS NOT NULL THEN
        DELETE FROM power_point_history
        WHERE osm_type = 'N'
          AND kind = 'substation';
    END IF;

    IF to_regclass('public.power_history_dirty') IS NOT NULL
       AND to_regclass('public.power_point') IS NOT NULL
       AND to_regclass('public.power_point_history') IS NOT NULL THEN
        DELETE FROM power_history_dirty d
        WHERE d.table_kind = 'P'
          AND d.osm_type = 'N'
          AND NOT EXISTS (
              SELECT 1 FROM power_point p
              WHERE p.osm_type = 'N' AND p.osm_id = d.osm_id
          )
          AND NOT EXISTS (
              SELECT 1 FROM power_point_history h
              WHERE h.osm_type = 'N' AND h.osm_id = d.osm_id
          );
    END IF;
END $$;
