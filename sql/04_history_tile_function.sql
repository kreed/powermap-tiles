-- Martin PostGIS MVT function source: /history/{z}/{x}/{y}
-- Serves native z0-z14 historical tiles on demand (clients overzoom to z20+).
-- Emits the exact same MVT layers, zoom tiers, and wire columns as sql/03_tile_function.sql
-- (plus `vf` / `vt` Unix timestamps for client-side time-lapse filtering) so
-- MapLibre renders Live and History from one identical style (`power-layers.ts`).
--
-- Installed automatically on worker startup alongside live SQL; returns empty tiles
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
        simplify_tol := power_line_simplify_tol(z, mvt_unit);
        buf          := power_line_buffer(z);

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
        SELECT ST_AsMVT(q, 'power-line', 8192, 'geom') INTO mvt
        FROM (
            SELECT
                kind,
                max_voltage,
                is_dc,
                construction,
                vf,
                vt,
                ST_AsMVTGeom(ST_Simplify(geom, simplify_tol), bounds, 8192, buf, true) AS geom
            FROM filtered
            ORDER BY max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;

        RETURN mvt;
    END IF;

    simplify_tol := power_line_simplify_tol(z, mvt_unit);
    buf          := power_line_buffer(z);

    WITH filtered AS (
        -- z8-z11: matches power_line_history_40kv_idx
        SELECT l.*
        FROM power_line_history l
        WHERE z <= 11
          AND l.geom && bounds
          AND l.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
          AND (l.max_voltage >= 40000 OR l.is_dc)
        UNION ALL
        -- z12-z14: matches power_line_history_geom_idx (way portals only at z14+)
        SELECT l.*
        FROM power_line_history l
        WHERE z >= 12
          AND l.geom && bounds
          AND (l.kind <> 'portal' OR z >= 14)
    )
    SELECT ST_AsMVT(q, 'power-line', 8192, 'geom') INTO mvt
    FROM (
        SELECT
            l.osm_id, l.kind, l.line_subtype, l.location, l.layer,
            power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer) AS z_tier,
            l.construction, l.disused,
            l.max_voltage, l.voltages[1] AS voltage1, l.voltages[2] AS voltage2,
            l.voltages[3] AS voltage3, l.voltages[4] AS voltage4,
            cardinality(l.voltages) AS voltage_count,
            l.voltage_pretty, l.frequency, l.is_dc, l.cables, l.circuits,
            l.name, l.ref, l.refs::text AS refs,
            l.operator, l.operator_wikidata, l.start_date, l.wikidata, l.wikipedia, l.website,
            l.vf, l.vt,
            ST_AsMVTGeom(
                CASE WHEN simplify_tol > 0 THEN ST_Simplify(l.geom, simplify_tol) ELSE l.geom END,
                bounds,
                8192,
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

    IF z <= 9 THEN
        WITH filtered AS (
            -- z5-z7: matches power_point_history_lowzoom_z5_idx
            SELECT p.*
            FROM power_point_history_lowzoom p
            WHERE z <= 7
              AND p.geom && bounds
              AND (
                  (p.kind = 'substation' AND (p.max_voltage >= 200000 OR p.is_dc))
                  OR (p.kind = 'plant' AND NOT p.disused AND p.capacity > 300000000)
              )
              AND NOT (p.kind = 'substation' AND power_substation_is_minor(p.substation, p.max_voltage))
            UNION ALL
            -- z8-z9: matches power_point_history_lowzoom_z8_idx
            SELECT p.*
            FROM power_point_history_lowzoom p
            WHERE z >= 8
              AND p.geom && bounds
              AND NOT (p.kind = 'substation' AND power_substation_is_minor(p.substation, p.max_voltage))
        )
        SELECT ST_AsMVT(q, 'power-point', 8192, 'geom') INTO mvt
        FROM (
            SELECT
                p.osm_type, p.osm_id, p.kind, p.substation,
                p.location, p.construction, p.disused,
                p.max_voltage, p.voltage_pretty, p.frequency, p.is_dc,
                CASE
                    WHEN p.kind = 'substation'
                    THEN power_substation_is_hvdc(p.substation, p.frequency, p.is_dc)
                END AS is_hvdc,
                p.fuel, p.capacity, p.capacity_pretty,
                p.name, p.ref, p.refs::text AS refs,
                p.operator, p.operator_wikidata, p.start_date, p.wikidata, p.wikipedia, p.website,
                p.vf, p.vt,
                ST_AsMVTGeom(p.geom, bounds, 8192, 256, true) AS geom
            FROM filtered p
            ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;

        RETURN mvt;
    END IF;

    WITH filtered AS (
        -- z10-z12: matches power_point_history_major_idx (skips equipment & <100 kW rooftop solar)
        SELECT p.*
        FROM power_point_history p
        WHERE z BETWEEN 10 AND 12
          AND p.geom && bounds
          AND (
              p.kind IN ('substation', 'plant')
              OR (
                  p.kind = 'generator'
                  AND (
                      p.capacity >= 100000
                      OR p.fuel IN (
                          'nuclear', 'coal', 'gas', 'oil', 'geothermal',
                          'wind', 'hydro', 'biomass', 'biogas', 'waste', 'battery'
                      )
                  )
              )
          )
          AND power_point_visible_z10(z, p.kind, p.substation, p.max_voltage, p.fuel, p.capacity)
        UNION ALL
        -- z13-z14: matches power_point_history_geom_idx (adds towers, converters, poles, substation equipment)
        SELECT p.*
        FROM power_point_history p
        WHERE z >= 13
          AND p.geom && bounds
          AND power_point_visible_z10(z, p.kind, p.substation, p.max_voltage, p.fuel, p.capacity)
    )
    SELECT ST_AsMVT(q, 'power-point', 8192, 'geom') INTO mvt
    FROM (
        SELECT * FROM (
            SELECT
                p.osm_type, p.osm_id, p.kind, p.substation, p.compensator,
                p.switch, p.transformer, p.rating,
                ctx.angle, ctx.min_tier, ctx.max_tier,
                ctx.line_max_voltage, ctx.line_is_dc,
                p.location, p.construction, p.disused,
                p.max_voltage, p.voltage_pretty, p.frequency, p.is_dc,
                CASE
                    WHEN p.kind = 'substation'
                    THEN power_substation_is_hvdc(p.substation, p.frequency, p.is_dc)
                END AS is_hvdc,
                p.fuel, p.capacity, p.capacity_pretty,
                p.name, p.ref, p.refs::text AS refs,
                p.operator, p.operator_wikidata, p.start_date, p.wikidata, p.wikipedia, p.website,
                p.vf, p.vt,
                ST_AsMVTGeom(p.geom, bounds, 8192, 256, true) AS geom
            FROM filtered p
            LEFT JOIN LATERAL (
                WITH candidates AS (
                    SELECT
                        l.osm_id,
                        l.max_voltage,
                        l.is_dc,
                        power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer) AS z_tier,
                        ST_DWithin(ST_Points(l.geom), p.geom, 0.001) AS is_vertex,
                        (COALESCE(l.location, '') = 'underground') AS is_ug,
                        CASE l.line_subtype
                            WHEN 'bay' THEN 0
                            WHEN 'busbar' THEN 1
                            ELSE 2
                        END AS subtype_rank,
                        ST_Distance(l.geom, p.geom) AS dist,
                        CASE
                            WHEN p.kind IN ('tower', 'portal', 'switch', 'transformer', 'compensator')
                            THEN power_line_azimuth_at(l.geom, p.geom)
                        END AS az
                    FROM power_line_history l
                    WHERE z >= 13
                      AND p.kind IN ('tower', 'portal', 'switch', 'transformer', 'compensator', 'converter')
                      AND l.kind <> 'portal'
                      AND l.vf < p.vt
                      AND l.vt > p.vf
                      AND ST_DWithin(l.geom, p.geom, 2.0)
                      AND ST_Length(l.geom) > 0
                )
                SELECT
                    (
                        SELECT c.az
                        FROM candidates c
                        WHERE p.kind IN ('tower', 'portal', 'switch', 'transformer', 'compensator')
                          AND c.az IS NOT NULL
                          AND (c.is_vertex OR c.is_ug = (COALESCE(p.location, '') = 'underground'))
                        ORDER BY
                            (NOT c.is_vertex) ASC,
                            (c.is_ug <> (COALESCE(p.location, '') = 'underground')) ASC,
                            CASE WHEN c.is_vertex THEN (
                                SELECT COUNT(DISTINCT o.osm_id)
                                FROM candidates o
                                WHERE o.is_vertex
                                  AND o.is_ug = c.is_ug
                                  AND o.az IS NOT NULL
                                  AND LEAST(abs(o.az - c.az), 180 - abs(o.az - c.az)) <= 10
                            ) ELSE 0 END DESC,
                            CASE WHEN c.is_vertex THEN (
                                SELECT round(SUM(cos(radians(2.0 * (o.az - c.az))))::numeric, 2)
                                FROM (
                                    SELECT DISTINCT ON (osm_id) osm_id, az
                                    FROM candidates
                                    WHERE is_vertex
                                      AND is_ug = c.is_ug
                                      AND az IS NOT NULL
                                ) o
                            ) ELSE 0 END DESC,
                            c.subtype_rank ASC,
                            c.dist ASC,
                            c.osm_id ASC
                        LIMIT 1
                    ) AS angle,
                    MIN(c.z_tier) FILTER (WHERE c.is_vertex) AS min_tier,
                    MAX(c.z_tier) FILTER (WHERE c.is_vertex) AS max_tier,
                    MAX(c.max_voltage) FILTER (WHERE c.is_vertex) AS line_max_voltage,
                    bool_or(c.is_dc) FILTER (WHERE c.is_vertex) AS line_is_dc
                FROM candidates c
            ) ctx ON true
            ORDER BY p.max_voltage NULLS FIRST, p.capacity NULLS FIRST
        ) pts
        UNION ALL
        SELECT
            'W'::char(1) AS osm_type,
            l.osm_id,
            'portal_post'::text AS kind,
            NULL::text AS substation,
            NULL::text AS compensator,
            NULL::text AS switch,
            NULL::text AS transformer,
            NULL::text AS rating,
            NULL::integer AS angle,
            NULL::integer AS min_tier,
            NULL::integer AS max_tier,
            NULL::integer AS line_max_voltage,
            NULL::boolean AS line_is_dc,
            l.location,
            l.construction,
            l.disused,
            NULL::integer AS max_voltage,
            NULL::text AS voltage_pretty,
            NULL::text AS frequency,
            false AS is_dc,
            NULL::boolean AS is_hvdc,
            NULL::text AS fuel,
            NULL::bigint AS capacity,
            NULL::text AS capacity_pretty,
            NULL::text AS name,
            NULL::text AS ref,
            NULL::text AS refs,
            NULL::text AS operator,
            NULL::text AS operator_wikidata,
            NULL::text AS start_date,
            NULL::text AS wikidata,
            NULL::text AS wikipedia,
            NULL::text AS website,
            l.vf,
            l.vt,
            ST_AsMVTGeom(ep.geom, bounds, 8192, 256, true) AS geom
        FROM power_line_history l
        CROSS JOIN LATERAL (
            VALUES (ST_StartPoint(l.geom)), (ST_EndPoint(l.geom))
        ) AS ep(geom)
        WHERE z >= 14
          AND l.kind = 'portal'
          AND l.geom && bounds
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
        SELECT
            poly,
            ST_SimplifyPreserveTopology(poly.geom, 0.05) AS simp_geom,
            p
        FROM power_polygon_history poly
        LEFT JOIN power_point_history p
            ON p.kind IN ('substation', 'plant', 'generator', 'switchgear')
           AND p.osm_type = poly.osm_type
           AND p.osm_id = poly.osm_id
           AND p.vf = poly.vf
           AND p.vt = poly.vt
        WHERE poly.geom && bounds
          AND power_polygon_visible(z, poly.kind, poly.substation, p.max_voltage)
    )
    SELECT
        (
            SELECT ST_AsMVT(q, 'power-polygon', 8192, 'geom')
            FROM (
                SELECT
                    (poly).osm_type, (poly).osm_id, (poly).kind, (poly).substation,
                    (p).location,
                    (poly).fuel, (poly).construction, (poly).disused,
                    (p).max_voltage, (p).voltage_pretty, (p).frequency,
                    COALESCE((p).is_dc, false) AS is_dc,
                    CASE
                        WHEN (poly).kind = 'substation'
                        THEN power_substation_is_hvdc((poly).substation, (p).frequency, (p).is_dc)
                    END AS is_hvdc,
                    (p).capacity, (p).capacity_pretty,
                    (p).name, (p).ref, (p).refs::text AS refs,
                    (p).operator, (p).operator_wikidata, (p).start_date, (p).wikidata, (p).wikipedia, (p).website,
                    (poly).vf, (poly).vt,
                    ST_AsMVTGeom(
                        simp_geom,
                        bounds,
                        8192,
                        power_polygon_buffer((poly).kind),
                        true
                    ) AS geom
                FROM polys
            ) q
            WHERE q.geom IS NOT NULL
        ),
        (
            SELECT ST_AsMVT(q, 'power-polygon-outline', 8192, 'geom')
            FROM (
                SELECT
                    (poly).kind AS outline_kind,
                    (p).max_voltage AS outline_max_voltage,
                    COALESCE((p).is_dc, false) AS outline_is_dc,
                    CASE
                        WHEN (poly).kind = 'substation'
                        THEN power_substation_is_hvdc((poly).substation, (p).frequency, (p).is_dc)
                    END AS outline_is_hvdc,
                    (poly).disused AS outline_disused,
                    (poly).construction AS outline_construction,
                    (poly).vf, (poly).vt,
                    ST_AsMVTGeom(ST_Boundary(simp_geom), bounds, 8192, 32, true) AS geom
                FROM polys
                WHERE (poly).kind IN ('substation', 'plant', 'switchgear')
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
    mvt_unit := power_mvt_unit(z);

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
