use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, Row};

use super::circuits::{
    BarrierKind, LineInput, MappedCircuitInput, MappedRelationKind, NonBridgingReason,
    SubstationBoundarySpan, SubstationDetail, SubstationInput, SubstationRole,
};
use super::seeds::{CORE_MIN_VOLTAGE, LineFreq, classify_frequency};

/// Controls whether `fetch_circuit_graph_scoped` reads the entire planet or
/// only the pre-materialized Stage 1 delta scope (`tmp_delta_scope_ways`,
/// `tmp_delta_scope_subs`, `tmp_delta_scope_mapped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchScope {
    Full,
    Delta,
}

pub(crate) struct CircuitGraphData {
    pub lines: Vec<LineInput>,
    pub blocked_nodes: HashMap<i64, BarrierKind>,
    pub crossing_nodes: HashSet<i64>,
    pub substations: Vec<SubstationInput>,
    pub mapped_circuits: Vec<MappedCircuitInput>,
}

pub(crate) async fn fetch_circuit_graph(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<CircuitGraphData> {
    fetch_circuit_graph_scoped(conn, FetchScope::Full).await
}

pub(crate) async fn fetch_circuit_graph_scoped(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
) -> Result<CircuitGraphData> {
    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking planet_osm_ways")?;

    materialize_barriers_and_converters(conn, scope, has_slim_ways).await?;
    let (blocked_nodes, crossing_nodes) =
        fetch_barrier_and_crossing_nodes(conn, has_slim_ways).await?;
    let (substations, fine_types, fine_ids, coarse_types, coarse_ids) =
        fetch_substations(conn, scope).await?;

    // Materialize `tmp_fine_subs` for tagging internal busbar/bay ways and
    // substation-contained ties (including across multipolygon yards / holes)
    // with `in_substation`.
    sqlx::query(
        "CREATE TEMP TABLE tmp_fine_subs AS
         SELECT
             p.osm_type,
             p.osm_id,
             p.geom,
             ST_Buffer(ST_ConvexHull(p.geom), 30) AS hull_geom,
             ST_Area(p.geom) AS area
         FROM unnest($1::text[], $2::bigint[]) AS f(osm_type, osm_id)
         JOIN power_polygon p
           ON p.osm_type = f.osm_type::char(1) AND p.osm_id = f.osm_id",
    )
    .bind(&fine_types)
    .bind(&fine_ids)
    .execute(&mut **conn)
    .await
    .context("materializing tmp_fine_subs")?;
    sqlx::raw_sql(
        "CREATE INDEX ON tmp_fine_subs USING gist (geom);
         ANALYZE tmp_fine_subs;",
    )
    .execute(&mut **conn)
    .await
    .context("indexing tmp_fine_subs")?;

    // Materialize `tmp_coarse_subs` so unmapped internal ways completely covered
    // by a coarse standard substation are absorbed into its coarse bus instead of
    // leaking out as external synthetic circuits / spurious crossings.
    sqlx::query(
        "CREATE TEMP TABLE tmp_coarse_subs AS
         SELECT
             p.osm_type,
             p.osm_id,
             p.geom,
             ST_Area(p.geom) AS area
         FROM unnest($1::text[], $2::bigint[]) AS c(osm_type, osm_id)
         JOIN power_polygon p
           ON p.osm_type = c.osm_type::char(1) AND p.osm_id = c.osm_id",
    )
    .bind(&coarse_types)
    .bind(&coarse_ids)
    .execute(&mut **conn)
    .await
    .context("materializing tmp_coarse_subs")?;
    sqlx::raw_sql(
        "CREATE INDEX ON tmp_coarse_subs USING gist (geom);
         ANALYZE tmp_coarse_subs;",
    )
    .execute(&mut **conn)
    .await
    .context("indexing tmp_coarse_subs")?;

    let lines = fetch_lines(conn, scope, has_slim_ways).await?;
    let mapped_circuits = fetch_mapped_circuits(conn, scope).await?;

    Ok(CircuitGraphData {
        lines,
        blocked_nodes,
        crossing_nodes,
        substations,
        mapped_circuits,
    })
}

async fn materialize_barriers_and_converters(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_slim_ways: bool,
) -> Result<()> {
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_barrier_nodes,
                              tmp_conv_polys, tmp_inferred_conv_subs, tmp_fine_subs, tmp_coarse_subs;",
    )
    .execute(&mut **conn)
    .await?;

    let barrier_sql = match scope {
        FetchScope::Full => {
            "CREATE TEMP TABLE tmp_barrier_pts AS
             SELECT
                 osm_type,
                 osm_id,
                 kind,
                 CASE
                     WHEN kind = 'converter' THEN 'converter'
                     WHEN osm_type = 'N' AND normally_open AND kind = 'switch' THEN 'switch'
                     WHEN osm_type = 'N' AND lower(trim(COALESCE(jumper, ''))) = 'no' THEN 'jumper_no'
                     ELSE NULL
                 END AS barrier_kind,
                 (
                     kind = 'converter'
                     OR (osm_type = 'N' AND ((normally_open AND kind = 'switch') OR lower(trim(COALESCE(jumper, ''))) = 'no'))
                 ) AS is_barrier,
                 (
                     osm_type = 'N'
                     AND line_management IS NOT NULL
                     AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
                 ) AS is_crossing,
                 geom
             FROM power_point
             WHERE kind = 'converter'
                OR (osm_type = 'N' AND ((normally_open AND kind = 'switch') OR lower(trim(COALESCE(jumper, ''))) = 'no'))
                OR (
                    osm_type = 'N'
                    AND line_management IS NOT NULL
                    AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
                );
             CREATE INDEX ON tmp_barrier_pts USING gist (geom);
             ANALYZE tmp_barrier_pts;"
        }
        FetchScope::Delta => {
            "CREATE TEMP TABLE tmp_barrier_pts AS
             WITH scope_geoms AS (
                 SELECT l.geom FROM power_line l JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id
                 UNION ALL
                 SELECT p.geom FROM power_polygon p
                 JOIN tmp_delta_scope_subs ss ON ss.osm_type = p.osm_type AND ss.osm_id = p.osm_id
             )
             SELECT DISTINCT ON (p.osm_type, p.osm_id)
                 p.osm_type,
                 p.osm_id,
                 p.kind,
                 CASE
                     WHEN p.kind = 'converter' THEN 'converter'
                     WHEN p.osm_type = 'N' AND p.normally_open AND p.kind = 'switch' THEN 'switch'
                     WHEN p.osm_type = 'N' AND lower(trim(COALESCE(p.jumper, ''))) = 'no' THEN 'jumper_no'
                     ELSE NULL
                 END AS barrier_kind,
                 (
                     p.kind = 'converter'
                     OR (p.osm_type = 'N' AND ((p.normally_open AND p.kind = 'switch') OR lower(trim(COALESCE(p.jumper, ''))) = 'no'))
                 ) AS is_barrier,
                 (
                     p.osm_type = 'N'
                     AND p.line_management IS NOT NULL
                     AND 'cross' = ANY(string_to_array(lower(replace(p.line_management, ' ', '')), ';'))
                 ) AS is_crossing,
                 p.geom
             FROM scope_geoms sg
             JOIN power_point p ON ST_DWithin(sg.geom, p.geom, 50)
             WHERE p.kind = 'converter'
                OR (p.osm_type = 'N' AND ((p.normally_open AND p.kind = 'switch') OR lower(trim(COALESCE(p.jumper, ''))) = 'no'))
                OR (
                    p.osm_type = 'N'
                    AND p.line_management IS NOT NULL
                    AND 'cross' = ANY(string_to_array(lower(replace(p.line_management, ' ', '')), ';'))
                );
             CREATE INDEX ON tmp_barrier_pts USING gist (geom);"
        }
    };
    sqlx::raw_sql(barrier_sql)
        .execute(&mut **conn)
        .await
        .context("materializing tmp_barrier_pts")?;

    let sub_scope_join = match scope {
        FetchScope::Full => "",
        FetchScope::Delta => {
            "JOIN tmp_delta_scope_subs ss ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id"
        }
    };

    if has_slim_ways {
        let sql = format!(
            "CREATE TEMP TABLE tmp_conv_barrier_nodes AS
             SELECT c.osm_id AS nid, c.geom
             FROM tmp_barrier_pts c
             WHERE c.kind = 'converter' AND c.osm_type = 'N'
             UNION
             SELECT unnest(w.nodes) AS nid, c.geom
             FROM tmp_barrier_pts c
             JOIN planet_osm_ways w ON w.id = c.osm_id
             WHERE c.kind = 'converter' AND c.osm_type = 'W';
             CREATE INDEX ON tmp_conv_barrier_nodes USING gist (geom);

             CREATE TEMP TABLE tmp_conv_polys AS
             WITH raw_conv AS (
                 SELECT poly.osm_type, poly.osm_id, poly.geom
                 FROM power_polygon poly
                 {sub_scope_join}
                 WHERE poly.kind = 'substation'
                   AND power_substation_has_any(poly.substation, ARRAY['converter'])
                 UNION
                 SELECT poly.osm_type, poly.osm_id, poly.geom
                 FROM tmp_barrier_pts c
                 JOIN power_polygon poly
                   ON poly.kind = 'substation' AND ST_DWithin(poly.geom, c.geom, 30)
                 {sub_scope_join}
                 WHERE c.kind = 'converter'
             )
             SELECT cp.osm_type, cp.osm_id, cp.geom
             FROM raw_conv cp
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM tmp_conv_barrier_nodes cn
                 JOIN power_line l
                   ON ST_Intersects(cp.geom, l.geom) AND NOT l.disused AND NOT l.construction
                 JOIN planet_osm_ways w ON w.id = l.osm_id
                 WHERE ST_Intersects(cp.geom, cn.geom) AND cn.nid = ANY(w.nodes)
             );
             CREATE INDEX ON tmp_conv_polys USING gist (geom);
             CREATE INDEX ON tmp_conv_polys (osm_type, osm_id);"
        );
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut **conn)
            .await
            .context("materializing opaque converter polygon temp tables")?;
    } else {
        let sql = format!(
            "CREATE TEMP TABLE tmp_conv_polys AS
             SELECT poly.osm_type, poly.osm_id, poly.geom
             FROM power_polygon poly
             {sub_scope_join}
             WHERE poly.kind = 'substation'
               AND power_substation_has_any(poly.substation, ARRAY['converter'])
             UNION
             SELECT poly.osm_type, poly.osm_id, poly.geom
             FROM tmp_barrier_pts c
             JOIN power_polygon poly
               ON poly.kind = 'substation' AND ST_DWithin(poly.geom, c.geom, 30)
             {sub_scope_join}
             WHERE c.kind = 'converter';
             CREATE INDEX ON tmp_conv_polys USING gist (geom);
             CREATE INDEX ON tmp_conv_polys (osm_type, osm_id);"
        );
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut **conn)
            .await
            .context("materializing converter polygon temp table")?;
    }

    // Infer untagged converter substations only when an active regular substation
    // mixes both bulk DC and bulk AC endpoints (within 30 m) and has no mapped
    // internal AC busbar/bay wiring (so finely wired AC yards adjacent to a DC
    // cable are never clobbered into coarse converter mode).
    let inferred_conv_sql = match scope {
        FetchScope::Full => {
            "CREATE TEMP TABLE tmp_inferred_conv_subs AS
             WITH dc_endpoints AS MATERIALIZED (
                 SELECT ST_StartPoint(geom) AS pt FROM power_line WHERE is_dc AND NOT disused AND NOT construction
                 UNION ALL
                 SELECT ST_EndPoint(geom) AS pt FROM power_line WHERE is_dc AND NOT disused AND NOT construction
             ),
             dc_candidates AS (
                 SELECT DISTINCT poly.osm_type, poly.osm_id, poly.geom
                 FROM dc_endpoints dc
                 JOIN power_polygon poly
                   ON poly.kind = 'substation'
                  AND NOT poly.disused AND NOT poly.construction
                  AND NOT power_substation_has_any(poly.substation, ARRAY['transition', 'traction', 'converter'])
                  AND ST_DWithin(poly.geom, dc.pt, 30)
                 WHERE NOT EXISTS (
                     SELECT 1 FROM tmp_conv_polys cp
                     WHERE cp.osm_type = poly.osm_type AND cp.osm_id = poly.osm_id
                 )
             )
             SELECT c.osm_type, c.osm_id
             FROM dc_candidates c
             WHERE EXISTS (
                 SELECT 1 FROM power_line ac
                 WHERE ac.kind IN ('line', 'cable')
                   AND NOT ac.is_dc AND NOT ac.disused AND NOT ac.construction
                   AND ac.max_voltage >= $1
                   AND ST_DWithin(c.geom, ac.geom, 30)
                   AND (ST_DWithin(c.geom, ST_StartPoint(ac.geom), 30) OR ST_DWithin(c.geom, ST_EndPoint(ac.geom), 30))
             )
               AND NOT EXISTS (
                 SELECT 1 FROM power_line b
                 WHERE b.kind IN ('line', 'cable')
                   AND NOT b.is_dc AND NOT b.disused AND NOT b.construction
                   AND COALESCE(b.line_subtype, '') IN ('busbar', 'bay')
                   AND ST_Intersects(c.geom, b.geom)
             )"
        }
        FetchScope::Delta => {
            "CREATE TEMP TABLE tmp_inferred_conv_subs AS
             SELECT DISTINCT poly.osm_type, poly.osm_id
             FROM power_polygon poly
             JOIN tmp_delta_scope_subs ss ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id
             JOIN power_line dc
               ON dc.is_dc AND NOT dc.disused AND NOT dc.construction
              AND ST_DWithin(poly.geom, dc.geom, 30)
              AND (ST_DWithin(poly.geom, ST_StartPoint(dc.geom), 30) OR ST_DWithin(poly.geom, ST_EndPoint(dc.geom), 30))
             WHERE poly.kind = 'substation'
               AND NOT poly.disused AND NOT poly.construction
               AND NOT power_substation_has_any(poly.substation, ARRAY['transition', 'traction', 'converter'])
               AND NOT EXISTS (
                   SELECT 1 FROM tmp_conv_polys cp
                   WHERE cp.osm_type = poly.osm_type AND cp.osm_id = poly.osm_id
               )
               AND EXISTS (
                   SELECT 1 FROM power_line ac
                   WHERE ac.kind IN ('line', 'cable')
                     AND NOT ac.is_dc AND NOT ac.disused AND NOT ac.construction
                     AND ac.max_voltage >= $1
                     AND ST_DWithin(poly.geom, ac.geom, 30)
                     AND (ST_DWithin(poly.geom, ST_StartPoint(ac.geom), 30) OR ST_DWithin(poly.geom, ST_EndPoint(ac.geom), 30))
               )
               AND NOT EXISTS (
                   SELECT 1 FROM power_line b
                   WHERE b.kind IN ('line', 'cable')
                     AND NOT b.is_dc AND NOT b.disused AND NOT b.construction
                     AND COALESCE(b.line_subtype, '') IN ('busbar', 'bay')
                     AND ST_Intersects(poly.geom, b.geom)
               )"
        }
    };
    sqlx::query(inferred_conv_sql)
        .bind(CORE_MIN_VOLTAGE)
        .execute(&mut **conn)
        .await
        .context("materializing tmp_inferred_conv_subs")?;
    sqlx::raw_sql("CREATE INDEX ON tmp_inferred_conv_subs (osm_type, osm_id);")
        .execute(&mut **conn)
        .await
        .context("indexing tmp_inferred_conv_subs")?;

    Ok(())
}

