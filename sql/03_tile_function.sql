-- Martin PostGIS MVT function source: /power/{z}/{x}/{y}
-- Serves z0-z14 (clients overzoom cleanly to z20+).
--
-- Structured as per-layer builders sharing scalar helpers from 00_helpers.sql
-- so each layer's MVT column projection is defined once while preserving literal
-- partial-index predicates (see 01_indexes.sql and 02_lowzoom.sql). Only
-- public.power_tile is published by Martin (auto_publish.functions = false).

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
        simplify_tol := power_line_simplify_tol(z, mvt_unit);
        buf          := power_line_buffer(z);

        WITH filtered AS (
            -- z0-z4: matches power_line_lowzoom_z0_idx
            SELECT kind, max_voltage, is_dc, construction, grid_id, grid_ids, circuit_ids, geom
            FROM power_line_lowzoom
            WHERE z <= 4
              AND geom && bounds
              AND (max_voltage >= 200000 OR is_dc)
              AND line_length >= 4.0 * mvt_unit
            UNION ALL
            -- z5-z7: matches power_line_lowzoom_z5_idx
            SELECT kind, max_voltage, is_dc, construction, grid_id, grid_ids, circuit_ids, geom
            FROM power_line_lowzoom
            WHERE z >= 5
              AND geom && bounds
              AND (max_voltage >= 40000 OR is_dc)
              AND line_length >= 2.0 * mvt_unit
        )
        SELECT ST_AsMVT(q, 'power-line', 8192, 'geom') INTO mvt
        FROM (
            SELECT
                f.kind, f.max_voltage, f.is_dc, f.construction, f.grid_id, f.grid_ids,
                f.circuit_ids,
                round(gs.approx_km)::integer AS grid_km,
                gs.name AS grid_name,
                CASE
                    WHEN gs.colliding_seeds IS NOT NULL AND cardinality(gs.colliding_seeds) > 1
                    THEN ';' || array_to_string(gs.colliding_seeds, ';') || ';'
                END AS grid_colliding_seeds,
                gs.seams::text AS grid_seams,
                ST_AsMVTGeom(ST_Simplify(f.geom, simplify_tol), bounds, 8192, buf, true) AS geom
            FROM filtered f
            LEFT JOIN power_grid_stats gs
                ON gs.grid_id = f.grid_id
            ORDER BY f.max_voltage NULLS FIRST
        ) q
        WHERE q.geom IS NOT NULL;

        RETURN mvt;
    END IF;

    -- Single-MVT-unit simplification for z8-z10; 5 cm collinear cleanup for z11+
    simplify_tol := power_line_simplify_tol(z, mvt_unit);
    buf          := power_line_buffer(z);

    WITH filtered AS (
        -- z8-z11: matches power_line_40kv_idx
        SELECT l.*
        FROM power_line l
        WHERE z <= 11
          AND l.geom && bounds
          AND l.kind IN ('line', 'cable')
          AND (l.max_voltage >= 40000 OR l.is_dc)
        UNION ALL
        -- z12-z14: matches power_line_geom_idx (way portals only at z14+)
        SELECT l.*
        FROM power_line l
        WHERE z >= 12
          AND l.geom && bounds
          AND (l.kind <> 'portal' OR z >= 14)
    )
    SELECT ST_AsMVT(q, 'power-line', 8192, 'geom') INTO mvt
    FROM (
        SELECT
            l.osm_id, l.kind, l.line_subtype, l.location, l.layer,
            power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer) AS z_tier,
            l.construction, l.disused, l.normally_open, l.transmission_system,
            l.max_voltage, l.voltages[1] AS voltage1, l.voltages[2] AS voltage2,
            l.voltages[3] AS voltage3, l.voltages[4] AS voltage4,
            cardinality(l.voltages) AS voltage_count,
            l.voltage_pretty, l.frequency, l.is_dc, l.cables, l.circuits,
            l.name, l.ref, l.refs::text AS refs,
            l.operator, l.operator_wikidata, l.start_date, l.wikidata, l.wikipedia, l.website,
            CASE WHEN sp.osm_id IS NOT NULL THEN sp.grid_id ELSE g.grid_id END AS grid_id,
            CASE
                WHEN sp.osm_id IS NOT NULL THEN
                    CASE
                        WHEN sp.grid_ids IS NOT NULL AND cardinality(sp.grid_ids) > 1
                        THEN ';' || array_to_string(sp.grid_ids, ';') || ';'
                    END
                ELSE
                    CASE
                        WHEN g.grid_ids IS NOT NULL AND cardinality(g.grid_ids) > 1
                        THEN ';' || array_to_string(g.grid_ids, ';') || ';'
                    END
            END AS grid_ids,
            round(gs.approx_km)::integer AS grid_km,
            gs.name AS grid_name,
            CASE
                WHEN gs.colliding_seeds IS NOT NULL AND cardinality(gs.colliding_seeds) > 1
                THEN ';' || array_to_string(gs.colliding_seeds, ';') || ';'
            END AS grid_colliding_seeds,
            gs.seams::text AS grid_seams,
            COALESCE(sp.circuit_ids, cs.circuit_ids) AS circuit_ids,
            CASE WHEN z >= 13 THEN COALESCE(sp.circuits, cs.circuits) END AS circuit_rels,
            ST_AsMVTGeom(
                CASE
                    WHEN simplify_tol > 0 THEN ST_Simplify(COALESCE(sp.geom, l.geom), simplify_tol)
                    ELSE COALESCE(sp.geom, l.geom)
                END,
                bounds,
                8192,
                buf,
                true
            ) AS geom
        FROM filtered l
        LEFT JOIN power_grid_line_split sp
            ON sp.osm_id = l.osm_id
        LEFT JOIN power_grid_membership g
            ON g.osm_type = 'W' AND g.osm_id = l.osm_id AND sp.osm_id IS NULL
        LEFT JOIN power_grid_stats gs
            ON gs.grid_id = CASE WHEN sp.osm_id IS NOT NULL THEN sp.grid_id ELSE g.grid_id END
        LEFT JOIN power_circuit_summary cs
            ON cs.member_kind = 'L' AND cs.osm_type = 'W' AND cs.osm_id = l.osm_id AND sp.osm_id IS NULL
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
          AND NOT (p.kind = 'substation' AND power_substation_is_minor(p.substation, p.max_voltage))
          AND NOT (p.kind = 'plant' AND p.disused)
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
          AND NOT (p.kind = 'substation' AND power_substation_is_minor(p.substation, p.max_voltage))
          AND NOT (p.kind = 'plant' AND p.disused)
        UNION ALL
        -- z10-z12: matches power_point_z10_cap_idx (skips equipment & <100 kW rooftop solar nodes)
        SELECT p.*
        FROM power_point p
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
        -- z13-z14: matches power_point_geom_idx (adds towers, converters, poles, substation equipment)
        SELECT p.*
        FROM power_point p
        WHERE z >= 13
          AND p.geom && bounds
          AND power_point_visible_z10(z, p.kind, p.substation, p.max_voltage, p.fuel, p.capacity)
    ),
    mixed_tier_pts AS (
        SELECT
            ST_SnapToGrid((dp).geom, 0.01) AS gpt
        FROM power_line l
        CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
        WHERE z >= 14
          AND l.geom && bounds
          AND l.kind <> 'portal'
          AND (dp).geom && bounds
        GROUP BY 1
        HAVING MIN(power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer)) <= 0
           AND MAX(power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer)) >= 1
    )
    SELECT ST_AsMVT(q, 'power-point', 8192, 'geom') INTO mvt
    FROM (
        SELECT * FROM (
            SELECT
                p.osm_type, p.osm_id, p.kind, p.substation, p.compensator,
                p.switch, p.transformer, p.rating,
                ctx.angle,
                ctx.min_tier,
                ctx.max_tier,
                ctx.line_max_voltage,
                ctx.line_is_dc,
                CASE
                    WHEN z >= 14
                     AND p.kind IN ('pole', 'tower', 'portal')
                     AND NOT p.normally_open
                     AND lower(trim(COALESCE(p.jumper, ''))) <> 'no'
                     AND COALESCE(p.line_management, '') <> 'cross'
                     AND (
                         (p.kind = 'pole' AND mt.gpt IS NOT NULL)
                         OR (p.kind IN ('tower', 'portal') AND ctx.min_tier <= 0 AND ctx.max_tier >= 1)
                     )
                    THEN true
                END AS has_riser,
                p.location, p.construction, p.disused, p.normally_open, p.jumper, p.line_management,
                p.max_voltage, p.voltage_pretty, p.frequency, p.is_dc,
                CASE
                    WHEN p.kind = 'substation'
                    THEN power_substation_is_hvdc(p.substation, p.frequency, p.is_dc)
                END AS is_hvdc,
                p.fuel, p.capacity, p.capacity_pretty,
                p.name, p.ref, p.refs::text AS refs,
                p.operator, p.operator_wikidata, p.start_date, p.wikidata, p.wikipedia, p.website,
                g.grid_id,
                CASE
                    WHEN g.grid_ids IS NOT NULL AND cardinality(g.grid_ids) > 1
                    THEN ';' || array_to_string(g.grid_ids, ';') || ';'
                END AS grid_ids,
                round(gs.approx_km)::integer AS grid_km,
                gs.name AS grid_name,
                CASE
                    WHEN gs.colliding_seeds IS NOT NULL AND cardinality(gs.colliding_seeds) > 1
                    THEN ';' || array_to_string(gs.colliding_seeds, ';') || ';'
                END AS grid_colliding_seeds,
                gs.seams::text AS grid_seams,
                cs.circuit_ids,
                CASE WHEN z >= 13 THEN cs.circuits END AS circuit_rels,
                CASE
                    WHEN z >= 13 AND ss.osm_id IS NOT NULL
                    THEN jsonb_strip_nulls(jsonb_build_object(
                        'r', ss.role,
                        'd', ss.detail,
                        'n', ss.note
                    ))::text
                END AS sub_solver,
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
                    FROM power_line l
                    WHERE z >= 13
                      AND p.kind IN ('tower', 'portal', 'switch', 'transformer', 'compensator', 'converter')
                      AND l.kind <> 'portal'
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
                                SELECT COUNT(*)
                                FROM candidates o
                                WHERE o.is_vertex
                                  AND o.is_ug = c.is_ug
                                  AND o.az IS NOT NULL
                                  AND LEAST(abs(o.az - c.az), 180 - abs(o.az - c.az)) <= 10
                            ) ELSE 0 END DESC,
                            CASE WHEN c.is_vertex THEN (
                                SELECT round(SUM(cos(radians(2.0 * (o.az - c.az))))::numeric, 2)
                                FROM candidates o
                                WHERE o.is_vertex
                                  AND o.is_ug = c.is_ug
                                  AND o.az IS NOT NULL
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
            LEFT JOIN mixed_tier_pts mt
                ON z >= 14
               AND p.kind = 'pole'
               AND mt.gpt = ST_SnapToGrid(p.geom, 0.01)
            LEFT JOIN power_grid_membership g
                ON g.osm_type = p.osm_type AND g.osm_id = p.osm_id
            LEFT JOIN power_grid_stats gs
                ON gs.grid_id = g.grid_id
            LEFT JOIN power_circuit_summary cs
                ON p.kind = 'substation'
               AND cs.member_kind = 'S'
               AND cs.osm_type = p.osm_type
               AND cs.osm_id = p.osm_id
            LEFT JOIN power_solved_substation ss
                ON z >= 13
               AND p.kind = 'substation'
               AND ss.osm_type = p.osm_type
               AND ss.osm_id = p.osm_id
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
            NULL::boolean AS has_riser,
            l.location,
            l.construction,
            l.disused,
            false AS normally_open,
            NULL::text AS jumper,
            NULL::text AS line_management,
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
            NULL::text AS grid_id,
            NULL::text AS grid_ids,
            NULL::integer AS grid_km,
            NULL::text AS grid_name,
            NULL::text AS grid_colliding_seeds,
            NULL::text AS grid_seams,
            NULL::text AS circuit_ids,
            NULL::text AS circuit_rels,
            NULL::text AS sub_solver,
            ST_AsMVTGeom(ep.geom, bounds, 8192, 256, true) AS geom
        FROM power_line l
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
-- Substation/plant outlines are emitted as open linestrings via ST_Boundary so
-- tile-edge clipping never creates synthetic cut lines. Solar generator polygons
-- keep buffer=32 for fill-outline-color.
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
        SELECT
            poly,
            ST_SimplifyPreserveTopology(poly.geom, 0.05) AS simp_geom,
            p,
            g.grid_id,
            CASE
                WHEN g.grid_ids IS NOT NULL AND cardinality(g.grid_ids) > 1
                THEN ';' || array_to_string(g.grid_ids, ';') || ';'
            END AS grid_ids,
            round(gs.approx_km)::integer AS grid_km,
            gs.name AS grid_name,
            CASE
                WHEN gs.colliding_seeds IS NOT NULL AND cardinality(gs.colliding_seeds) > 1
                THEN ';' || array_to_string(gs.colliding_seeds, ';') || ';'
            END AS grid_colliding_seeds,
            gs.seams::text AS grid_seams,
            cs.circuit_ids
        FROM power_polygon poly
        LEFT JOIN power_point p
            ON p.osm_type = poly.osm_type AND p.osm_id = poly.osm_id
        LEFT JOIN power_grid_membership g
            ON g.osm_type = poly.osm_type AND g.osm_id = poly.osm_id
        LEFT JOIN power_grid_stats gs
            ON gs.grid_id = g.grid_id
        LEFT JOIN power_circuit_summary cs
            ON poly.kind = 'substation'
           AND cs.member_kind = 'S'
           AND cs.osm_type = poly.osm_type
           AND cs.osm_id = poly.osm_id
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
                    grid_id,
                    grid_ids,
                    grid_km,
                    grid_name,
                    grid_colliding_seeds,
                    grid_seams,
                    circuit_ids,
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
                    grid_id,
                    grid_ids,
                    circuit_ids,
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
-- Layer 5: power-junction (z14 electrical connection dots)
-- Emits deg >= 3 shared vertices involving busbars/bays or inside substation
-- polygons (excluding equipment/support/crossing nodes), plus explicit
-- power=connection and power=tap nodes anywhere on the map (including outside
-- substations and at cable/overhead transitions).
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_tile_junctions(
    z integer,
    bounds geometry
)
RETURNS bytea
LANGUAGE plpgsql
STABLE
PARALLEL SAFE
AS $$
DECLARE
    mvt      bytea;
    expanded geometry;
BEGIN
    IF z < 14 THEN
        RETURN NULL;
    END IF;

    expanded := ST_Expand(bounds, 80);

    WITH raw_vertices AS (
        SELECT
            ST_SnapToGrid((dp).geom, 0.01) AS gpt,
            array_agg(DISTINCT l.osm_id) AS way_ids,
            SUM(CASE
                WHEN l.kind IN ('line', 'minor_line') AND COALESCE(l.location, '') <> 'underground'
                THEN CASE WHEN (dp).path[1] IN (1, ST_NPoints(l.geom)) THEN 1 ELSE 2 END
                ELSE 0
            END) AS deg_non_ug,
            COUNT(DISTINCT l.osm_id) FILTER (
                WHERE l.kind IN ('line', 'minor_line') AND COALESCE(l.location, '') <> 'underground'
            ) AS way_count_non_ug,
            bool_or(l.line_subtype = 'busbar') AS on_busbar,
            bool_or(l.line_subtype IN ('busbar', 'bay')) AS has_sub_line,
            MIN(power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer)) AS min_tier,
            MAX(power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer)) AS max_tier,
            MAX(l.max_voltage) AS max_voltage,
            bool_or(l.is_dc) AS is_dc,
            bool_and(l.disused) AS disused,
            bool_and(l.construction) AS construction
        FROM power_line l
        CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
        WHERE l.geom && expanded
          AND l.kind <> 'portal'
          AND (dp).geom && expanded
        GROUP BY 1
        HAVING COUNT(DISTINCT l.osm_id) >= 2
    ),
    topo_classified AS (
        SELECT
            j.gpt,
            j.way_ids,
            j.on_busbar,
            j.min_tier,
            j.max_tier,
            j.max_voltage,
            j.is_dc,
            j.disused,
            j.construction,
            (
                NOT pf.has_support_or_eq
                AND j.deg_non_ug >= 3
                AND j.way_count_non_ug >= 2
                AND (
                    j.has_sub_line
                    OR EXISTS (
                        SELECT 1
                        FROM power_polygon s
                        WHERE s.kind IN ('substation', 'switchgear')
                          AND s.geom && j.gpt
                          AND ST_Intersects(s.geom, j.gpt)
                    )
                )
            ) AS is_dot,
            (
                NOT pf.has_tx
                AND j.min_tier <= 0
                AND j.max_tier >= 1
            ) AS is_riser
        FROM raw_vertices j
        CROSS JOIN LATERAL (
            SELECT
                COALESCE(bool_or(
                    p.normally_open
                    OR lower(trim(COALESCE(p.jumper, ''))) = 'no'
                    OR p.line_management = 'cross'
                ), false) AS has_blocker,
                COALESCE(bool_or(p.kind IN ('connection', 'tap')), false) AS has_explicit_conn,
                COALESCE(bool_or(p.kind IN ('transformer', 'compensator')), false) AS has_tx,
                COALESCE(bool_or(p.kind IN (
                    'tower', 'pole', 'portal', 'switch', 'transformer', 'compensator', 'converter'
                )), false) AS has_support_or_eq
            FROM power_point p
            WHERE p.geom && ST_Expand(j.gpt, 0.6)
              AND ST_DWithin(p.geom, j.gpt, 0.6)
        ) pf
        WHERE NOT pf.has_blocker
          AND NOT pf.has_explicit_conn
    ),
    topo_junctions AS (
        SELECT
            gpt,
            way_ids,
            on_busbar,
            min_tier,
            max_tier,
            max_voltage,
            is_dc,
            disused,
            construction,
            (NOT is_dot) AS riser_only
        FROM topo_classified
        WHERE is_dot OR is_riser
    ),
    explicit_connections AS (
        SELECT
            ST_SnapToGrid(p.geom, 0.01) AS gpt,
            COALESCE(inc.way_ids, ARRAY[]::bigint[]) AS way_ids,
            COALESCE(inc.on_busbar, false) AS on_busbar,
            COALESCE(
                inc.min_tier,
                CASE WHEN COALESCE(p.location, '') = 'underground' THEN -1 ELSE 1 END
            ) AS min_tier,
            COALESCE(
                inc.max_tier,
                CASE WHEN COALESCE(p.location, '') = 'underground' THEN -1 ELSE 1 END
            ) AS max_tier,
            GREATEST(inc.max_voltage, p.max_voltage) AS max_voltage,
            (p.is_dc OR COALESCE(inc.is_dc, false)) AS is_dc,
            (p.disused OR COALESCE(inc.disused, false)) AS disused,
            (p.construction OR COALESCE(inc.construction, false)) AS construction,
            false AS riser_only
        FROM power_point p
        LEFT JOIN LATERAL (
            SELECT
                array_agg(DISTINCT l.osm_id) AS way_ids,
                bool_or(l.line_subtype = 'busbar') AS on_busbar,
                MIN(power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer)) AS min_tier,
                MAX(power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer)) AS max_tier,
                MAX(l.max_voltage) AS max_voltage,
                bool_or(l.is_dc) AS is_dc,
                bool_and(l.disused) AS disused,
                bool_and(l.construction) AS construction
            FROM power_line l
            WHERE l.geom && ST_Expand(p.geom, 0.01)
              AND l.kind <> 'portal'
              AND ST_DWithin(ST_Points(l.geom), p.geom, 0.01)
        ) inc ON true
        WHERE p.geom && expanded
          AND p.kind IN ('connection', 'tap')
          AND NOT p.normally_open
          AND lower(trim(COALESCE(p.jumper, ''))) <> 'no'
          AND COALESCE(p.line_management, '') <> 'cross'
          AND NOT EXISTS (
              SELECT 1
              FROM power_point eq
              WHERE eq.geom && ST_Expand(p.geom, 0.6)
                AND ST_DWithin(eq.geom, p.geom, 0.6)
                AND eq.kind IN (
                    'tower', 'pole', 'portal', 'switch', 'transformer',
                    'compensator', 'converter'
                )
          )
    ),
    junctions AS (
        SELECT * FROM topo_junctions
        UNION ALL
        SELECT * FROM explicit_connections
    ),
    way_meta AS MATERIALIZED (
        SELECT
            w.osm_id,
            sp.geom AS split_geom,
            COALESCE(sp.grid_id, g.grid_id) AS grid_id,
            COALESCE(sp.circuit_ids, cs.circuit_ids) AS circuit_ids
        FROM (SELECT DISTINCT unnest(way_ids) AS osm_id FROM junctions) w
        LEFT JOIN power_grid_line_split sp
            ON sp.osm_id = w.osm_id
        LEFT JOIN power_grid_membership g
            ON g.osm_type = 'W' AND g.osm_id = w.osm_id AND sp.osm_id IS NULL
        LEFT JOIN power_circuit_summary cs
            ON cs.member_kind = 'L' AND cs.osm_type = 'W' AND cs.osm_id = w.osm_id AND sp.osm_id IS NULL
    )
    SELECT ST_AsMVT(q, 'power-junction', 8192, 'geom') INTO mvt
    FROM (
        SELECT
            j.on_busbar,
            j.min_tier,
            j.max_tier,
            j.riser_only,
            j.construction,
            j.disused,
            j.max_voltage,
            j.is_dc,
            MIN(wm.grid_id) AS grid_id,
            CASE
                WHEN COUNT(DISTINCT wm.grid_id) > 1
                THEN ';' || string_agg(DISTINCT wm.grid_id, ';' ORDER BY wm.grid_id) || ';'
            END AS grid_ids,
            string_agg(DISTINCT wm.circuit_ids, '') AS circuit_ids,
            ST_AsMVTGeom(j.gpt, bounds, 8192, 256, true) AS geom
        FROM junctions j
        LEFT JOIN LATERAL unnest(j.way_ids) AS wid ON true
        LEFT JOIN way_meta wm
            ON wm.osm_id = wid
           AND (wm.split_geom IS NULL OR ST_DWithin(wm.split_geom, j.gpt, 0.1))
        GROUP BY j.gpt, j.on_busbar, j.min_tier, j.max_tier, j.riser_only, j.construction, j.disused, j.max_voltage, j.is_dc
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Layer 6: power-seam (z0-z14 persisted weighted min-cut seam corridors for
-- colliding synchronous grid seeds; empty / 0 bytes when no seeds collide)
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_tile_seams(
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
    IF z < 0 OR z > 14 THEN
        RETURN NULL;
    END IF;

    SELECT ST_AsMVT(q, 'power-seam', 8192, 'geom') INTO mvt
    FROM (
        SELECT
            s.seed_a,
            s.seed_b,
            s.corridor_idx,
            s.hop_idx,
            s.element_kind,
            s.circuit_id,
            s.osm_type,
            s.osm_id,
            s.reason,
            s.label,
            CASE
                WHEN s.bbox IS NOT NULL AND cardinality(s.bbox) = 4
                THEN jsonb_build_array(
                    round(s.bbox[1]::numeric, 5),
                    round(s.bbox[2]::numeric, 5),
                    round(s.bbox[3]::numeric, 5),
                    round(s.bbox[4]::numeric, 5)
                )::text
            END AS bbox,
            ST_AsMVTGeom(
                CASE WHEN z < 11 THEN ST_PointOnSurface(s.geom) ELSE s.geom END,
                bounds, 8192, 64, true
            ) AS geom
        FROM power_grid_seams s
        WHERE s.geom && bounds
        ORDER BY s.seed_a, s.seed_b, s.corridor_idx, s.hop_idx
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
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
    mvt_unit := power_mvt_unit(z);

    RETURN COALESCE(power_tile_lines(z, bounds, mvt_unit), ''::bytea)
        || COALESCE(power_tile_points(z, bounds), ''::bytea)
        || COALESCE(power_tile_polygons(z, bounds), ''::bytea)
        || COALESCE(power_tile_junctions(z, bounds), ''::bytea)
        || COALESCE(power_tile_seams(z, bounds), ''::bytea);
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
    {"id": "power-polygon-outline", "minzoom": 11, "maxzoom": 14, "fields": {}},
    {"id": "power-junction", "minzoom": 14, "maxzoom": 14, "fields": {}},
    {"id": "power-seam", "minzoom": 0, "maxzoom": 14, "fields": {}}
  ]
}$tj$;
