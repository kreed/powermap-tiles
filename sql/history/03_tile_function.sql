-- Martin PostGIS MVT function source for static PMTiles export via `martin cp`.
-- Emits the exact same MVT layers and wire columns as sql/03_tile_function.sql
-- (plus `vf` / `vt` Unix timestamps for client-side time-lapse filtering) so
-- MapLibre renders Live and History from one shared style (`power-layers.ts`).

-- ---------------------------------------------------------------------------
-- Layer 1: power-line (z0-z10)
--   z0-z4:  bulk transmission (>=200 kV + HVDC) from power_line_history_lowzoom
--   z5-z7:  subtransmission + bulk + unknown voltage from power_line_history_lowzoom
--   z8-z10: subtransmission + bulk + unknown voltage from power_line_history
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
BEGIN
    IF z <= 7 THEN
        simplify_tol := CASE WHEN z <= 4 THEN 2.0 * mvt_unit ELSE 1.5 * mvt_unit END;

        WITH filtered AS (
            -- z0-z4: matches power_line_history_lowzoom_z0_idx
            SELECT kind, max_voltage, is_dc, construction, disused, vf, vt, geom
            FROM power_line_history_lowzoom
            WHERE z <= 4
              AND geom && bounds
              AND (max_voltage >= 200000 OR is_dc)
              AND line_length >= 4.0 * mvt_unit
            UNION ALL
            -- z5-z7: matches power_line_history_lowzoom_z5_idx
            SELECT kind, max_voltage, is_dc, construction, disused, vf, vt, geom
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
                disused,
                vf,
                vt,
                ST_AsMVTGeom(ST_Simplify(geom, simplify_tol), bounds, 4096, 16, true) AS geom
            FROM filtered
            ORDER BY max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;

        RETURN mvt;
    END IF;

    SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt
    FROM (
        SELECT
            l.kind,
            l.max_voltage,
            CASE WHEN l.max_voltage IS NOT NULL OR l.is_dc THEN 1 ELSE 0 END AS voltage_count,
            l.is_dc,
            l.construction,
            l.disused,
            l.vf,
            l.vt,
            ST_AsMVTGeom(ST_Simplify(l.geom, mvt_unit), bounds, 4096, 32, true) AS geom
        FROM power_line_history l
        WHERE l.geom && bounds
        ORDER BY l.max_voltage NULLS FIRST
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Layer 2: power-point (z5-z10)
-- Mirrors live power_tile_points zoom tiers and uses shared helpers from 00_helpers.sql.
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
              OR (p.kind = 'plant' AND p.capacity > 300000000)
          )
        UNION ALL
        -- z8-z9: matches power_point_history_z8_idx
        SELECT p.*
        FROM power_point_history p
        WHERE z BETWEEN 8 AND 9
          AND p.geom && bounds
          AND (
              (p.kind = 'substation' AND (p.max_voltage >= 40000 OR p.is_dc))
              OR (p.kind = 'plant' AND p.capacity > 30000000)
          )
        UNION ALL
        -- z10: matches power_point_history_geom_idx
        SELECT p.*
        FROM power_point_history p
        WHERE z >= 10
          AND p.geom && bounds
          AND (
              (p.kind = 'substation' AND COALESCE(p.substation, '') <> 'minor_distribution')
              OR (p.kind = 'plant' AND (p.capacity IS NULL OR p.capacity > 30000000))
              OR (p.kind = 'generator' AND COALESCE(p.fuel, '') <> 'solar'
                  AND COALESCE(p.capacity, power_default_generator_capacity(p.fuel)) >= 1000000)
          )
    )
    SELECT ST_AsMVT(q, 'power-point', 4096, 'geom') INTO mvt
    FROM (
        SELECT
            p.kind,
            p.substation,
            p.construction,
            p.disused,
            p.max_voltage,
            power_substation_voltage(p.kind, p.max_voltage, p.is_dc) AS substation_voltage,
            p.is_dc,
            p.fuel,
            p.capacity,
            p.vf,
            p.vt,
            ST_AsMVTGeom(p.geom, bounds, 4096, 64, true) AS geom
        FROM filtered p
        ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Entry point exported by `martin cp --source power_history`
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
    IF z < 0 OR z > 10 THEN
        RETURN ''::bytea;
    END IF;

    bounds   := ST_TileEnvelope(z, x, y);
    mvt_unit := 40075016.68557849 / (4096.0 * (1 << z));

    RETURN COALESCE(power_history_tile_lines(z, bounds, mvt_unit), ''::bytea)
        || COALESCE(power_history_tile_points(z, bounds), ''::bytea);
END;
$$;

COMMENT ON FUNCTION power_history_tile(integer, integer, integer) IS $tj${
  "description": "ΩSM Historical Grid (2012–present)",
  "minzoom": 0,
  "maxzoom": 10,
  "attribution": "© OpenStreetMap contributors",
  "vector_layers": [
    {"id": "power-line", "minzoom": 0, "maxzoom": 10, "fields": {}},
    {"id": "power-point", "minzoom": 5, "maxzoom": 10, "fields": {}}
  ]
}$tj$;
