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
                NULLIF(is_dc, false) AS is_dc,
                NULLIF(construction, false) AS construction,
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
            l.osm_id, l.kind, l.line_subtype, l.location,
            NULLIF(l.layer, 0) AS layer,
            power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer) AS z_tier,
            NULLIF(l.construction, false) AS construction,
            NULLIF(l.disused, false) AS disused,
            NULLIF(l.normally_open, false) AS normally_open,
            l.max_voltage,
            l.voltages[2] AS voltage2,
            l.voltages[3] AS voltage3,
            l.voltages[4] AS voltage4,
            l.frequency,
            NULLIF(l.is_dc, false) AS is_dc,
            l.cables, l.circuits,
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
                p.location,
                NULLIF(p.construction, false) AS construction,
                NULLIF(p.disused, false) AS disused,
                p.max_voltage,
                p.voltages[2] AS voltage2,
                p.voltages[3] AS voltage3,
                p.voltages[4] AS voltage4,
                p.frequency,
                NULLIF(p.is_dc, false) AS is_dc,
                CASE
                    WHEN p.kind = 'substation'
                    THEN NULLIF(power_substation_is_hvdc(p.substation, p.frequency, p.is_dc), false)
                END AS is_hvdc,
                p.fuel, p.capacity,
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
        SELECT
            p.osm_type, p.osm_id, p.kind, p.substation, p.compensator,
            p.switch, p.transformer, p.rating,
            ctx.angle, ctx.min_tier, ctx.max_tier,
            ctx.line_max_voltage,
            NULLIF(ctx.line_is_dc, false) AS line_is_dc,
            CASE
                WHEN z >= 14
                 AND p.kind IN ('pole', 'tower', 'portal')
                 AND NOT p.normally_open
                 AND lower(trim(COALESCE(p.jumper, ''))) <> 'no'
                 AND COALESCE(p.line_management, '') <> 'cross'
                 AND EXISTS (
                     SELECT 1
                     FROM power_line_history l_ug
                     JOIN power_line_history l_oh
                       ON l_oh.geom && ST_Expand(p.geom, 0.01)
                      AND l_oh.kind <> 'portal'
                      AND l_oh.vf < p.vt
                      AND l_oh.vt > p.vf
                      AND l_oh.vf < l_ug.vt
                      AND l_oh.vt > l_ug.vf
                      AND power_line_z_tier(l_oh.kind, l_oh.line_subtype, l_oh.location, l_oh.layer) >= 1
                      AND ST_DWithin(ST_Points(l_oh.geom), p.geom, 0.01)
                     WHERE l_ug.geom && ST_Expand(p.geom, 0.01)
                       AND l_ug.kind <> 'portal'
                       AND l_ug.vf < p.vt
                       AND l_ug.vt > p.vf
                       AND power_line_z_tier(l_ug.kind, l_ug.line_subtype, l_ug.location, l_ug.layer) <= 0
                       AND ST_DWithin(ST_Points(l_ug.geom), p.geom, 0.01)
                 )
                THEN true
            END AS has_riser,
            p.location,
            NULLIF(p.construction, false) AS construction,
            NULLIF(p.disused, false) AS disused,
            NULLIF(p.normally_open, false) AS normally_open,
            p.jumper, p.line_management,
            p.max_voltage,
            p.voltages[2] AS voltage2,
            p.voltages[3] AS voltage3,
            p.voltages[4] AS voltage4,
            p.frequency,
            NULLIF(p.is_dc, false) AS is_dc,
            CASE
                WHEN p.kind = 'substation'
                THEN NULLIF(power_substation_is_hvdc(p.substation, p.frequency, p.is_dc), false)
            END AS is_hvdc,
            p.fuel, p.capacity,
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
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
END;
$$;

