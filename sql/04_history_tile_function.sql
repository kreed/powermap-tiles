-- Martin PostGIS MVT function source: /history/{z}/{x}/{y}
-- Serves native z0-z14 historical tiles on demand (clients overzoom to z20+).
-- Emits the exact same MVT layers, zoom tiers, and wire columns as sql/03_tile_function.sql
-- (plus `vf` / `vt` Unix timestamps for client-side time-lapse filtering) so
-- MapLibre renders Live and History from one identical style (`power-layers.ts`).
--
-- Installed alongside live SQL (`powermap-worker apply-sql`); returns empty tiles
-- cleanly if `power_line_history` has not been loaded yet.

-- ---------------------------------------------------------------------------
-- Layer 1: power-line (z0-z14)
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_history_tile_lines(
    z integer,
    bounds geometry,
    mvt_unit double precision
)
RETURNS bytea
LANGUAGE plpgsql
STABLE
PARALLEL SAFE
AS $$
DECLARE
    mvt          bytea;
    simplify_tol double precision;
    buf          integer;
BEGIN
    IF z <= 7 THEN
        simplify_tol := CASE WHEN z <= 4 THEN 2.0 * mvt_unit ELSE 1.5 * mvt_unit END;

        WITH filtered AS (
            -- z0-z4: matches power_line_history_lowzoom_z0_idx
            SELECT kind, max_voltage, is_dc, construction, vf, vt, geom
            FROM power_line_history_lowzoom
            WHERE z <= 4
              AND geom && bounds
              AND (max_voltage >= 200000 OR is_dc)
              AND line_length >= 4.0 * mvt_unit
            UNION ALL
            -- z5-z7: matches power_line_history_lowzoom_z5_idx
            SELECT kind, max_voltage, is_dc, construction, vf, vt, geom
            FROM power_line_history_lowzoom
            WHERE z >= 5
              AND geom && bounds
              AND line_length >= 2.0 * mvt_unit
        )
        SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt
        FROM (
            SELECT
                kind,
                max_voltage,
                CASE WHEN max_voltage IS NOT NULL OR is_dc THEN 1 ELSE 0 END AS voltage_count,
                is_dc,
                construction,
                vf,
                vt,
                ST_AsMVTGeom(ST_Simplify(geom, simplify_tol), bounds, 4096, 16, true) AS geom
            FROM filtered
            ORDER BY max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;

        RETURN mvt;
    END IF;

    simplify_tol := CASE WHEN z <= 10 THEN mvt_unit ELSE 0.0 END;
    buf          := CASE WHEN z <= 11 THEN 32 ELSE 64 END;

    WITH filtered AS (
        -- z8-z11: matches power_line_history_40kv_idx
        SELECT l.*
        FROM power_line_history l
        WHERE z <= 11
          AND l.geom && bounds
          AND l.kind IN ('line', 'cable')
          AND (l.max_voltage IS NULL OR l.max_voltage >= 40000 OR l.is_dc)
        UNION ALL
        -- z12-z14: matches power_line_history_geom_idx
        SELECT l.*
        FROM power_line_history l
        WHERE z >= 12
          AND l.geom && bounds
    )
    SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt
    FROM (
        SELECT
            l.osm_id, l.kind, l.line_subtype, l.location, l.construction, l.disused,
            l.max_voltage, l.voltages[1] AS voltage1, l.voltages[2] AS voltage2,
            l.voltages[3] AS voltage3, cardinality(l.voltages) AS voltage_count,
            l.voltage_pretty, l.frequency, l.is_dc, l.cables, l.circuits,
            l.name, l.ref, l.refs::text AS refs,
            l.operator, l.operator_wikidata, l.wikidata, l.wikipedia, l.website,
            l.vf, l.vt,
            ST_AsMVTGeom(
                CASE WHEN simplify_tol > 0 THEN ST_Simplify(l.geom, simplify_tol) ELSE l.geom END,
                bounds,
                4096,
                buf,
                true
            ) AS geom
        FROM filtered l
        ORDER BY l.max_voltage NULLS FIRST
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Layer 2: power-point (z5-z14)
-- Exact zoom-tier parity with sql/03_tile_function.sql, including all 7 equipment kinds.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_history_tile_points(
    z integer,
    bounds geometry
)
RETURNS bytea
LANGUAGE plpgsql
STABLE
PARALLEL SAFE
AS $$
DECLARE
    mvt bytea;
BEGIN
    IF z < 5 THEN
        RETURN NULL;
    END IF;

    WITH filtered AS (
        -- z5-z7: matches power_point_history_z5_idx
        SELECT p.*
        FROM power_point_history p
        WHERE z <= 7
          AND p.geom && bounds
          AND (
              (p.kind = 'substation' AND (p.max_voltage >= 200000 OR p.is_dc))
              OR (p.kind = 'plant' AND NOT p.disused AND p.capacity > 300000000)
          )
        UNION ALL
        -- z8-z9: matches power_point_history_z8_idx
        SELECT p.*
        FROM power_point_history p
        WHERE z BETWEEN 8 AND 9
          AND p.geom && bounds
          AND (
              (p.kind = 'substation' AND (p.max_voltage >= 40000 OR p.is_dc))
              OR (p.kind = 'plant' AND NOT p.disused AND p.capacity > 30000000)
          )
        UNION ALL
        -- z10-z12: matches power_point_history_major_idx (skips 100M+ equipment nodes)
        SELECT p.*
        FROM power_point_history p
        WHERE z BETWEEN 10 AND 12
          AND p.geom && bounds
          AND p.kind IN ('substation', 'plant', 'generator')
          AND (
              (p.kind = 'substation' AND (z >= 12 OR COALESCE(p.substation, '') <> 'minor_distribution'))
              OR (p.kind = 'plant' AND (
                  z >= 12
                  OR (z = 11 AND p.capacity IS NOT NULL)
                  OR (z = 10 AND p.capacity > 30000000)
              ))
              OR (p.kind = 'generator' AND COALESCE(p.fuel, '') <> 'solar' AND (
                  COALESCE(p.capacity, power_default_generator_capacity(p.fuel))
                      >= CASE WHEN z < 12 THEN 1000000 ELSE 100000 END
              ))
          )
        UNION ALL
        -- z13-z14: matches power_point_history_geom_idx (adds towers, converters, poles, substation equipment)
        SELECT p.*
        FROM power_point_history p
        WHERE z >= 13
          AND p.geom && bounds
          AND (
              p.kind IN ('substation', 'plant')
              OR (p.kind = 'generator' AND COALESCE(p.fuel, '') <> 'solar' AND (
                  z >= 14
                  OR COALESCE(p.capacity, power_default_generator_capacity(p.fuel)) >= 100000
              ))
              OR p.kind IN ('tower', 'converter')
              OR (z >= 14 AND p.kind IN ('pole', 'portal', 'switch', 'transformer', 'compensator'))
          )
    )
    SELECT ST_AsMVT(q, 'power-point', 4096, 'geom') INTO mvt
    FROM (
        SELECT
            p.osm_type, p.osm_id, p.kind, p.substation, p.construction, p.disused,
            p.max_voltage, p.voltage_pretty, p.frequency, p.is_dc,
            p.fuel, p.capacity, p.capacity_pretty,
            p.name, p.ref, p.refs::text AS refs,
            p.operator, p.operator_wikidata, p.wikidata, p.wikipedia, p.website,
            p.vf, p.vt,
            ST_AsMVTGeom(p.geom, bounds, 4096, 128, true) AS geom
        FROM filtered p
        ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Layers 3 & 4: power-polygon (fills) and power-polygon-outline (boundaries)
-- Exact zoom-tier parity with sql/03_tile_function.sql (z11+ substations/plants, z13+ solar polygons).
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_history_tile_polygons(
    z integer,
    bounds geometry
)
RETURNS bytea
LANGUAGE plpgsql
STABLE
PARALLEL SAFE
AS $$
DECLARE
    mvt_polygon         bytea;
    mvt_polygon_outline bytea;
BEGIN
    IF z < 11 THEN
        RETURN NULL;
    END IF;

    WITH polys AS (
        SELECT poly, p
        FROM power_polygon_history poly
        LEFT JOIN power_point_history p
            ON p.kind IN ('substation', 'plant', 'generator')
           AND p.osm_type = poly.osm_type
           AND p.osm_id = poly.osm_id
           AND p.vf = poly.vf
           AND p.vt = poly.vt
        WHERE poly.geom && bounds
          AND (
              poly.kind IN ('substation', 'plant')
              OR (z >= 13 AND poly.kind = 'generator')
          )
    )
    SELECT
        (
            SELECT ST_AsMVT(q, 'power-polygon', 4096, 'geom')
            FROM (
                SELECT
                    (poly).osm_type, (poly).osm_id, (poly).kind, (poly).substation,
                    (poly).fuel, (poly).construction, (poly).disused,
                    (p).max_voltage, (p).voltage_pretty, (p).frequency,
                    COALESCE((p).is_dc, false) AS is_dc,
                    (p).capacity, (p).capacity_pretty,
                    (p).name, (p).ref, (p).refs::text AS refs,
                    (p).operator, (p).operator_wikidata, (p).wikidata, (p).wikipedia, (p).website,
                    (poly).vf, (poly).vt,
                    ST_AsMVTGeom(
                        (poly).geom,
                        bounds,
                        4096,
                        CASE WHEN (poly).kind = 'generator' THEN 32 ELSE 2 END,
                        true
                    ) AS geom
                FROM polys
            ) q
            WHERE q.geom IS NOT NULL
        ),
        (
            SELECT ST_AsMVT(q, 'power-polygon-outline', 4096, 'geom')
            FROM (
                SELECT
                    (poly).kind AS outline_kind,
                    (p).max_voltage AS outline_max_voltage,
                    COALESCE((p).is_dc, false) AS outline_is_dc,
                    (poly).disused AS outline_disused,
                    (poly).construction AS outline_construction,
                    (poly).vf, (poly).vt,
                    ST_AsMVTGeom(ST_Boundary((poly).geom), bounds, 4096, 16, true) AS geom
                FROM polys
                WHERE (poly).kind IN ('substation', 'plant')
            ) q
            WHERE q.geom IS NOT NULL
        )
    INTO mvt_polygon, mvt_polygon_outline;

    RETURN COALESCE(mvt_polygon, ''::bytea)
        || COALESCE(mvt_polygon_outline, ''::bytea);
END;
$$;

-- ---------------------------------------------------------------------------
-- Entry point published by Martin at /history/{z}/{x}/{y}
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_history_tile(z integer, x integer, y integer)
RETURNS bytea
LANGUAGE plpgsql
STABLE
PARALLEL SAFE
AS $$
DECLARE
    bounds   geometry;
    mvt_unit double precision;
BEGIN
    IF z < 0 OR z > 14 THEN
        RETURN ''::bytea;
    END IF;

    IF to_regclass('public.power_line_history') IS NULL THEN
        RETURN ''::bytea;
    END IF;

    bounds   := ST_TileEnvelope(z, x, y);
    mvt_unit := 40075016.68557849 / (4096.0 * (1 << z));

    RETURN COALESCE(power_history_tile_lines(z, bounds, mvt_unit), ''::bytea)
        || COALESCE(power_history_tile_points(z, bounds), ''::bytea)
        || COALESCE(power_history_tile_polygons(z, bounds), ''::bytea);
END;
$$;

COMMENT ON FUNCTION power_history_tile(integer, integer, integer) IS $tj${
  "description": "ΩSM (ohmsm.org) — Worldwide OpenStreetMap historical power infrastructure vector tiles (2012–present)",
  "minzoom": 0,
  "maxzoom": 14,
  "attribution": "© OpenStreetMap contributors",
  "vector_layers": [
    {"id": "power-line", "minzoom": 0, "maxzoom": 14, "fields": {}},
    {"id": "power-point", "minzoom": 5, "maxzoom": 14, "fields": {}},
    {"id": "power-polygon", "minzoom": 11, "maxzoom": 14, "fields": {}},
    {"id": "power-polygon-outline", "minzoom": 11, "maxzoom": 14, "fields": {}}
  ]
}$tj$;
