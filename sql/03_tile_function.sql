-- Martin PostGIS MVT function source: /power/{z}/{x}/{y}
-- Serves z0-z14 (clients overzoom cleanly to z20+).
--
-- Structured as small inlineable helpers + per-layer builders so each layer's
-- MVT column projection is defined once while preserving literal partial-index
-- predicates (see 01_indexes.sql and 02_lowzoom.sql). Only public.power_tile is
-- published by Martin (auto_publish.functions = false).

-- ---------------------------------------------------------------------------
-- Scalar helpers (LANGUAGE sql IMMUTABLE — inlined by the PostgreSQL planner)
-- ---------------------------------------------------------------------------

-- Mutually exclusive substation voltage code for JOSM styling:
--   -1 = HVDC, 0 = untagged or <20 kV, >=20000 = AC voltage in Volts, NULL = non-substation.
CREATE OR REPLACE FUNCTION power_substation_voltage(
    kind text,
    max_voltage integer,
    is_dc boolean
)
RETURNS integer
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN kind <> 'substation' THEN NULL
        WHEN COALESCE(is_dc, false) THEN -1
        WHEN max_voltage >= 20000 THEN max_voltage
        ELSE 0
    END;
$$;

-- Fallback generator capacity (Watts) when OSM omits generator:output:electricity at z10-z13.
CREATE OR REPLACE FUNCTION power_default_generator_capacity(fuel text)
RETURNS bigint
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE fuel
        WHEN 'nuclear'    THEN 500000000::bigint
        WHEN 'coal'       THEN 100000000::bigint
        WHEN 'gas'        THEN  50000000::bigint
        WHEN 'oil'        THEN  10000000::bigint
        WHEN 'geothermal' THEN  10000000::bigint
        WHEN 'wind'       THEN   2000000::bigint
        WHEN 'hydro'      THEN    500000::bigint
        WHEN 'biomass'    THEN    500000::bigint
        WHEN 'biogas'     THEN    500000::bigint
        WHEN 'waste'      THEN    500000::bigint
        WHEN 'battery'    THEN    100000::bigint
        ELSE 0::bigint
    END;
$$;