-- ---------------------------------------------------------------------------
-- Portal endpoints: z14 gantry leg/post markers extracted from portal ways
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_history_tile_portals(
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
    IF z < 14 THEN
        RETURN NULL;
    END IF;

    SELECT ST_AsMVT(q, 'power-portal', 8192, 'geom') INTO mvt
    FROM (
        SELECT
            l.location,
            NULLIF(l.construction, false) AS construction,
            NULLIF(l.disused, false) AS disused,
            l.vf,
            l.vt,
            ST_AsMVTGeom(ep.geom, bounds, 8192, 256, true) AS geom
        FROM power_line_history l
        CROSS JOIN LATERAL (
            VALUES (ST_StartPoint(l.geom)), (ST_EndPoint(l.geom))
        ) AS ep(geom)
        WHERE l.kind = 'portal'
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
            -- Match the partial area_join_idx predicate even for empty tiles.
            ON p.osm_type IN ('W', 'R')
           AND p.kind IN ('substation', 'plant', 'generator', 'switchgear')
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
                    (poly).fuel,
                    NULLIF((poly).construction, false) AS construction,
                    NULLIF((poly).disused, false) AS disused,
                    (p).max_voltage,
                    (p).voltages[2] AS voltage2,
                    (p).voltages[3] AS voltage3,
                    (p).voltages[4] AS voltage4,
                    (p).frequency,
                    NULLIF(COALESCE((p).is_dc, false), false) AS is_dc,
                    CASE
                        WHEN (poly).kind = 'substation'
                        THEN NULLIF(power_substation_is_hvdc((poly).substation, (p).frequency, (p).is_dc), false)
                    END AS is_hvdc,
                    (p).capacity,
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
                    (poly).kind AS kind,
                    (p).max_voltage AS max_voltage,
                    NULLIF(COALESCE((p).is_dc, false), false) AS is_dc,
                    CASE
                        WHEN (poly).kind = 'substation'
                        THEN NULLIF(power_substation_is_hvdc((poly).substation, (p).frequency, (p).is_dc), false)
                    END AS is_hvdc,
                    NULLIF((poly).disused, false) AS disused,
                    NULLIF((poly).construction, false) AS construction,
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
-- Layer 5: power-junction (z14 temporally-exact electrical connection dots)
-- Decomposes incident lines, nearby points (0.6 m), and containing substations
-- into elementary [vf, vt) spans per snapped vertex, then coalesces identical
-- adjacent spans so historical scrubbing shows exact junction/riser epochs.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION power_history_tile_junctions(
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

    WITH line_pts AS MATERIALIZED (
        SELECT
            ST_SnapToGrid((dp).geom, 0.01) AS gpt,
            l.osm_id,
            l.vf,
            l.vt,
            CASE
                WHEN l.kind IN ('line', 'minor_line') AND COALESCE(l.location, '') <> 'underground'
                THEN CASE WHEN (dp).path[1] IN (1, ST_NPoints(l.geom)) THEN 1 ELSE 2 END
                ELSE 0
            END AS deg_inc,
            (l.kind IN ('line', 'minor_line') AND COALESCE(l.location, '') <> 'underground') AS is_non_ug,
            (l.line_subtype = 'busbar') AS on_busbar,
            (l.line_subtype IN ('busbar', 'bay')) AS has_sub_line,
            power_line_z_tier(l.kind, l.line_subtype, l.location, l.layer) AS z_tier,
            l.max_voltage,
            l.is_dc,
            l.disused
        FROM power_line_history l
        CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
        WHERE l.geom && expanded
          AND l.kind <> 'portal'
          AND (dp).geom && expanded
    ),
    explicit_pts AS MATERIALIZED (
        SELECT
            ST_SnapToGrid(p.geom, 0.01) AS gpt,
            p.vf,
            p.vt,
            CASE WHEN COALESCE(p.location, '') = 'underground' THEN -1 ELSE 1 END AS fallback_tier,
            p.max_voltage,
            p.is_dc,
            p.disused
        FROM power_point_history p
        WHERE p.geom && expanded
          AND p.kind IN ('connection', 'tap')
          AND NOT p.normally_open
          AND lower(trim(COALESCE(p.jumper, ''))) <> 'no'
          AND COALESCE(p.line_management, '') <> 'cross'
    ),
    cand_gpts AS MATERIALIZED (
        SELECT gpt, MIN(vf) AS min_vf, MAX(vt) AS max_vt
        FROM (
            SELECT gpt, MIN(vf) AS vf, MAX(vt) AS vt
            FROM line_pts
            GROUP BY gpt
            HAVING COUNT(DISTINCT osm_id) >= 2
            UNION ALL
            SELECT gpt, vf, vt FROM explicit_pts
        ) c
        GROUP BY gpt
    ),
    nearby_pts AS MATERIALIZED (
        SELECT
            g.gpt,
            p.vf,
            p.vt,
            (
                p.normally_open
                OR lower(trim(COALESCE(p.jumper, ''))) = 'no'
                OR p.line_management = 'cross'
            ) AS is_blocker,
            (p.kind IN ('connection', 'tap')) AS is_explicit_conn,
            (p.kind IN ('transformer', 'compensator')) AS is_tx,
            (p.kind IN (
                'tower', 'pole', 'portal', 'switch', 'transformer', 'compensator', 'converter'
            )) AS is_support_or_eq
        FROM cand_gpts g
        JOIN power_point_history p
          ON p.geom && ST_Expand(g.gpt, 0.6)
         AND ST_DWithin(p.geom, g.gpt, 0.6)
         AND p.vf < g.max_vt
         AND p.vt > g.min_vf
    ),
    sub_spans AS MATERIALIZED (
        SELECT g.gpt, s.vf, s.vt
        FROM cand_gpts g
        JOIN power_polygon_history s
          ON s.kind IN ('substation', 'switchgear')
         AND s.geom && g.gpt
         AND ST_Intersects(s.geom, g.gpt)
         AND s.vf < g.max_vt
         AND s.vt > g.min_vf
    ),
    breaks AS (
        SELECT lp.gpt, unnest(ARRAY[lp.vf, lp.vt]) AS ts
        FROM line_pts lp
        JOIN cand_gpts g ON g.gpt = lp.gpt
        UNION
        SELECT gpt, unnest(ARRAY[vf, vt]) AS ts FROM explicit_pts
        UNION
        SELECT gpt, unnest(ARRAY[vf, vt]) AS ts FROM nearby_pts
        UNION
        SELECT gpt, unnest(ARRAY[vf, vt]) AS ts FROM sub_spans
    ),
    spans AS (
        SELECT gpt, ts AS vf, LEAD(ts) OVER (PARTITION BY gpt ORDER BY ts) AS vt
        FROM breaks
    ),
    classified AS (
        SELECT
            sp.gpt,
            sp.vf,
            sp.vt,
            COALESCE(ep.has_ep, false) AS is_explicit,
            COALESCE(ln.on_busbar, false) AS on_busbar,
            COALESCE(ln.min_tier, ep.fallback_tier) AS min_tier,
            COALESCE(ln.max_tier, ep.fallback_tier) AS max_tier,
            GREATEST(ln.max_voltage, ep.max_voltage) AS max_voltage,
            (COALESCE(ln.is_dc, false) OR COALESCE(ep.is_dc, false)) AS is_dc,
            (COALESCE(ln.disused, false) OR COALESCE(ep.disused, false)) AS disused,
            (
                NOT COALESCE(ep.has_ep, false)
                AND NOT COALESCE(pf.has_blocker, false)
                AND NOT COALESCE(pf.has_explicit_conn, false)
                AND COALESCE(ln.way_count, 0) >= 2
                AND NOT COALESCE(pf.has_support_or_eq, false)
                AND ln.deg_inc >= 3
                AND ln.non_ug_ways >= 2
                AND (
                    ln.has_sub_line
                    OR EXISTS (
                        SELECT 1
                        FROM sub_spans s
                        WHERE s.gpt = sp.gpt
                          AND s.vf < sp.vt
                          AND s.vt > sp.vf
                    )
                )
            ) AS is_dot,
            (
                NOT COALESCE(ep.has_ep, false)
                AND NOT COALESCE(pf.has_blocker, false)
                AND NOT COALESCE(pf.has_explicit_conn, false)
                AND COALESCE(ln.way_count, 0) >= 2
                AND NOT COALESCE(pf.has_tx, false)
                AND ln.min_tier <= 0
                AND ln.max_tier >= 1
            ) AS is_riser,
            COALESCE(pf.has_support_or_eq, false) AS has_support_or_eq
        FROM spans sp
        LEFT JOIN LATERAL (
            SELECT
                true AS has_ep,
                MIN(e.fallback_tier) AS fallback_tier,
                MAX(e.max_voltage) AS max_voltage,
                bool_or(e.is_dc) AS is_dc,
                bool_or(e.disused) AS disused
            FROM explicit_pts e
            WHERE e.gpt = sp.gpt AND e.vf < sp.vt AND e.vt > sp.vf
            HAVING COUNT(*) > 0
        ) ep ON true
        LEFT JOIN LATERAL (
            SELECT
                COUNT(DISTINCT r.osm_id) AS way_count,
                COUNT(DISTINCT r.osm_id) FILTER (WHERE r.is_non_ug) AS non_ug_ways,
                SUM(r.deg_inc) AS deg_inc,
                bool_or(r.on_busbar) AS on_busbar,
                bool_or(r.has_sub_line) AS has_sub_line,
                MIN(r.z_tier) AS min_tier,
                MAX(r.z_tier) AS max_tier,
                MAX(r.max_voltage) AS max_voltage,
                bool_or(r.is_dc) AS is_dc,
                bool_and(r.disused) AS disused
            FROM line_pts r
            WHERE r.gpt = sp.gpt AND r.vf < sp.vt AND r.vt > sp.vf
            HAVING COUNT(*) > 0
        ) ln ON true
        LEFT JOIN LATERAL (
            SELECT
                bool_or(np.is_blocker) AS has_blocker,
                bool_or(np.is_explicit_conn) AS has_explicit_conn,
                bool_or(np.is_tx) AS has_tx,
                bool_or(np.is_support_or_eq) AS has_support_or_eq
            FROM nearby_pts np
            WHERE np.gpt = sp.gpt AND np.vf < sp.vt AND np.vt > sp.vf
        ) pf ON true
        WHERE sp.vt IS NOT NULL AND sp.vf < sp.vt
    ),
    unmerged AS (
        SELECT
            gpt, vf, vt, on_busbar, min_tier, max_tier, max_voltage, is_dc, disused,
            CASE WHEN is_explicit THEN false ELSE NOT is_dot END AS riser_only
        FROM classified
        WHERE (is_explicit AND NOT has_support_or_eq) OR is_dot OR is_riser
    ),
    flagged AS (
        SELECT
            u.*,
            CASE
                WHEN LAG(u.vt) OVER (
                    PARTITION BY u.gpt, u.on_busbar, u.min_tier, u.max_tier, u.riser_only, u.disused, u.max_voltage, u.is_dc
                    ORDER BY u.vf, u.vt
                ) = u.vf THEN 0
                ELSE 1
            END AS is_new_grp
        FROM unmerged u
    ),
    grouped AS (
        SELECT
            f.*,
            SUM(f.is_new_grp) OVER (
                PARTITION BY f.gpt, f.on_busbar, f.min_tier, f.max_tier, f.riser_only, f.disused, f.max_voltage, f.is_dc
                ORDER BY f.vf, f.vt
            ) AS grp
        FROM flagged f
    )
    SELECT ST_AsMVT(q, 'power-junction', 8192, 'geom') INTO mvt
    FROM (
        SELECT
            NULLIF(g.on_busbar, false) AS on_busbar,
            g.min_tier,
            g.max_tier,
            NULLIF(g.riser_only, false) AS riser_only,
            NULLIF(g.disused, false) AS disused,
            g.max_voltage,
            NULLIF(g.is_dc, false) AS is_dc,
            MIN(g.vf) AS vf,
            MAX(g.vt) AS vt,
            ST_AsMVTGeom(g.gpt, bounds, 8192, 256, true) AS geom
        FROM grouped g
        GROUP BY g.gpt, g.on_busbar, g.min_tier, g.max_tier, g.riser_only, g.disused, g.max_voltage, g.is_dc, g.grp
    ) q
    WHERE q.geom IS NOT NULL;

    RETURN mvt;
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
        || COALESCE(power_history_tile_portals(z, bounds), ''::bytea)
        || COALESCE(power_history_tile_polygons(z, bounds), ''::bytea)
        || COALESCE(power_history_tile_junctions(z, bounds), ''::bytea);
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
    {"id": "power-portal", "minzoom": 14, "maxzoom": 14, "fields": {}},
    {"id": "power-polygon", "minzoom": 11, "maxzoom": 14, "fields": {}},
    {"id": "power-polygon-outline", "minzoom": 11, "maxzoom": 14, "fields": {}},
    {"id": "power-junction", "minzoom": 14, "maxzoom": 14, "fields": {}}
  ]
}$tj$;
