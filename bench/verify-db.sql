-- End-to-end PostgreSQL/PostGIS verification suite run in CI integration tests
-- against a freshly bootstrapped Luxembourg database.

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
    -- 1. Verify sqlx migrations all succeeded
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

    -- 4. Out-of-range zoom guardrails and z0 execution
    IF octet_length(power_tile(-1, 0, 0)) <> 0 OR octet_length(power_tile(15, 0, 0)) <> 0 THEN
        RAISE EXCEPTION 'out-of-range zoom did not return empty bytea';
    END IF;

    tile := power_tile(0, 0, 0);
    IF tile IS NULL THEN
        RAISE EXCEPTION 'power_tile(0, 0, 0) returned NULL';
    END IF;

    -- 5. Exercise every zoom tier branch of power_tile() over a >=200kV line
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

    FOREACH z IN ARRAY ARRAY[3, 5, 6, 8, 10, 11, 12, 13, 14] LOOP
        tx := floor(((mx + 20037508.342789244) / 40075016.68557849) * (1 << z))::integer;
        ty := floor(((20037508.342789244 - my) / 40075016.68557849) * (1 << z))::integer;
        tile := power_tile(z, tx, ty);
        IF tile IS NULL OR octet_length(tile) = 0 THEN
            RAISE EXCEPTION 'power_tile(%, %, %) returned empty MVT over >=200kV line', z, tx, ty;
        END IF;
    END LOOP;

    -- 6. Guard z5 -> z6 continuity for 100-199kV lines (no disappearing lines at z6)
    SELECT ST_StartPoint(geom)
    INTO sample_pt
    FROM power_line
    WHERE kind IN ('line', 'cable')
      AND max_voltage >= 100000
      AND max_voltage < 200000
      AND NOT is_dc
      AND NOT disused
    LIMIT 1;

    IF sample_pt IS NOT NULL THEN
        mx := ST_X(sample_pt);
        my := ST_Y(sample_pt);
        FOREACH z IN ARRAY ARRAY[5, 6] LOOP
            tx := floor(((mx + 20037508.342789244) / 40075016.68557849) * (1 << z))::integer;
            ty := floor(((20037508.342789244 - my) / 40075016.68557849) * (1 << z))::integer;
            tile := power_tile(z, tx, ty);
            IF tile IS NULL OR octet_length(tile) = 0 THEN
                RAISE EXCEPTION 'power_tile(%, %, %) returned empty MVT over 100-199kV line', z, tx, ty;
            END IF;
        END LOOP;
    END IF;

    -- 7. Exercise power-polygon + power-point layers at z11, z13, z14
    SELECT ST_Centroid(geom) INTO sample_pt FROM power_polygon LIMIT 1;
    mx := ST_X(sample_pt);
    my := ST_Y(sample_pt);

    FOREACH z IN ARRAY ARRAY[11, 13, 14] LOOP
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
