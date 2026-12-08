-- Post-bootstrap SQL verification suite run in CI integration tests.
-- Requires postgresql-18-plpgsql-check installed in the PostGIS container.

CREATE EXTENSION IF NOT EXISTS plpgsql_check;

DO $$
DECLARE
    issues text;
BEGIN
    SELECT string_agg(
        format('%s (line %s): %s', level, lineno, message),
        E'\n'
    )
    INTO issues
    FROM plpgsql_check_function_tb('power_tile(integer,integer,integer)'::regprocedure);

    IF issues IS NOT NULL THEN
        RAISE EXCEPTION 'plpgsql_check found issues in power_tile():%', E'\n' || issues;
    END IF;
END
$$;

DO $$
DECLARE
    total_migrations  bigint;
    failed_migrations bigint;
    lowzoom_rows      bigint;
    poly_rows         bigint;
    orphan_polys      bigint;
    sample_pt         geometry;
    mx                double precision;
    my                double precision;
    z                 integer;
    tx                integer;
    ty                integer;
    tile              bytea;
BEGIN
    -- 1. Verify sqlx migrations succeeded
    SELECT count(*), count(*) FILTER (WHERE NOT success)
    INTO total_migrations, failed_migrations
    FROM _sqlx_migrations;

    IF total_migrations < 2 OR failed_migrations > 0 THEN
        RAISE EXCEPTION '_sqlx_migrations check failed: total=%, failed=%',
            total_migrations, failed_migrations;
    END IF;

    -- 2. Verify low-zoom materialized view populated
    SELECT count(*) INTO lowzoom_rows FROM power_line_lowzoom;
    IF lowzoom_rows = 0 THEN
        RAISE EXCEPTION 'power_line_lowzoom is empty';
    END IF;

    -- 3. Verify every power_polygon has a matching power_point label/metadata row
    SELECT count(*) INTO poly_rows FROM power_polygon;
    IF poly_rows = 0 THEN
        RAISE EXCEPTION 'power_polygon is empty';
    END IF;

    SELECT count(*)
    INTO orphan_polys
    FROM power_polygon poly
    WHERE NOT EXISTS (
        SELECT 1
        FROM power_point p
        WHERE p.osm_type = poly.osm_type
          AND p.osm_id = poly.osm_id
    );

    IF orphan_polys > 0 THEN
        RAISE EXCEPTION '% of % power_polygon rows are missing matching power_point rows',
            orphan_polys, poly_rows;
    END IF;

    -- 4. Exercise power_tile() across every zoom tier
    tile := power_tile(0, 0, 0);
    IF tile IS NULL THEN
        RAISE EXCEPTION 'power_tile(0, 0, 0) returned NULL';
    END IF;

    SELECT ST_StartPoint(geom)
    INTO sample_pt
    FROM power_line
    WHERE kind IN ('line', 'cable')
      AND (max_voltage >= 200000 OR is_dc)
      AND NOT disused
    LIMIT 1;

    IF sample_pt IS NULL THEN
        RAISE EXCEPTION 'No >=200kV line found to test zoom tiers';
    END IF;

    mx := ST_X(sample_pt);
    my := ST_Y(sample_pt);

    FOREACH z IN ARRAY ARRAY[3, 5, 6, 8, 11, 12, 14] LOOP
        tx := floor(((mx + 20037508.342789244) / 40075016.68557849) * (1 << z))::integer;
        ty := floor(((20037508.342789244 - my) / 40075016.68557849) * (1 << z))::integer;
        tile := power_tile(z, tx, ty);
        IF tile IS NULL OR octet_length(tile) = 0 THEN
            RAISE EXCEPTION 'power_tile(%, %, %) returned empty MVT over >=200kV line', z, tx, ty;
        END IF;
    END LOOP;

    -- 5. Exercise power-polygon + power-point layers at z11 and z14
    SELECT ST_Centroid(geom) INTO sample_pt FROM power_polygon LIMIT 1;
    mx := ST_X(sample_pt);
    my := ST_Y(sample_pt);

    FOREACH z IN ARRAY ARRAY[11, 14] LOOP
        tx := floor(((mx + 20037508.342789244) / 40075016.68557849) * (1 << z))::integer;
        ty := floor(((20037508.342789244 - my) / 40075016.68557849) * (1 << z))::integer;
        tile := power_tile(z, tx, ty);
        IF tile IS NULL OR octet_length(tile) = 0 THEN
            RAISE EXCEPTION 'power_tile(%, %, %) returned empty MVT over power_polygon', z, tx, ty;
        END IF;
    END LOOP;

    RAISE NOTICE 'verify-db passed: migrations=%, lowzoom_rows=%, power_polygon=% (0 orphans)',
        total_migrations, lowzoom_rows, poly_rows;
END
$$;