async fn fetch_barrier_and_crossing_nodes(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    has_slim_ways: bool,
) -> Result<(HashMap<i64, BarrierKind>, HashSet<i64>)> {
    let mut blocked_nodes: HashMap<i64, BarrierKind> = HashMap::new();

    let explicit_sql = if has_slim_ways {
        "SELECT osm_id AS nid, barrier_kind FROM tmp_barrier_pts WHERE osm_type = 'N' AND is_barrier
         UNION ALL
         SELECT nid, 'converter'::text AS barrier_kind FROM tmp_conv_barrier_nodes"
    } else {
        "SELECT osm_id AS nid, barrier_kind FROM tmp_barrier_pts WHERE osm_type = 'N' AND is_barrier"
    };
    for r in sqlx::query(explicit_sql)
        .fetch_all(&mut **conn)
        .await
        .context("fetching explicit barrier node IDs")?
    {
        let nid: i64 = r.get("nid");
        let bkind = match r.get::<Option<&str>, _>("barrier_kind") {
            Some("converter") => BarrierKind::Converter,
            Some("jumper_no") => BarrierKind::JumperNo,
            _ => BarrierKind::Switch,
        };
        blocked_nodes.entry(nid).or_insert(bkind);
    }

    let conv_poly_nodes: Vec<i64> = if has_slim_ways {
        sqlx::query_scalar(
            "SELECT pt.osm_id
             FROM tmp_conv_polys cp
             JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
             WHERE pt.osm_type = 'N'
             UNION
             SELECT w.nodes[(dp).path[1]]
             FROM tmp_conv_polys cp
             JOIN power_line l
               ON l.kind IN ('line', 'cable')
              AND NOT l.is_dc AND NOT l.disused AND NOT l.construction
              AND NOT l.normally_open AND lower(trim(COALESCE(l.transmission_system, ''))) <> 'switchable'
              AND l.max_voltage >= $1 AND ST_Intersects(cp.geom, l.geom)
             JOIN planet_osm_ways w ON w.id = l.osm_id
             CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
             WHERE ST_Intersects(cp.geom, (dp).geom) AND w.nodes[(dp).path[1]] IS NOT NULL",
        )
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching opaque converter polygon barrier node IDs")?
    } else {
        sqlx::query_scalar(
            "SELECT pt.osm_id
             FROM tmp_conv_polys cp
             JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
             WHERE pt.osm_type = 'N'",
        )
        .fetch_all(&mut **conn)
        .await
        .context("fetching opaque converter polygon barrier node IDs")?
    };
    for nid in conv_poly_nodes {
        blocked_nodes
            .entry(nid)
            .or_insert(BarrierKind::OpaqueConverterYard);
    }

    let crossing_sql = if has_slim_ways {
        "SELECT osm_id FROM tmp_barrier_pts WHERE is_crossing"
    } else {
        "SELECT ((round(ST_X(geom) / 5.0)::bigint) << 32)
              | (round(ST_Y(geom) / 5.0)::bigint & x'ffffffff'::bigint)
         FROM tmp_barrier_pts
         WHERE is_crossing"
    };
    let crossing_nodes: HashSet<i64> = sqlx::query_scalar(crossing_sql)
        .fetch_all(&mut **conn)
        .await
        .context("fetching line_management=cross node IDs")?
        .into_iter()
        .collect();

    Ok((blocked_nodes, crossing_nodes))
}

