-- Drop the legacy unbucketed power_line_lowzoom materialized view if present
-- so sql/02_lowzoom.sql recreates it using the spatially bucketed + dumped query.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_matviews
        WHERE schemaname = 'public'
          AND matviewname = 'power_line_lowzoom'
          AND definition NOT ILIKE '%st_dump%'
    ) THEN
        DROP MATERIALIZED VIEW power_line_lowzoom;
    END IF;
END
$$;
