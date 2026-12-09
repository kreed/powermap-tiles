-- Martin PostGIS MVT function source: /power/{z}/{x}/{y}
-- Serves z0-z14 (clients overzoom cleanly to z20+).

CREATE OR REPLACE FUNCTION power_tile(z integer, x integer, y integer)
RETURNS bytea
LANGUAGE plpgsql
STABLE
PARALLEL SAFE
AS $$
DECLARE
    bounds              geometry;
    mvt_line            bytea;
    mvt_point           bytea;
    mvt_polygon         bytea;
    mvt_polygon_outline bytea;
    mvt_unit            double precision;
    simplify_tol        double precision;
BEGIN
    IF z < 0 OR z > 14 THEN
        RETURN ''::bytea;
    END IF;

    bounds := ST_TileEnvelope(z, x, y);
    mvt_unit := 40075016.68557849 / (4096.0 * (1 << z));

    -- 1. power-line layer
    -- Clean 3-tier voltage hierarchy with literal partial-index predicates per branch:
    --   z0-z4:   bulk transmission (>=200 kV + HVDC) from power_line_lowzoom
    --   z5-z7:   sub-transmission + bulk transmission (>=40 kV + HVDC) from power_line_lowzoom
    --   z8-z11:  sub-transmission + bulk transmission (>=40 kV + HVDC) with full inspector metadata
    --   z12-z14: all lines including distribution (<40 kV, minor_line, minor_cable)
    IF z <= 4 THEN
        SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt_line
        FROM (
            SELECT
                kind,
                max_voltage,
                is_dc,
                construction,
                grid_id,
                ST_AsMVTGeom(
                    ST_Simplify(geom, 2.0 * mvt_unit),
                    bounds,
                    4096,
                    16,
                    true
                ) AS geom
            FROM power_line_lowzoom
            WHERE geom && bounds
              AND (max_voltage >= 200000 OR is_dc)
              AND line_length >= 4.0 * mvt_unit
            ORDER BY max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;
    ELSIF z <= 7 THEN
        SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt_line
        FROM (
            SELECT
                kind,
                max_voltage,
                is_dc,
                construction,
                grid_id,
                ST_AsMVTGeom(
                    ST_Simplify(geom, 1.5 * mvt_unit),
                    bounds,
                    4096,
                    16,
                    true
                ) AS geom
            FROM power_line_lowzoom
            WHERE geom && bounds
              AND (max_voltage >= 40000 OR is_dc)
              AND line_length >= 2.0 * mvt_unit
            ORDER BY max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;
    ELSIF z <= 11 THEN
        -- Single-MVT-unit simplification for z8-z10; full precision for z11
        simplify_tol := CASE
            WHEN z <= 10 THEN mvt_unit
            ELSE 0.0
        END;

        SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt_line
        FROM (
            SELECT
                l.osm_id,
                l.kind,
                l.line_subtype,
                l.location,
                l.construction,
                l.disused,
                l.max_voltage,
                l.voltages[1] AS voltage1,
                l.voltages[2] AS voltage2,
                l.voltages[3] AS voltage3,
                cardinality(l.voltages) AS voltage_count,
                l.voltage_pretty,
                l.frequency,
                l.is_dc,
                l.cables,
                l.circuits,
                l.name,
                l.ref,
                l.refs::text AS refs,
                l.operator,
                l.operator_wikidata,
                l.wikidata,
                l.wikipedia,
                l.website,
                g.grid_id,
                ST_AsMVTGeom(
                    CASE WHEN simplify_tol > 0 THEN ST_Simplify(l.geom, simplify_tol) ELSE l.geom END,
                    bounds,
                    4096,
                    32,
                    true
                ) AS geom
            FROM power_line l
            LEFT JOIN power_grid_membership g
                ON g.osm_type = 'W' AND g.osm_id = l.osm_id
            WHERE l.geom && bounds
              AND l.kind IN ('line', 'cable')
              AND (l.max_voltage >= 40000 OR l.is_dc)
            ORDER BY l.max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;
    ELSE
        SELECT ST_AsMVT(q, 'power-line', 4096, 'geom') INTO mvt_line
        FROM (
            SELECT
                l.osm_id,
                l.kind,
                l.line_subtype,
                l.location,
                l.construction,
                l.disused,
                l.max_voltage,
                l.voltages[1] AS voltage1,
                l.voltages[2] AS voltage2,
                l.voltages[3] AS voltage3,
                cardinality(l.voltages) AS voltage_count,
                l.voltage_pretty,
                l.frequency,
                l.is_dc,
                l.cables,
                l.circuits,
                l.name,
                l.ref,
                l.refs::text AS refs,
                l.operator,
                l.operator_wikidata,
                l.wikidata,
                l.wikipedia,
                l.website,
                g.grid_id,
                ST_AsMVTGeom(l.geom, bounds, 4096, 64, true) AS geom
            FROM power_line l
            LEFT JOIN power_grid_membership g
                ON g.osm_type = 'W' AND g.osm_id = l.osm_id
            WHERE l.geom && bounds
            ORDER BY l.max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;
    END IF;

    -- 2. power-point layer (unified nodes, polygon polylabels, and site relation centroids)
    -- Literal partial-index predicates at z5-z7 (power_point_z5_idx) and z8-z9 (power_point_z8_idx)
    -- prevent over-scanning ~1M minor distribution substations on wide low-zoom tiles.
    IF z >= 5 AND z <= 7 THEN
        SELECT ST_AsMVT(q, 'power-point', 4096, 'geom') INTO mvt_point
        FROM (
            SELECT
                p.osm_type,
                p.osm_id,
                p.kind,
                p.substation,
                p.construction,
                p.disused,
                p.max_voltage,
                CASE
                    WHEN p.kind = 'substation' THEN
                        CASE
                            WHEN p.is_dc THEN -1
                            WHEN p.max_voltage >= 20000 THEN p.max_voltage
                            ELSE 0
                        END
                END AS substation_voltage,
                p.voltage_pretty,
                p.frequency,
                p.is_dc,
                p.fuel,
                p.capacity,
                p.capacity_pretty,
                p.name,
                p.ref,
                p.refs::text AS refs,
                p.operator,
                p.operator_wikidata,
                p.wikidata,
                p.wikipedia,
                p.website,
                g.grid_id,
                ST_AsMVTGeom(p.geom, bounds, 4096, 128, true) AS geom
            FROM power_point p
            LEFT JOIN power_grid_membership g
                ON g.osm_type = p.osm_type AND g.osm_id = p.osm_id
            WHERE p.geom && bounds
              AND (
                  (p.kind = 'substation' AND (p.max_voltage >= 200000 OR p.is_dc))
                  OR (p.kind = 'plant' AND p.capacity > 300000000)
              )
            ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;
    ELSIF z >= 8 AND z <= 9 THEN
        SELECT ST_AsMVT(q, 'power-point', 4096, 'geom') INTO mvt_point
        FROM (
            SELECT
                p.osm_type,
                p.osm_id,
                p.kind,
                p.substation,
                p.construction,
                p.disused,
                p.max_voltage,
                CASE
                    WHEN p.kind = 'substation' THEN
                        CASE
                            WHEN p.is_dc THEN -1
                            WHEN p.max_voltage >= 20000 THEN p.max_voltage
                            ELSE 0
                        END
                END AS substation_voltage,
                p.voltage_pretty,
                p.frequency,
                p.is_dc,
                p.fuel,
                p.capacity,
                p.capacity_pretty,
                p.name,
                p.ref,
                p.refs::text AS refs,
                p.operator,
                p.operator_wikidata,
                p.wikidata,
                p.wikipedia,
                p.website,
                g.grid_id,
                ST_AsMVTGeom(p.geom, bounds, 4096, 128, true) AS geom
            FROM power_point p
            LEFT JOIN power_grid_membership g
                ON g.osm_type = p.osm_type AND g.osm_id = p.osm_id
            WHERE p.geom && bounds
              AND (
                  (p.kind = 'substation' AND (p.max_voltage >= 40000 OR p.is_dc))
                  OR (p.kind = 'plant' AND p.capacity > 30000000)
              )
            ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;
    ELSIF z >= 10 THEN
        SELECT ST_AsMVT(q, 'power-point', 4096, 'geom') INTO mvt_point
        FROM (
            SELECT
                p.osm_type,
                p.osm_id,
                p.kind,
                p.substation,
                p.construction,
                p.disused,
                p.max_voltage,
                CASE
                    WHEN p.kind = 'substation' THEN
                        CASE
                            WHEN p.is_dc THEN -1
                            WHEN p.max_voltage >= 20000 THEN p.max_voltage
                            ELSE 0
                        END
                END AS substation_voltage,
                p.voltage_pretty,
                p.frequency,
                p.is_dc,
                p.fuel,
                p.capacity,
                p.capacity_pretty,
                p.name,
                p.ref,
                p.refs::text AS refs,
                p.operator,
                p.operator_wikidata,
                p.wikidata,
                p.wikipedia,
                p.website,
                g.grid_id,
                ST_AsMVTGeom(p.geom, bounds, 4096, 128, true) AS geom
            FROM power_point p
            LEFT JOIN power_grid_membership g
                ON g.osm_type = p.osm_type AND g.osm_id = p.osm_id
            WHERE p.geom && bounds
              AND (
                  (p.kind = 'substation' AND CASE
                      WHEN z < 12 THEN COALESCE(p.substation, '') <> 'minor_distribution'
                      ELSE true
                  END)
                  OR (p.kind = 'plant' AND CASE
                      WHEN z < 11 THEN p.capacity > 30000000
                      WHEN z < 12 THEN p.capacity IS NOT NULL
                      ELSE true
                  END)
                  OR (p.kind = 'generator' AND CASE
                      WHEN z < 14 THEN COALESCE(p.capacity, CASE p.fuel
                          WHEN 'nuclear'    THEN 500000000
                          WHEN 'coal'       THEN 100000000
                          WHEN 'gas'        THEN 50000000
                          WHEN 'oil'        THEN 10000000
                          WHEN 'geothermal' THEN 10000000
                          WHEN 'wind'       THEN 2000000
                          WHEN 'hydro'      THEN 500000
                          WHEN 'biomass'    THEN 500000
                          WHEN 'biogas'     THEN 500000
                          WHEN 'waste'      THEN 500000
                          WHEN 'battery'    THEN 100000
                          ELSE 0
                      END) >= CASE WHEN z < 12 THEN 1000000 ELSE 100000 END
                      ELSE true
                  END)
                  OR (z >= 13 AND p.kind IN ('tower', 'converter'))
                  OR (z >= 14 AND p.kind IN ('pole', 'portal', 'switch', 'transformer', 'compensator'))
              )
            ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;
    END IF;

    -- 3. power-polygon (fills) and power-polygon-outline (open-linestring boundaries)
    -- Substation and plant polygons use buffer=2 (enough to avoid MapLibre subpixel
    -- anti-aliasing seams while shrinking unclipped JOSM fill overlap 16x), and their
    -- outlines are emitted as open linestrings via ST_Boundary (clipped without
    -- artificial tile-edge closing segments). Solar generator polygons keep buffer=32
    -- for fill-outline-color.
    IF z >= 11 THEN
        WITH polys AS (
            SELECT
                poly.osm_type,
                poly.osm_id,
                poly.kind,
                poly.substation,
                poly.fuel,
                poly.construction,
                poly.disused,
                p.max_voltage,
                CASE
                    WHEN poly.kind = 'substation' THEN
                        CASE
                            WHEN COALESCE(p.is_dc, false) THEN -1
                            WHEN p.max_voltage >= 20000 THEN p.max_voltage
                            ELSE 0
                        END
                END AS substation_voltage,
                p.voltage_pretty,
                p.frequency,
                COALESCE(p.is_dc, false) AS is_dc,
                p.capacity,
                p.capacity_pretty,
                p.name,
                p.ref,
                p.refs::text AS refs,
                p.operator,
                p.operator_wikidata,
                p.wikidata,
                p.wikipedia,
                p.website,
                g.grid_id,
                poly.geom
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
                        osm_type,
                        osm_id,
                        kind,
                        substation,
                        fuel,
                        construction,
                        disused,
                        max_voltage,
                        substation_voltage,
                        voltage_pretty,
                        frequency,
                        is_dc,
                        capacity,
                        capacity_pretty,
                        name,
                        ref,
                        refs,
                        operator,
                        operator_wikidata,
                        wikidata,
                        wikipedia,
                        website,
                        grid_id,
                        ST_AsMVTGeom(
                            geom,
                            bounds,
                            4096,
                            CASE WHEN kind = 'generator' THEN 32 ELSE 2 END,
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
                        kind AS outline_kind,
                        max_voltage AS outline_max_voltage,
                        is_dc AS outline_is_dc,
                        substation_voltage AS outline_voltage,
                        ST_AsMVTGeom(ST_Boundary(geom), bounds, 4096, 16, true) AS geom
                    FROM polys
                    WHERE kind IN ('substation', 'plant')
                ) q
                WHERE q.geom IS NOT NULL
            )
        INTO mvt_polygon, mvt_polygon_outline;
    END IF;

    RETURN COALESCE(mvt_line, ''::bytea)
        || COALESCE(mvt_point, ''::bytea)
        || COALESCE(mvt_polygon, ''::bytea)
        || COALESCE(mvt_polygon_outline, ''::bytea);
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