async fn fetch_substations(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
) -> Result<(
    Vec<SubstationInput>,
    Vec<String>,
    Vec<i64>,
    Vec<String>,
    Vec<i64>,
)> {
    let way_scope_join = match scope {
        FetchScope::Full => "",
        FetchScope::Delta => "JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id",
    };
    let sub_scope_join = match scope {
        FetchScope::Full => "",
        FetchScope::Delta => {
            "JOIN tmp_delta_scope_subs ss ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id"
        }
    };

    let sql = format!(
        "WITH scoped_lines AS (
             SELECT l.osm_id, l.is_dc, l.geom
             FROM power_line l
             {way_scope_join}
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.disused AND NOT l.construction
               AND l.max_voltage >= $1
         ),
         bulk_endpoints AS (
             SELECT osm_id, is_dc, true AS is_start, ST_StartPoint(geom) AS pt FROM scoped_lines
             UNION ALL
             SELECT osm_id, is_dc, false AS is_start, ST_EndPoint(geom) AS pt FROM scoped_lines
         ),
         sub_base AS (
             SELECT
                 poly.osm_type,
                 poly.osm_id,
                 poly.geom,
                 power_substation_has_any(poly.substation, ARRAY['transition']) AS is_transition,
                 (
                     power_substation_has_any(poly.substation, ARRAY['converter'])
                     OR EXISTS (
                         SELECT 1 FROM tmp_conv_polys cp
                         WHERE cp.osm_type = poly.osm_type AND cp.osm_id = poly.osm_id
                     )
                 ) AS is_explicit_converter,
                 EXISTS (
                     SELECT 1 FROM tmp_inferred_conv_subs ds
                     WHERE ds.osm_type = poly.osm_type AND ds.osm_id = poly.osm_id
                 ) AS is_inferred_converter,
                 EXISTS (
                     SELECT 1 FROM tmp_conv_polys cp
                     WHERE cp.osm_type = poly.osm_type AND cp.osm_id = poly.osm_id
                 ) AS is_opaque_conv
             FROM power_polygon poly
             {sub_scope_join}
             WHERE poly.kind = 'substation'
               AND NOT poly.disused AND NOT poly.construction
               AND NOT power_substation_has_any(poly.substation, ARRAY['traction'])
         ),
         sub_hits AS (
             SELECT
                 poly.osm_type,
                 poly.osm_id,
                 poly.geom,
                 poly.is_transition,
                 poly.is_explicit_converter,
                 poly.is_inferred_converter,
                 poly.is_opaque_conv,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start) AS way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start) AS way_is_start,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_is_start
             FROM sub_base poly
             JOIN bulk_endpoints e
               ON (
                   ((poly.is_explicit_converter OR poly.is_inferred_converter OR poly.is_transition OR e.is_dc) AND ST_DWithin(poly.geom, e.pt, 30))
                   OR (NOT poly.is_explicit_converter AND NOT poly.is_inferred_converter AND NOT poly.is_transition AND NOT e.is_dc AND ST_DWithin(poly.geom, e.pt, 15))
               )
             GROUP BY poly.osm_type, poly.osm_id, poly.geom, poly.is_transition, poly.is_explicit_converter, poly.is_inferred_converter, poly.is_opaque_conv
         ),
         sub_classified AS (
             SELECT
                 s.osm_type::text AS osm_type,
                 s.osm_id,
                 s.geom,
                 s.is_transition,
                 s.is_explicit_converter,
                 s.is_inferred_converter,
                 s.is_opaque_conv,
                 (
                     EXISTS (
                         SELECT 1 FROM power_line b
                         WHERE b.kind IN ('line', 'cable')
                           AND NOT b.is_dc AND NOT b.disused AND NOT b.construction
                           AND ST_Intersects(s.geom, b.geom)
                           AND COALESCE(b.line_subtype, '') IN ('busbar', 'bay')
                     )
                     OR (
                         EXISTS (
                             SELECT 1 FROM power_point ep
                             WHERE ep.kind IN ('switch', 'transformer', 'compensator')
                               AND NOT ep.disused AND NOT ep.construction
                               AND ST_Intersects(s.geom, ep.geom)
                         )
                         AND (
                             SELECT count(*) FROM (
                                 SELECT 1 FROM power_line b
                                 WHERE b.kind IN ('line', 'cable')
                                   AND NOT b.is_dc AND NOT b.disused AND NOT b.construction
                                   AND b.max_voltage >= $1
                                   AND ST_Covers(s.geom, b.geom)
                                 LIMIT 3
                             ) cov
                         ) >= 3
                     )
                 ) AS has_internal_wiring,
                 (
                     EXISTS (
                         SELECT 1 FROM power_line b
                         WHERE b.kind IN ('line', 'cable')
                           AND NOT b.disused AND NOT b.construction
                           AND (b.normally_open OR lower(trim(COALESCE(b.transmission_system, ''))) = 'switchable')
                           AND ST_Intersects(s.geom, b.geom)
                     )
                     OR EXISTS (
                         SELECT 1 FROM tmp_barrier_pts bp
                         WHERE bp.is_barrier
                           AND (
                               ST_Intersects(s.geom, bp.geom)
                               OR (bp.kind = 'converter' AND ST_DWithin(s.geom, bp.geom, 30))
                           )
                     )
                 ) AS has_barriers,
                 s.way_ids,
                 s.way_is_start,
                 s.inner_way_ids,
                 s.inner_way_is_start
             FROM sub_hits s
         )
         SELECT
             sc.osm_type,
             sc.osm_id,
             pt.name,
             pt.max_voltage,
             pt.voltage_pretty,
             ST_Y(ST_Transform(ST_PointOnSurface(sc.geom), 4326)) AS lat,
             ST_X(ST_Transform(ST_PointOnSurface(sc.geom), 4326)) AS lon,
             ST_XMin(ST_Transform(ST_Envelope(sc.geom), 4326)) AS west,
             ST_YMin(ST_Transform(ST_Envelope(sc.geom), 4326)) AS south,
             ST_XMax(ST_Transform(ST_Envelope(sc.geom), 4326)) AS east,
             ST_YMax(ST_Transform(ST_Envelope(sc.geom), 4326)) AS north,
             sc.is_transition,
             sc.is_explicit_converter,
             sc.is_inferred_converter,
             sc.is_opaque_conv,
             sc.has_internal_wiring,
             sc.has_barriers,
             CASE
                 WHEN NOT sc.is_explicit_converter AND NOT sc.is_inferred_converter AND NOT sc.is_transition
                  AND (sc.has_internal_wiring OR sc.has_barriers) AND sc.inner_way_ids IS NOT NULL
                 THEN sc.inner_way_ids
                 ELSE sc.way_ids
             END AS way_ids,
             CASE
                 WHEN NOT sc.is_explicit_converter AND NOT sc.is_inferred_converter AND NOT sc.is_transition
                  AND (sc.has_internal_wiring OR sc.has_barriers) AND sc.inner_way_ids IS NOT NULL
                 THEN sc.inner_way_is_start
                 ELSE sc.way_is_start
             END AS way_is_start
         FROM sub_classified sc
         LEFT JOIN power_point pt
           ON pt.osm_type = sc.osm_type::char(1) AND pt.osm_id = sc.osm_id"
    );

    let sub_rows = sqlx::query(AssertSqlSafe(sql))
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching and classifying substations")?;

    let mut substations = Vec::with_capacity(sub_rows.len());
    let mut fine_types = Vec::new();
    let mut fine_ids = Vec::new();
    let mut coarse_types = Vec::new();
    let mut coarse_ids = Vec::new();

    for r in sub_rows {
        let osm_type_str: String = r.get("osm_type");
        let Some(osm_type) = osm_type_str.chars().next() else {
            continue;
        };
        let osm_id: i64 = r.get("osm_id");
        let is_transition: bool = r.get("is_transition");
        let is_explicit_converter: bool = r.get("is_explicit_converter");
        let is_inferred_converter: bool = r.get("is_inferred_converter");
        let is_opaque_conv: bool = r.get("is_opaque_conv");
        let has_internal_wiring: bool = r.get("has_internal_wiring");
        let has_barriers: bool = r.get("has_barriers");
        let (role, detail, inferred_converter) = if is_transition {
            let detail = if has_internal_wiring || has_barriers {
                SubstationDetail::Detailed
            } else {
                SubstationDetail::Coarse
            };
            (SubstationRole::Transition, detail, false)
        } else if is_explicit_converter {
            if !is_opaque_conv && (has_internal_wiring || has_barriers) {
                fine_types.push(osm_type_str.clone());
                fine_ids.push(osm_id);
                (SubstationRole::Converter, SubstationDetail::Detailed, false)
            } else {
                (SubstationRole::Converter, SubstationDetail::Coarse, false)
            }
        } else if is_inferred_converter {
            (SubstationRole::Converter, SubstationDetail::Coarse, true)
        } else if has_internal_wiring || has_barriers {
            fine_types.push(osm_type_str.clone());
            fine_ids.push(osm_id);
            (SubstationRole::Standard, SubstationDetail::Detailed, false)
        } else {
            coarse_types.push(osm_type_str.clone());
            coarse_ids.push(osm_id);
            (SubstationRole::Standard, SubstationDetail::Coarse, false)
        };
        let way_ids: Vec<i64> = r.get("way_ids");
        let way_is_start: Vec<bool> = r.get("way_is_start");
        let lat: f64 = r.get::<Option<f64>, _>("lat").unwrap_or(0.0);
        let lon: f64 = r.get::<Option<f64>, _>("lon").unwrap_or(0.0);
        substations.push(SubstationInput {
            osm_type,
            osm_id,
            name: r.get("name"),
            max_voltage: r.get("max_voltage"),
            voltage_pretty: r.get("voltage_pretty"),
            lat,
            lon,
            bbox: [
                r.get::<Option<f64>, _>("west").unwrap_or(lon),
                r.get::<Option<f64>, _>("south").unwrap_or(lat),
                r.get::<Option<f64>, _>("east").unwrap_or(lon),
                r.get::<Option<f64>, _>("north").unwrap_or(lat),
            ],
            role,
            detail,
            has_internal_wiring,
            has_barriers,
            inferred_converter,
            way_ends: way_ids
                .into_iter()
                .zip(way_is_start)
                .map(|(w, s)| (w, Some(s)))
                .collect(),
        });
    }

    Ok((substations, fine_types, fine_ids, coarse_types, coarse_ids))
}

