-- Drop the previous 100kV power_line_lowzoom materialized view if present
-- so sql/02_lowzoom.sql recreates it with >=40kV coverage and pre-subdivide line_length.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_matviews
        WHERE schemaname = 'public'
          AND matviewname = 'power_line_lowzoom'
          AND definition NOT ILIKE '%line_length%'
    ) THEN
        DROP MATERIALIZED VIEW power_line_lowzoom;
    END IF;
END
$$;