-- ---------------------------------------------------------------------------
-- Layer 1: power-line
--   z0-z4:   bulk transmission (>=200 kV + HVDC) from power_line_lowzoom
--   z5-z7:   subtransmission + bulk (>=40 kV + HVDC) from power_line_lowzoom
--   z8-z11:  subtransmission + bulk (>=40 kV + HVDC) with full inspector metadata
--   z12-z14: all lines including distribution (<40 kV, minor_line, minor_cable)
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_tile_lines(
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
            -- z0-z4: matches power_line_lowzoom_z0_idx
            SELECT kind, max_voltage, is_dc, construction, grid_id, geom
            FROM power_line_lowzoom
            WHERE z <= 4
              AND geom && bounds
              AND (max_voltage >= 200000 OR is_dc)
              AND line_length >= 4.0 * mvt_unit
            UNION ALL
            -- z5-z7: matches power_line_lowzoom_z5_idx
            SELECT kind, max_voltage, is_dc, construction, grid_id, geom
            FROM power_line_lowzoom
            WHERE z >= 5
              AND geom && bounds
              AND (max_voltage >= 40000 OR is_dc)
              AND line_length >= 2.0 * mvt_unit
        )
        SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt
        FROM (
            SELECT
                kind, max_voltage, is_dc, construction, grid_id,
                ST_AsMVTGeom(ST_Simplify(geom, simplify_tol), bounds, 4096, 16, true) AS geom
            FROM filtered
            ORDER BY max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;

        RETURN mvt;
    END IF;

    -- Single-MVT-unit simplification for z8-z10; full precision for z11+
    simplify_tol := CASE WHEN z <= 10 THEN mvt_unit ELSE 0.0 END;
    buf          := CASE WHEN z <= 11 THEN 32 ELSE 64 END;

    WITH filtered AS (
        -- z8-z11: matches power_line_40kv_idx
        SELECT l.*
        FROM power_line l
        WHERE z <= 11
          AND l.geom && bounds
          AND l.kind IN ('line', 'cable')
          AND (l.max_voltage >= 40000 OR l.is_dc)
        UNION ALL
        -- z12-z14: matches power_line_geom_idx
        SELECT l.*
        FROM power_line l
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
            g.grid_id,
            ST_AsMVTGeom(
                CASE WHEN simplify_tol > 0 THEN ST_Simplify(l.geom, simplify_tol) ELSE l.geom END,
                bounds,
                4096,
                buf,
                true
            ) AS geom
        FROM filtered l
        LEFT JOIN power_grid_membership g
            ON g.osm_type = 'W' AND g.osm_id = l.osm_id
        ORDER BY l.max_voltage NULLS FIRST
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Layer 2: power-point (nodes, polygon polylabels, and site relation centroids)
-- Literal partial-index predicates at z5-z7 (power_point_z5_idx) and z8-z9
-- (power_point_z8_idx) avoid scanning ~1M minor substations on wide tiles.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_tile_points(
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
        -- z5-z7: matches power_point_z5_idx
        SELECT p.*
        FROM power_point p
        WHERE z <= 7
          AND p.geom && bounds
          AND (
              (p.kind = 'substation' AND (p.max_voltage >= 200000 OR p.is_dc))
              OR (p.kind = 'plant' AND p.capacity > 300000000)
          )
        UNION ALL
        -- z8-z9: matches power_point_z8_idx
        SELECT p.*
        FROM power_point p
        WHERE z BETWEEN 8 AND 9
          AND p.geom && bounds
          AND (
              (p.kind = 'substation' AND (p.max_voltage >= 40000 OR p.is_dc))
              OR (p.kind = 'plant' AND p.capacity > 30000000)
          )
        UNION ALL
        -- z10-z14: matches power_point_geom_idx
        SELECT p.*
        FROM power_point p
        WHERE z >= 10
          AND p.geom && bounds
          AND (
              (p.kind = 'substation' AND (z >= 12 OR COALESCE(p.substation, '') <> 'minor_distribution'))
              OR (p.kind = 'plant' AND (
                  z >= 12
                  OR (z = 11 AND p.capacity IS NOT NULL)
                  OR (z = 10 AND p.capacity > 30000000)
              ))
              OR (p.kind = 'generator' AND (
                  z >= 14
                  OR COALESCE(p.capacity, power_default_generator_capacity(p.fuel))
                      >= CASE WHEN z < 12 THEN 1000000 ELSE 100000 END
              ))
              OR (z >= 13 AND p.kind IN ('tower', 'converter'))
              OR (z >= 14 AND p.kind IN ('pole', 'portal', 'switch', 'transformer', 'compensator'))
          )
    )
    SELECT ST_AsMVT(q, 'power-point', 4096, 'geom') INTO mvt
    FROM (
        SELECT
            p.osm_type, p.osm_id, p.kind, p.substation, p.construction, p.disused,
            p.max_voltage,
            power_substation_voltage(p.kind, p.max_voltage, p.is_dc) AS substation_voltage,
            p.voltage_pretty, p.frequency, p.is_dc,
            p.fuel, p.capacity, p.capacity_pretty,
            p.name, p.ref, p.refs::text AS refs,
            p.operator, p.operator_wikidata, p.wikidata, p.wikipedia, p.website,
            g.grid_id,
            ST_AsMVTGeom(p.geom, bounds, 4096, 128, true) AS geom
        FROM filtered p
        LEFT JOIN power_grid_membership g
            ON g.osm_type = p.osm_type AND g.osm_id = p.osm_id
        ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Layers 3 & 4: power-polygon (fills) and power-polygon-outline (boundaries)
-- Substation/plant fills use buffer=2 (preserving MapLibre anti-aliasing while
-- shrinking unclipped JOSM overlap 16x); their outlines are emitted as open
-- linestrings via ST_Boundary so clipping never creates tile-edge cut lines.
-- Solar generator polygons keep buffer=32 for fill-outline-color.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_tile_polygons(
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
        SELECT poly, p, g.grid_id
        FROM power_polygon poly
        LEFT JOIN power_point p
            ON p.osm_type = poly.osm_type AND p.osm_id = poly.osm_id
        LEFT JOIN power_grid_membership g
            ON g.osm_type = poly.osm_type AND g.osm_id = poly.osm_id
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
                    (p).max_voltage,
                    power_substation_voltage((poly).kind, (p).max_voltage, (p).is_dc) AS substation_voltage,
                    (p).voltage_pretty, (p).frequency, COALESCE((p).is_dc, false) AS is_dc,
                    (p).capacity, (p).capacity_pretty,
                    (p).name, (p).ref, (p).refs::text AS refs,
                    (p).operator, (p).operator_wikidata, (p).wikidata, (p).wikipedia, (p).website,
                    grid_id,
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
                    power_substation_voltage((poly).kind, (p).max_voltage, (p).is_dc) AS outline_voltage,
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
-- Entry point published by Martin at /power/{z}/{x}/{y}
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_tile(z integer, x integer, y integer)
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

    bounds   := ST_TileEnvelope(z, x, y);
    mvt_unit := 40075016.68557849 / (4096.0 * (1 << z));

    RETURN COALESCE(power_tile_lines(z, bounds, mvt_unit), ''::bytea)
        || COALESCE(power_tile_points(z, bounds), ''::bytea)
        || COALESCE(power_tile_polygons(z, bounds), ''::bytea);
END;
$$;

COMMENT ON FUNCTION power_tile(integer, integer, integer) IS $tj${
  "description": "ΩSM (ohmsm.org) — Worldwide OpenStreetMap power infrastructure vector tiles",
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