async fn fetch_lines(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_slim_ways: bool,
) -> Result<Vec<LineInput>> {
    let way_scope_join = match scope {
        FetchScope::Full => "",
        FetchScope::Delta => "JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id",
    };
    let (nodes_expr, slim_join) = if has_slim_ways {
        ("w.nodes", "LEFT JOIN planet_osm_ways w ON w.id = l.osm_id")
    } else {
        (
            "ARRAY[
                 ((round(ST_X(ST_StartPoint(l.geom)) / 5.0)::bigint) << 32)
                     | (round(ST_Y(ST_StartPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint),
                 ((round(ST_X(ST_EndPoint(l.geom)) / 5.0)::bigint) << 32)
                     | (round(ST_Y(ST_EndPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint)
             ] AS nodes",
            "",
        )
    };

    let has_circuits: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_circuit') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking power_circuit for DC member ways")?;
    sqlx::raw_sql("DROP TABLE IF EXISTS tmp_mapped_dc_ways; CREATE TEMP TABLE tmp_mapped_dc_ways (osm_id bigint PRIMARY KEY);")
        .execute(&mut **conn)
        .await?;
    if has_circuits {
        sqlx::raw_sql(
            "INSERT INTO tmp_mapped_dc_ways (osm_id)
             SELECT DISTINCT unnest(way_ids)
             FROM power_circuit
             WHERE is_dc AND NOT disused AND NOT construction
             ON CONFLICT DO NOTHING;",
        )
        .execute(&mut **conn)
        .await
        .context("materializing tmp_mapped_dc_ways")?;
    }

    let sql = format!(
        "SELECT
             l.osm_id,
             l.voltages,
             l.max_voltage,
             l.voltage_pretty,
             l.frequency,
             l.is_dc,
             l.normally_open,
             (lower(trim(COALESCE(l.transmission_system, ''))) = 'switchable') AS is_switchable,
             l.line_subtype,
             l.operator,
             ST_Length(l.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(l.geom), 4326)))) / 1000.0 AS length_km,
             ST_X(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lon,
             ST_Y(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lat,
             ST_XMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS west,
             ST_YMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS south,
             ST_XMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS east,
             ST_YMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS north,
             {nodes_expr},
             COALESCE(fs.sub_type, cs.sub_type) AS sub_type,
             COALESCE(fs.sub_id, cs.sub_id) AS sub_id
         FROM power_line l
         {way_scope_join}
         {slim_join}
         LEFT JOIN LATERAL (
             SELECT f.osm_type::text AS sub_type, f.osm_id AS sub_id
             FROM tmp_fine_subs f
             WHERE NOT l.is_dc
               AND ST_Intersects(f.geom, l.geom)
               AND (
                   COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
                   OR ST_Covers(f.geom, l.geom)
                   OR (
                       ST_Covers(f.geom, ST_StartPoint(l.geom))
                       AND ST_Covers(f.geom, ST_EndPoint(l.geom))
                       AND ST_Covers(f.hull_geom, l.geom)
                   )
               )
             ORDER BY f.area ASC
             LIMIT 1
         ) fs ON true
         LEFT JOIN LATERAL (
             SELECT c.osm_type::text AS sub_type, c.osm_id AS sub_id
             FROM tmp_coarse_subs c
             WHERE fs.sub_id IS NULL
               AND NOT l.is_dc
               AND ST_Covers(c.geom, l.geom)
             ORDER BY c.area ASC
             LIMIT 1
         ) cs ON true
         WHERE l.kind IN ('line', 'cable')
           AND NOT l.disused AND NOT l.construction
           AND (
               l.max_voltage >= $1
               OR (NOT l.is_dc AND COALESCE(l.line_subtype, '') IN ('busbar', 'bay') AND fs.sub_id IS NOT NULL)
               OR (l.is_dc AND EXISTS (SELECT 1 FROM tmp_mapped_dc_ways mdw WHERE mdw.osm_id = l.osm_id))
           )
           AND (
               l.is_dc
               OR NOT EXISTS (
                   SELECT 1 FROM tmp_conv_polys cp
                   WHERE ST_Intersects(cp.geom, l.geom)
                     AND (ST_Within(l.geom, ST_Buffer(cp.geom, 10)) OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay'))
               )
           )"
    );

    let line_rows = sqlx::query(AssertSqlSafe(sql))
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching AC/DC bulk and fine-substation internal lines")?;

    let mut lines = Vec::with_capacity(line_rows.len());
    let mut way_idx_by_id: HashMap<i64, usize> = HashMap::with_capacity(line_rows.len());
    for r in line_rows {
        let freq_raw: Option<String> = r.get("frequency");
        let freq = classify_frequency(freq_raw.as_deref());
        if matches!(freq, LineFreq::Traction | LineFreq::Mixed) {
            continue;
        }
        let is_dc = r.get::<bool, _>("is_dc") || freq == LineFreq::Dc;
        let lat: f64 = r.get::<Option<f64>, _>("lat").unwrap_or(0.0);
        let lon: f64 = r.get::<Option<f64>, _>("lon").unwrap_or(0.0);
        let in_substation = if is_dc {
            None
        } else {
            match (
                r.get::<Option<String>, _>("sub_type"),
                r.get::<Option<i64>, _>("sub_id"),
            ) {
                (Some(t), Some(id)) => t.chars().next().map(|ch| (ch, id)),
                _ => None,
            }
        };
        let osm_id: i64 = r.get("osm_id");
        way_idx_by_id.insert(osm_id, lines.len());
        lines.push(LineInput {
            osm_id,
            voltages: r.get::<Option<Vec<i32>>, _>("voltages").unwrap_or_default(),
            max_voltage: r.get("max_voltage"),
            voltage_pretty: r.get("voltage_pretty"),
            freq: if is_dc { LineFreq::Dc } else { freq },
            frequency_raw: freq_raw,
            is_dc,
            normally_open: r.get("normally_open"),
            is_switchable: r.get("is_switchable"),
            line_subtype: r.get("line_subtype"),
            operator: r.get("operator"),
            length_km: r.get::<Option<f64>, _>("length_km").unwrap_or(0.0).max(0.0),
            lat,
            lon,
            bbox: [
                r.get::<Option<f64>, _>("west").unwrap_or(lon),
                r.get::<Option<f64>, _>("south").unwrap_or(lat),
                r.get::<Option<f64>, _>("east").unwrap_or(lon),
                r.get::<Option<f64>, _>("north").unwrap_or(lat),
            ],
            nodes: r.get::<Option<Vec<i64>>, _>("nodes").unwrap_or_default(),
            in_substation,
            sub_spans: Vec::new(),
        });
    }

    if has_slim_ways && !lines.is_empty() {
        let span_sql = format!(
            "WITH candidates AS (
                 SELECT l.osm_id, f.osm_type::text AS sub_type, f.osm_id AS sub_id,
                        l.geom, f.geom AS sub_geom,
                        ST_NPoints(l.geom) AS npts,
                        ST_Covers(f.geom, ST_StartPoint(l.geom)) AS start_in,
                        ST_Covers(f.geom, ST_EndPoint(l.geom)) AS end_in
                 FROM tmp_fine_subs f
                 JOIN power_line l
                   ON l.kind IN ('line', 'cable')
                  AND NOT l.is_dc AND NOT l.disused AND NOT l.construction
                  AND l.max_voltage >= $1
                  AND COALESCE(l.line_subtype, '') NOT IN ('busbar', 'bay')
                  AND ST_Intersects(f.geom, l.geom)
                  AND NOT ST_Covers(f.geom, l.geom)
                 {way_scope_join}
                 WHERE NOT (
                     ST_Covers(f.geom, ST_StartPoint(l.geom))
                     AND ST_Covers(f.geom, ST_EndPoint(l.geom))
                     AND ST_Covers(f.hull_geom, l.geom)
                 )
                   AND (
                       (ST_Covers(f.geom, ST_StartPoint(l.geom)) AND ST_NPoints(l.geom) >= 3 AND ST_Covers(f.geom, ST_PointN(l.geom, 2)))
                       OR (ST_Covers(f.geom, ST_EndPoint(l.geom)) AND ST_NPoints(l.geom) >= 3 AND ST_Covers(f.geom, ST_PointN(l.geom, ST_NPoints(l.geom) - 1)))
                       OR (NOT ST_Covers(f.geom, ST_StartPoint(l.geom)) AND NOT ST_Covers(f.geom, ST_EndPoint(l.geom)))
                   )
             ),
             spans AS (
                 SELECT c.osm_id, c.sub_type, c.sub_id, c.npts, c.sub_geom,
                        CASE
                            WHEN c.start_in THEN 1
                            WHEN c.end_in THEN COALESCE(
                                (SELECT g + 1 FROM generate_series(c.npts - 1, 1, -1) AS g
                                 WHERE NOT ST_Covers(c.sub_geom, ST_PointN(c.geom, g))
                                 LIMIT 1),
                                1
                            )
                            ELSE (SELECT min((dp).path[1]) FROM ST_DumpPoints(c.geom) AS dp
                                  WHERE (dp).geom && c.sub_geom AND ST_Covers(c.sub_geom, (dp).geom))
                        END AS first_in,
                        CASE
                            WHEN c.start_in THEN COALESCE(
                                (SELECT g - 1 FROM generate_series(2, c.npts) AS g
                                 WHERE NOT ST_Covers(c.sub_geom, ST_PointN(c.geom, g))
                                 LIMIT 1),
                                c.npts
                            )
                            WHEN c.end_in THEN c.npts
                            ELSE (SELECT max((dp).path[1]) FROM ST_DumpPoints(c.geom) AS dp
                                  WHERE (dp).geom && c.sub_geom AND ST_Covers(c.sub_geom, (dp).geom))
                        END AS last_in
                 FROM candidates c
             )
             SELECT s.osm_id, s.sub_type, s.sub_id, s.first_in, s.last_in,
                    EXISTS (
                        SELECT 1
                        FROM power_point pt
                        WHERE pt.osm_type = 'N'
                          AND pt.kind IN ('switch', 'transformer', 'compensator')
                          AND NOT pt.disused AND NOT pt.construction
                          AND pt.geom && s.sub_geom
                          AND pt.osm_id = ANY(w.nodes[GREATEST(s.first_in, 2):LEAST(s.last_in, s.npts - 1)])
                    ) AS has_interior_equip
             FROM spans s
             JOIN planet_osm_ways w ON w.id = s.osm_id
             WHERE s.first_in IS NOT NULL
               AND s.last_in IS NOT NULL
               AND s.last_in > s.first_in
               AND NOT (s.first_in = 1 AND s.last_in >= s.npts)"
        );
        let span_rows = sqlx::query(AssertSqlSafe(span_sql))
            .bind(CORE_MIN_VOLTAGE)
            .fetch_all(&mut **conn)
            .await
            .context("fetching detailed substation boundary spans for unsplit lines")?;
        for r in span_rows {
            let osm_id: i64 = r.get("osm_id");
            let Some(&li) = way_idx_by_id.get(&osm_id) else {
                continue;
            };
            if lines[li].in_substation.is_some() || lines[li].is_dc || lines[li].nodes.len() < 3 {
                continue;
            }
            let sub_type_str: String = r.get("sub_type");
            let Some(sub_type) = sub_type_str.chars().next() else {
                continue;
            };
            let sub_id: i64 = r.get("sub_id");
            let first_in: i32 = r.get("first_in");
            let last_in: i32 = r.get("last_in");
            let has_interior_equip: bool = r.get("has_interior_equip");
            let start_idx = (first_in.max(1) as usize) - 1;
            let end_idx = ((last_in.max(1) as usize) - 1).min(lines[li].nodes.len() - 1);
            if end_idx > start_idx && !(start_idx == 0 && end_idx + 1 >= lines[li].nodes.len()) {
                lines[li].sub_spans.push(SubstationBoundarySpan {
                    sub_key: (sub_type, sub_id),
                    start_idx,
                    end_idx,
                    has_interior_equip,
                });
            }
        }
        for l in &mut lines {
            if l.sub_spans.len() > 1 {
                l.sub_spans
                    .sort_unstable_by_key(|s| (s.start_idx, std::cmp::Reverse(s.end_idx)));
                let mut deduped: Vec<SubstationBoundarySpan> =
                    Vec::with_capacity(l.sub_spans.len());
                for span in l.sub_spans.drain(..) {
                    if deduped
                        .last()
                        .is_none_or(|prev| span.start_idx > prev.end_idx)
                    {
                        deduped.push(span);
                    }
                }
                l.sub_spans = deduped;
            }
        }
    }

    Ok(lines)
}

async fn fetch_mapped_circuits(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
) -> Result<Vec<MappedCircuitInput>> {
    let has_circuits: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_circuit') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking power_circuit")?;
    if !has_circuits {
        return Ok(Vec::new());
    }

    let (scope_join_c, scope_join_pc, non_empty_filter) = match scope {
        FetchScope::Full => (
            "",
            "",
            "AND (
                 COALESCE(array_length(wa.way_ids, 1), array_length(pc.way_ids, 1), 0) > 0
                 OR COALESCE(array_length(sa.sub_refs, 1), 0) > 0
             )",
        ),
        FetchScope::Delta => (
            "JOIN tmp_delta_scope_mapped sm ON sm.osm_id = c.osm_id",
            "JOIN tmp_delta_scope_mapped sm ON sm.osm_id = pc.osm_id",
            "",
        ),
    };

    let sql = format!(
        "WITH direct_members AS (
             SELECT
                 c.osm_id AS circuit_id,
                 m->>'type' AS mtype,
                 (m->>'id')::bigint AS mid,
                 COALESCE(lower(trim(m->>'role')), '') AS role
             FROM power_circuit c
             {scope_join_c}
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
             WHERE NOT c.disused AND NOT c.construction
         ),
         expanded_ways AS (
             SELECT circuit_id, mid AS way_id
             FROM direct_members
             WHERE mtype = 'w'
               AND role NOT IN (
                   'substation', 'sub_station', 'endpoint', 'plant', 'generator',
                   'transformer', 'converter', 'switch', 'portal',
                   'historic', 'disused', 'abandoned', 'proposed', 'construction'
               )
             UNION
             SELECT dm.circuit_id, (cm->>'id')::bigint AS way_id
             FROM direct_members dm
             JOIN power_circuit child ON child.osm_id = dm.mid
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(child.members, '[]'::jsonb)) AS cm
             WHERE dm.mtype = 'r'
               AND dm.role NOT IN (
                   'substation', 'sub_station', 'endpoint', 'plant', 'generator',
                   'transformer', 'converter', 'switch', 'portal',
                   'historic', 'disused', 'abandoned', 'proposed', 'construction'
               )
               AND cm->>'type' = 'w'
               AND COALESCE(lower(trim(cm->>'role')), '') NOT IN (
                   'substation', 'sub_station', 'endpoint', 'plant', 'generator',
                   'transformer', 'converter', 'switch', 'portal',
                   'historic', 'disused', 'abandoned', 'proposed', 'construction'
               )
         ),
         way_agg AS (
             SELECT circuit_id, array_agg(DISTINCT way_id ORDER BY way_id) AS way_ids
             FROM expanded_ways
             GROUP BY circuit_id
         ),
         sub_agg AS (
             SELECT
                 dm.circuit_id,
                 array_agg(DISTINCT (CASE dm.mtype WHEN 'w' THEN 'W' ELSE 'R' END || dm.mid::text))
                     FILTER (WHERE dm.mtype IN ('w', 'r')) AS sub_refs,
                 array_agg(DISTINCT pt.name ORDER BY pt.name)
                     FILTER (WHERE pt.name IS NOT NULL AND pt.name <> '') AS sub_names
             FROM direct_members dm
             LEFT JOIN power_point pt
               ON pt.osm_type = (CASE dm.mtype WHEN 'n' THEN 'N' WHEN 'w' THEN 'W' ELSE 'R' END)::char(1)
              AND pt.osm_id = dm.mid
             WHERE dm.mtype IN ('n', 'w', 'r') AND dm.role IN ('substation', 'sub_station', 'endpoint')
             GROUP BY dm.circuit_id
         )
         SELECT
             pc.osm_id, pc.kind, pc.normally_open, pc.transmission_system,
             pc.max_voltage, pc.voltage_pretty, pc.frequency, pc.is_dc,
             COALESCE(wa.way_ids, pc.way_ids, ARRAY[]::bigint[]) AS way_ids,
             COALESCE(sa.sub_refs, ARRAY[]::text[]) AS sub_refs,
             COALESCE(sa.sub_names, ARRAY[]::text[]) AS sub_names
         FROM power_circuit pc
         {scope_join_pc}
         LEFT JOIN way_agg wa ON wa.circuit_id = pc.osm_id
         LEFT JOIN sub_agg sa ON sa.circuit_id = pc.osm_id
         WHERE NOT pc.disused AND NOT pc.construction
         {non_empty_filter}"
    );

    let rows = sqlx::query(AssertSqlSafe(sql))
        .fetch_all(&mut **conn)
        .await
        .context("fetching power_circuit relations")?;

    let mut mapped_circuits = Vec::with_capacity(rows.len());
    for r in rows {
        let rel_kind = match r.get::<&str, _>("kind") {
            "circuit" => MappedRelationKind::Circuit,
            "route" => MappedRelationKind::Route,
            _ => continue,
        };
        let is_dc: bool = r.get("is_dc");
        let freq_raw: Option<String> = r.get("frequency");
        let freq = if is_dc {
            LineFreq::Dc
        } else {
            classify_frequency(freq_raw.as_deref())
        };
        let tagged_open: bool = r.get("normally_open");
        let ts_switchable = r
            .get::<Option<&str>, _>("transmission_system")
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case("switchable"));
        let sub_ref_strs: Vec<String> = r.get("sub_refs");
        mapped_circuits.push(MappedCircuitInput {
            osm_id: r.get("osm_id"),
            rel_kind,
            non_bridging: tagged_open || ts_switchable,
            non_bridging_reason: if tagged_open {
                Some(NonBridgingReason::TaggedOpen)
            } else if ts_switchable {
                Some(NonBridgingReason::TaggedSwitchable)
            } else {
                None
            },
            max_voltage: r.get("max_voltage"),
            voltage_pretty: r.get("voltage_pretty"),
            freq,
            frequency_raw: freq_raw,
            is_dc,
            way_ids: r.get("way_ids"),
            substation_refs: sub_ref_strs
                .iter()
                .filter_map(|s| {
                    let mut chars = s.chars();
                    Some((chars.next()?, chars.as_str().parse::<i64>().ok()?))
                })
                .collect(),
            substation_names: r.get("sub_names"),
        });
    }
    Ok(mapped_circuits)
}
