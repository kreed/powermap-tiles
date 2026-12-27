-- Promote existing >= 40 kV minor_line/minor_cable rows to line/cable across
-- live and history tables so they receive the same voltage-tiered zoom
-- visibility, low-zoom generalization, and synchronous grid membership as
-- power=line / power=cable (matching flex/power.lua and src/history/power.rs).
DO $$
BEGIN
    IF to_regclass('public.power_line') IS NOT NULL THEN
        UPDATE power_line
        SET kind = CASE kind
            WHEN 'minor_line' THEN 'line'
            ELSE 'cable'
        END
        WHERE kind IN ('minor_line', 'minor_cable')
          AND max_voltage >= 40000;
    END IF;

    IF to_regclass('public.power_line_history') IS NOT NULL THEN
        UPDATE power_line_history
        SET kind = CASE kind
            WHEN 'minor_line' THEN 'line'
            ELSE 'cable'
        END
        WHERE kind IN ('minor_line', 'minor_cable')
          AND max_voltage >= 40000;

        IF FOUND AND to_regclass('public.powermap_meta') IS NOT NULL THEN
            INSERT INTO powermap_meta (key, value)
            VALUES ('history_lowzoom_dirty_at', now()::text)
            ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
        END IF;
    END IF;
END $$;
