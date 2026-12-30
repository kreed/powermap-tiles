use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, Row};
use tracing::{debug, info};

use super::circuits::{
    BarrierKind, LineInput, MappedCircuitInput, NonBridgingReason, SubstationBoundarySpan,
    SubstationDetail, SubstationInput, SubstationRole, SubstationSolverNote,
};
use super::seeds::{CORE_MIN_VOLTAGE, LineFreq, classify_frequency};

/// Spatial tolerance (meters, EPSG:3857) for collecting barrier/crossing points around delta scope.
const BARRIER_SCOPE_BUFFER_M: f64 = 50.0;
/// Spatial tolerance (meters, EPSG:3857) for matching an explicit `power=converter` point to its yard.
const CONVERTER_POINT_TOL_M: f64 = 10.0;
/// Spatial tolerance (meters, EPSG:3857) for attaching standard AC line endpoints to a substation.
const SUB_AC_TOL_M: f64 = 15.0;
/// Wider spatial tolerance (meters, EPSG:3857) for converter/transition yards and bulk DC endpoints.
const SUB_WIDE_TOL_M: f64 = 30.0;
/// Convex-hull buffer (meters, EPSG:3857) for multipolygon internal tie lines inside detailed yards.
const DETAILED_HULL_BUFFER_M: f64 = 10.0;

/// Member roles in `power=circuit` / `route=power` relations that identify non-line features
/// (substations, plants, equipment, or inactive/historic ways) and are excluded from member way lists.
const EXCLUDED_CIRCUIT_MEMBER_ROLES: &str = "\
    'substation', 'sub_station', 'endpoint', 'plant', 'generator', \
    'transformer', 'converter', 'switch', 'portal', \
    'historic', 'disused', 'abandoned', 'proposed', 'construction'";

/// 5 m grid coordinate hash expression used as synthetic node IDs when `planet_osm_ways` is absent.
const COORD_HASH_EXPR: &str = "\
    ((round(ST_X({geom}) / 5.0)::bigint) << 32) \
    | (round(ST_Y({geom}) / 5.0)::bigint & x'ffffffff'::bigint)";

fn coord_hash_sql(geom_expr: &str) -> String {
    COORD_HASH_EXPR.replace("{geom}", geom_expr)
}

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
    let total_start = Instant::now();

    if scope == FetchScope::Delta {
        let has_any_scope: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tmp_delta_scope_ways LIMIT 1)
                 OR EXISTS (SELECT 1 FROM tmp_delta_scope_subs LIMIT 1)
                 OR EXISTS (SELECT 1 FROM tmp_delta_scope_mapped LIMIT 1)",
        )
        .fetch_one(&mut **conn)
        .await
        .context("checking whether delta scope is empty")?;
        if !has_any_scope {
            return Ok(CircuitGraphData {
                lines: Vec::new(),
                blocked_nodes: HashMap::new(),
                crossing_nodes: HashSet::new(),
                substations: Vec::new(),
                mapped_circuits: Vec::new(),
            });
        }
    }

    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking planet_osm_ways")?;
    let has_circuits: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_circuit') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking power_circuit")?;

    drop_fetch_temp_tables(conn).await?;

    let t = Instant::now();
    materialize_mapped_circuit_ways(conn, scope, has_circuits).await?;
    let mapped_ways_ms = t.elapsed().as_millis();

    let t = Instant::now();
    materialize_barriers(conn, scope, has_slim_ways).await?;
    let barriers_ms = t.elapsed().as_millis();

    let t = Instant::now();
    materialize_substation_classification(conn, scope, has_slim_ways).await?;
    let sub_class_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let (blocked_nodes, crossing_nodes) =
        fetch_barrier_and_crossing_nodes(conn, has_slim_ways).await?;
    let barrier_nodes_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let substations = fetch_substations(conn).await?;
    let subs_ms = t.elapsed().as_millis();

    let (lines, lines_ms, spans_ms) = fetch_lines(conn, scope, has_slim_ways).await?;

    let t = Instant::now();
    let mapped_circuits = fetch_mapped_circuits(conn, scope, has_circuits).await?;
    let mapped_ms = t.elapsed().as_millis();

    drop_fetch_temp_tables(conn).await?;

    let total_ms = total_start.elapsed().as_millis();
    if scope == FetchScope::Full {
        info!(
            mapped_ways_ms,
            barriers_ms,
            sub_class_ms,
            barrier_nodes_ms,
            subs_ms,
            lines_ms,
            spans_ms,
            mapped_ms,
            total_ms,
            lines = lines.len(),
            substations = substations.len(),
            mapped_circuits = mapped_circuits.len(),
            blocked_nodes = blocked_nodes.len(),
            crossing_nodes = crossing_nodes.len(),
            "Stage 1 fetch phase breakdown"
        );
    } else {
        debug!(
            mapped_ways_ms,
            barriers_ms,
            sub_class_ms,
            barrier_nodes_ms,
            subs_ms,
            lines_ms,
            spans_ms,
            mapped_ms,
            total_ms,
            "Stage 1 delta fetch phase breakdown"
        );
    }

    Ok(CircuitGraphData {
        lines,
        blocked_nodes,
        crossing_nodes,
        substations,
        mapped_circuits,
    })
}

async fn drop_fetch_temp_tables(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<()> {
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_mapped_circuit_ways, tmp_barrier_pts,
                              tmp_conv_barrier_nodes, tmp_open_lines, tmp_substation_class;",
    )
    .execute(&mut **conn)
    .await
    .context("dropping fetch scratch temp tables")?;
    Ok(())
}

/// Materializes all member way IDs of active `power_circuit` relations (including 1-level
/// nested child circuit relations), tagged with whether any containing circuit is DC.
/// Shared by substation classification and line fetching so untagged mapped DC ways are
/// included consistently and mapped AC ways are never dropped inside opaque converter yards.
async fn materialize_mapped_circuit_ways(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_circuits: bool,
) -> Result<()> {
    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_mapped_circuit_ways (
             osm_id bigint PRIMARY KEY,
             is_dc boolean NOT NULL
         );",
    )
    .execute(&mut **conn)
    .await
    .context("creating tmp_mapped_circuit_ways")?;

    if !has_circuits {
        return Ok(());
    }

    let circuit_scope_join = match scope {
        FetchScope::Full => "",
        FetchScope::Delta => "JOIN tmp_delta_scope_mapped sm ON sm.osm_id = c.osm_id",
    };

    let sql = format!(
        "WITH direct_members AS (
             SELECT
                 c.osm_id AS circuit_id,
                 c.is_dc,
                 m->>'type' AS mtype,
                 (m->>'id')::bigint AS mid,
                 COALESCE(lower(trim(m->>'role')), '') AS role
             FROM power_circuit c
             {circuit_scope_join}
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
             WHERE c.kind IN ('circuit', 'route')
               AND NOT c.disused AND NOT c.construction
         ),
         expanded AS (
             SELECT mid AS way_id, is_dc
             FROM direct_members
             WHERE mtype = 'w'
               AND role NOT IN ({EXCLUDED_CIRCUIT_MEMBER_ROLES})
             UNION ALL
             SELECT (cm->>'id')::bigint AS way_id, dm.is_dc
             FROM direct_members dm
             JOIN power_circuit child ON child.osm_id = dm.mid
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(child.members, '[]'::jsonb)) AS cm
             WHERE dm.mtype = 'r'
               AND dm.role NOT IN ({EXCLUDED_CIRCUIT_MEMBER_ROLES})
               AND cm->>'type' = 'w'
               AND COALESCE(lower(trim(cm->>'role')), '') NOT IN ({EXCLUDED_CIRCUIT_MEMBER_ROLES})
             UNION ALL
             SELECT unnest(c.way_ids) AS way_id, c.is_dc
             FROM power_circuit c
             {circuit_scope_join}
             WHERE c.kind IN ('circuit', 'route')
               AND NOT c.disused AND NOT c.construction
               AND COALESCE(jsonb_array_length(c.members), 0) = 0
         )
         INSERT INTO tmp_mapped_circuit_ways (osm_id, is_dc)
         SELECT way_id, bool_or(is_dc)
         FROM expanded
         WHERE way_id IS NOT NULL
         GROUP BY way_id
         ON CONFLICT DO NOTHING;
         ANALYZE tmp_mapped_circuit_ways;"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut **conn)
        .await
        .context("materializing tmp_mapped_circuit_ways")?;
    Ok(())
}

/// Exact barrier + crossing point predicate matching the partial GiST index
/// `power_point_barriers_idx` (`0036_create_power_point_barriers_idx.sql`).
const BARRIER_POINT_PREDICATE: &str = "\
    p.kind = 'converter' \
    OR (p.osm_type = 'N' AND ((p.normally_open AND p.kind = 'switch') \
        OR lower(trim(COALESCE(p.jumper, ''))) = 'no')) \
    OR ( \
        p.osm_type = 'N' \
        AND p.line_management IS NOT NULL \
        AND 'cross' = ANY(string_to_array(lower(replace(p.line_management, ' ', '')), ';')) \
    )";

async fn materialize_barriers(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_slim_ways: bool,
) -> Result<()> {
    let from_clause = match scope {
        FetchScope::Full => format!("FROM power_point p WHERE {BARRIER_POINT_PREDICATE}"),
        FetchScope::Delta => format!(
            "FROM (
                 WITH scope_geoms AS (
                     SELECT l.geom FROM power_line l JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id
                     UNION ALL
                     SELECT p.geom FROM power_polygon p
                     JOIN tmp_delta_scope_subs ss ON ss.osm_type = p.osm_type AND ss.osm_id = p.osm_id
                 )
                 SELECT DISTINCT ON (p.osm_type, p.osm_id) p.*
                 FROM scope_geoms sg
                 JOIN power_point p
                   ON ST_DWithin(sg.geom, p.geom, {BARRIER_SCOPE_BUFFER_M})
                  AND ({BARRIER_POINT_PREDICATE})
             ) p"
        ),
    };

    let barrier_sql = format!(
        "CREATE TEMP TABLE tmp_barrier_pts AS
         SELECT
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
                 OR (p.osm_type = 'N' AND ((p.normally_open AND p.kind = 'switch')
                     OR lower(trim(COALESCE(p.jumper, ''))) = 'no'))
             ) AS is_barrier,
             (
                 p.osm_type = 'N'
                 AND p.line_management IS NOT NULL
                 AND 'cross' = ANY(string_to_array(lower(replace(p.line_management, ' ', '')), ';'))
             ) AS is_crossing,
             p.geom
         {from_clause};
         CREATE INDEX ON tmp_barrier_pts USING gist (geom);
         ANALYZE tmp_barrier_pts;"
    );
    sqlx::raw_sql(AssertSqlSafe(barrier_sql))
        .execute(&mut **conn)
        .await
        .context("materializing tmp_barrier_pts")?;

    if has_slim_ways {
        sqlx::raw_sql(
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
             ANALYZE tmp_conv_barrier_nodes;",
        )
        .execute(&mut **conn)
        .await
        .context("materializing tmp_conv_barrier_nodes")?;
    }

    Ok(())
}

/// Computes ONE authoritative classification table (`tmp_substation_class`) for every
/// active non-traction substation touching at least one bulk AC or bulk DC line.
/// Replaces the old split across `tmp_conv_polys`, `tmp_inferred_conv_subs`, `tmp_fine_subs`,
/// `tmp_coarse_subs`, and the Rust→`unnest`→SQL round-trip.
async fn materialize_substation_classification(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_slim_ways: bool,
) -> Result<()> {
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
    let wired_converter_expr = if has_slim_ways {
        "s.is_explicit_converter AND EXISTS (
             SELECT 1
             FROM tmp_conv_barrier_nodes cn
             JOIN power_line l
               ON ST_Intersects(s.geom, l.geom) AND NOT l.disused AND NOT l.construction
             JOIN planet_osm_ways w ON w.id = l.osm_id
             WHERE ST_Intersects(s.geom, cn.geom) AND cn.nid = ANY(w.nodes)
         )"
    } else {
        "false"
    };

    let dc_sub_candidates_cte = match scope {
        FetchScope::Full => format!(
            "all_dc_endpoints AS MATERIALIZED (
                 SELECT ST_StartPoint(l.geom) AS pt
                 FROM power_line l
                 WHERE l.kind IN ('line', 'cable')
                   AND l.is_dc AND NOT l.disused AND NOT l.construction
                   AND (
                       l.max_voltage >= {CORE_MIN_VOLTAGE}
                       OR EXISTS (
                           SELECT 1 FROM tmp_mapped_circuit_ways mcw
                           WHERE mcw.osm_id = l.osm_id AND mcw.is_dc
                       )
                   )
                 UNION ALL
                 SELECT ST_EndPoint(l.geom) AS pt
                 FROM power_line l
                 WHERE l.kind IN ('line', 'cable')
                   AND l.is_dc AND NOT l.disused AND NOT l.construction
                   AND (
                       l.max_voltage >= {CORE_MIN_VOLTAGE}
                       OR EXISTS (
                           SELECT 1 FROM tmp_mapped_circuit_ways mcw
                           WHERE mcw.osm_id = l.osm_id AND mcw.is_dc
                       )
                   )
             ),
             dc_sub_candidates AS MATERIALIZED (
                 SELECT DISTINCT poly.osm_type, poly.osm_id
                 FROM all_dc_endpoints dc
                 JOIN power_polygon poly
                   ON poly.kind = 'substation'
                  AND NOT poly.disused AND NOT poly.construction
                  AND NOT power_substation_has_any(poly.substation, ARRAY['transition', 'traction', 'converter'])
                  AND ST_DWithin(poly.geom, dc.pt, {SUB_WIDE_TOL_M})
             )"
        ),
        FetchScope::Delta => format!(
            "dc_sub_candidates AS MATERIALIZED (
                 SELECT DISTINCT poly.osm_type, poly.osm_id
                 FROM power_polygon poly
                 JOIN tmp_delta_scope_subs ss
                   ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id
                 WHERE poly.kind = 'substation'
                   AND NOT poly.disused AND NOT poly.construction
                   AND NOT power_substation_has_any(poly.substation, ARRAY['transition', 'traction', 'converter'])
                   AND EXISTS (
                       SELECT 1 FROM power_line l
                       WHERE l.kind IN ('line', 'cable')
                         AND l.is_dc AND NOT l.disused AND NOT l.construction
                         AND (
                             l.max_voltage >= {CORE_MIN_VOLTAGE}
                             OR EXISTS (
                                 SELECT 1 FROM tmp_mapped_circuit_ways mcw
                                 WHERE mcw.osm_id = l.osm_id AND mcw.is_dc
                             )
                         )
                         AND ST_DWithin(poly.geom, l.geom, {SUB_WIDE_TOL_M})
                         AND (
                             ST_DWithin(poly.geom, ST_StartPoint(l.geom), {SUB_WIDE_TOL_M})
                             OR ST_DWithin(poly.geom, ST_EndPoint(l.geom), {SUB_WIDE_TOL_M})
                         )
                   )
             )"
        ),
    };

    // In Full mode, materialize the tiny set of open/switchable lines (~94 planet-wide)
    // into an indexed temp table so `sub_features` doesn't probe the 3.18M-row `power_line`
    // GiST index 155k times. In Delta mode, `sub_hits` has only a handful of substations,
    // so probing `power_line` directly is already <1 ms and avoids a table scan.
    let open_lines_exists_expr = match scope {
        FetchScope::Full => {
            sqlx::raw_sql(
                "CREATE TEMP TABLE tmp_open_lines AS
                 SELECT geom
                 FROM power_line
                 WHERE kind IN ('line', 'cable')
                   AND NOT disused AND NOT construction
                   AND (normally_open OR lower(trim(COALESCE(transmission_system, ''))) = 'switchable');
                 CREATE INDEX ON tmp_open_lines USING gist (geom);
                 ANALYZE tmp_open_lines;",
            )
            .execute(&mut **conn)
            .await
            .context("materializing tmp_open_lines")?;
            "EXISTS (
                 SELECT 1 FROM tmp_open_lines b
                 WHERE ST_Intersects(s.geom, b.geom)
             )"
        }
        FetchScope::Delta => {
            "EXISTS (
                 SELECT 1 FROM power_line b
                 WHERE b.kind IN ('line', 'cable')
                   AND NOT b.disused AND NOT b.construction
                   AND (b.normally_open OR lower(trim(COALESCE(b.transmission_system, ''))) = 'switchable')
                   AND ST_Intersects(s.geom, b.geom)
             )"
        }
    };

    let sql = format!(
        "CREATE TEMP TABLE tmp_substation_class AS
         WITH scoped_bulk_lines AS (
             SELECT l.osm_id, l.is_dc, l.geom
             FROM power_line l
             {way_scope_join}
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.disused AND NOT l.construction
               AND (
                   l.max_voltage >= {CORE_MIN_VOLTAGE}
                   OR (l.is_dc AND EXISTS (
                       SELECT 1 FROM tmp_mapped_circuit_ways mcw
                       WHERE mcw.osm_id = l.osm_id AND mcw.is_dc
                   ))
               )
         ),
         bulk_endpoints AS (
             SELECT osm_id, is_dc, true AS is_start, ST_StartPoint(geom) AS pt FROM scoped_bulk_lines
             UNION ALL
             SELECT osm_id, is_dc, false AS is_start, ST_EndPoint(geom) AS pt FROM scoped_bulk_lines
         ),
         {dc_sub_candidates_cte},
         raw_hits AS (
             SELECT
                 poly.osm_type,
                 poly.osm_id,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start) AS wide_way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start) AS wide_way_is_start,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE e.is_dc OR ST_DWithin(poly.geom, e.pt, {SUB_AC_TOL_M})) AS std_way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE e.is_dc OR ST_DWithin(poly.geom, e.pt, {SUB_AC_TOL_M})) AS std_way_is_start,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_is_start
             FROM power_polygon poly
             {sub_scope_join}
             JOIN bulk_endpoints e
               ON ST_DWithin(poly.geom, e.pt, {SUB_WIDE_TOL_M})
             WHERE poly.kind = 'substation'
               AND NOT poly.disused AND NOT poly.construction
               AND NOT power_substation_has_any(poly.substation, ARRAY['traction'])
             GROUP BY poly.osm_type, poly.osm_id
         ),
         sub_candidates AS (
             SELECT
                 rh.osm_type,
                 rh.osm_id,
                 poly.geom,
                 power_substation_has_any(poly.substation, ARRAY['transition']) AS is_transition,
                 (
                     power_substation_has_any(poly.substation, ARRAY['converter'])
                     OR EXISTS (
                         SELECT 1 FROM tmp_barrier_pts c
                         WHERE c.kind = 'converter'
                           AND ST_DWithin(poly.geom, c.geom, {CONVERTER_POINT_TOL_M})
                     )
                 ) AS is_explicit_converter,
                 EXISTS (
                     SELECT 1 FROM dc_sub_candidates d
                     WHERE d.osm_type = rh.osm_type AND d.osm_id = rh.osm_id
                 ) AS has_dc_nearby,
                 rh.wide_way_ids,
                 rh.wide_way_is_start,
                 rh.std_way_ids,
                 rh.std_way_is_start,
                 rh.inner_way_ids,
                 rh.inner_way_is_start
             FROM raw_hits rh
             JOIN power_polygon poly
               ON poly.osm_type = rh.osm_type AND poly.osm_id = rh.osm_id
         ),
         sub_hits AS (
             SELECT *
             FROM sub_candidates
             WHERE std_way_ids IS NOT NULL
                OR is_transition
                OR is_explicit_converter
                OR has_dc_nearby
         ),
         sub_features AS (
             SELECT
                 s.osm_type,
                 s.osm_id,
                 s.geom,
                 s.is_transition,
                 s.is_explicit_converter,
                 s.has_dc_nearby,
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
                                   AND b.max_voltage >= {CORE_MIN_VOLTAGE}
                                   AND ST_Covers(s.geom, b.geom)
                                 LIMIT 3
                             ) cov
                         ) >= 3
                     )
                 ) AS has_internal_wiring,
                 (
                     {open_lines_exists_expr}
                     OR EXISTS (
                         SELECT 1 FROM tmp_barrier_pts bp
                         WHERE bp.is_barrier
                           AND ST_Intersects(s.geom, bp.geom)
                     )
                 ) AS has_barriers,
                 ({wired_converter_expr}) AS has_wired_converter,
                 s.wide_way_ids,
                 s.wide_way_is_start,
                 s.std_way_ids,
                 s.std_way_is_start,
                 s.inner_way_ids,
                 s.inner_way_is_start
             FROM sub_hits s
         ),
         sub_resolved AS (
             SELECT
                 sf.*,
                 (
                     NOT sf.is_transition
                     AND NOT sf.is_explicit_converter
                     AND sf.has_dc_nearby
                     AND NOT sf.has_internal_wiring
                     AND EXISTS (
                         SELECT 1 FROM power_line ac
                         WHERE ac.kind IN ('line', 'cable')
                           AND NOT ac.is_dc AND NOT ac.disused AND NOT ac.construction
                           AND ac.max_voltage >= {CORE_MIN_VOLTAGE}
                           AND ST_DWithin(sf.geom, ac.geom, {SUB_WIDE_TOL_M})
                           AND (ST_DWithin(sf.geom, ST_StartPoint(ac.geom), {SUB_WIDE_TOL_M})
                                OR ST_DWithin(sf.geom, ST_EndPoint(ac.geom), {SUB_WIDE_TOL_M}))
                     )
                 ) AS is_inferred_converter
             FROM sub_features sf
         ),
         sub_classified AS (
             SELECT
                 sr.osm_type,
                 sr.osm_id,
                 sr.geom,
                 CASE
                     WHEN sr.is_transition THEN 'transition'
                     WHEN sr.is_explicit_converter OR sr.is_inferred_converter THEN 'converter'
                     ELSE 'standard'
                 END AS role,
                 CASE
                     WHEN sr.is_transition THEN
                         CASE WHEN sr.has_internal_wiring OR sr.has_barriers THEN 'detailed' ELSE 'coarse' END
                     WHEN sr.is_explicit_converter THEN
                         CASE WHEN sr.has_wired_converter AND (sr.has_internal_wiring OR sr.has_barriers)
                              THEN 'detailed' ELSE 'coarse' END
                     WHEN sr.is_inferred_converter THEN 'coarse'
                     ELSE
                         CASE WHEN sr.has_internal_wiring OR sr.has_barriers THEN 'detailed' ELSE 'coarse' END
                 END AS detail,
                 CASE
                     WHEN sr.is_transition THEN
                         CASE
                             WHEN sr.has_internal_wiring AND sr.has_barriers THEN 'internal_wiring_with_barriers'
                             WHEN sr.has_internal_wiring THEN 'internal_wiring'
                             WHEN sr.has_barriers THEN 'barriers_present'
                             ELSE NULL
                         END
                     WHEN sr.is_explicit_converter THEN
                         CASE
                             WHEN sr.has_wired_converter AND sr.has_internal_wiring AND sr.has_barriers
                                 THEN 'internal_wiring_with_barriers'
                             WHEN sr.has_wired_converter AND sr.has_internal_wiring THEN 'internal_wiring'
                             WHEN sr.has_wired_converter AND sr.has_barriers THEN 'barriers_present'
                             ELSE NULL
                         END
                     WHEN sr.is_inferred_converter THEN 'inferred_converter'
                     ELSE
                         CASE
                             WHEN sr.has_internal_wiring AND sr.has_barriers THEN 'internal_wiring_with_barriers'
                             WHEN sr.has_internal_wiring THEN 'internal_wiring'
                             WHEN sr.has_barriers THEN 'barriers_present'
                             ELSE NULL
                         END
                 END AS note,
                 CASE
                     WHEN sr.is_transition OR sr.is_explicit_converter OR sr.is_inferred_converter
                         THEN sr.wide_way_ids
                     WHEN (sr.has_internal_wiring OR sr.has_barriers) AND sr.inner_way_ids IS NOT NULL
                         THEN sr.inner_way_ids
                     ELSE sr.std_way_ids
                 END AS way_ids,
                 CASE
                     WHEN sr.is_transition OR sr.is_explicit_converter OR sr.is_inferred_converter
                         THEN sr.wide_way_is_start
                     WHEN (sr.has_internal_wiring OR sr.has_barriers) AND sr.inner_way_ids IS NOT NULL
                         THEN sr.inner_way_is_start
                     ELSE sr.std_way_is_start
                 END AS way_is_start
             FROM sub_resolved sr
         )
         SELECT
             osm_type,
             osm_id,
             role,
             detail,
             note,
             geom,
             CASE
                 WHEN detail = 'detailed' AND role <> 'transition'
                     THEN ST_Buffer(ST_ConvexHull(geom), {DETAILED_HULL_BUFFER_M})
                 ELSE NULL
             END AS hull_geom,
             ST_Area(geom) AS area,
             way_ids,
             way_is_start
         FROM sub_classified
         WHERE way_ids IS NOT NULL"
    );

    let exec_sql = match scope {
        FetchScope::Full => format!(
            "BEGIN;
             SET LOCAL work_mem = '256MB';
             {sql};
             COMMIT;"
        ),
        FetchScope::Delta => sql,
    };

    sqlx::raw_sql(AssertSqlSafe(exec_sql))
        .execute(&mut **conn)
        .await
        .context("materializing tmp_substation_class")?;
    sqlx::raw_sql(
        "CREATE UNIQUE INDEX ON tmp_substation_class (osm_type, osm_id);
         CREATE INDEX ON tmp_substation_class USING gist (geom);
         ANALYZE tmp_substation_class;",
    )
    .execute(&mut **conn)
    .await
    .context("indexing tmp_substation_class")?;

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
            .to_string()
    } else {
        format!(
            "SELECT {} AS nid, barrier_kind
             FROM tmp_barrier_pts
             WHERE osm_type = 'N' AND is_barrier",
            coord_hash_sql("geom")
        )
    };
    for r in sqlx::query(AssertSqlSafe(explicit_sql))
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

    // Apply `OpaqueConverterYard` node-blocking consistently across ALL `(Converter, Coarse)`
    // substations (both explicit and inferred).
    let conv_poly_nodes: Vec<i64> = if has_slim_ways {
        sqlx::query_scalar(
            "SELECT pt.osm_id
             FROM tmp_substation_class cp
             JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
             WHERE cp.role = 'converter' AND cp.detail = 'coarse'
               AND pt.osm_type = 'N'
             UNION
             SELECT w.nodes[(dp).path[1]]
             FROM tmp_substation_class cp
             JOIN power_line l
               ON l.kind IN ('line', 'cable')
              AND NOT l.is_dc AND NOT l.disused AND NOT l.construction
              AND NOT l.normally_open AND lower(trim(COALESCE(l.transmission_system, ''))) <> 'switchable'
              AND l.max_voltage >= $1 AND ST_Intersects(cp.geom, l.geom)
             JOIN planet_osm_ways w ON w.id = l.osm_id
             CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
             WHERE cp.role = 'converter' AND cp.detail = 'coarse'
               AND ST_Intersects(cp.geom, (dp).geom)
               AND w.nodes[(dp).path[1]] IS NOT NULL",
        )
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching opaque converter polygon barrier node IDs")?
    } else {
        let hash_pt = coord_hash_sql("pt.geom");
        let sql = format!(
            "SELECT {hash_pt}
             FROM tmp_substation_class cp
             JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
             WHERE cp.role = 'converter' AND cp.detail = 'coarse'
               AND pt.osm_type = 'N'"
        );
        sqlx::query_scalar(AssertSqlSafe(sql))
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
        "SELECT osm_id FROM tmp_barrier_pts WHERE is_crossing".to_string()
    } else {
        format!(
            "SELECT {} FROM tmp_barrier_pts WHERE is_crossing",
            coord_hash_sql("geom")
        )
    };
    let crossing_nodes: HashSet<i64> = sqlx::query_scalar(AssertSqlSafe(crossing_sql))
        .fetch_all(&mut **conn)
        .await
        .context("fetching line_management=cross node IDs")?
        .into_iter()
        .collect();

    Ok((blocked_nodes, crossing_nodes))
}

async fn fetch_substations(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<Vec<SubstationInput>> {
    let sub_rows = sqlx::query(
        "SELECT
             sc.osm_type::text AS osm_type,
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
             sc.role,
             sc.detail,
             sc.note,
             sc.way_ids,
             sc.way_is_start
         FROM tmp_substation_class sc
         LEFT JOIN power_point pt
           ON pt.osm_type = sc.osm_type AND pt.osm_id = sc.osm_id",
    )
    .fetch_all(&mut **conn)
    .await
    .context("fetching classified substations")?;

    let mut substations = Vec::with_capacity(sub_rows.len());
    for r in sub_rows {
        let osm_type_str: String = r.get("osm_type");
        let Some(osm_type) = osm_type_str.chars().next() else {
            continue;
        };
        let role = match r.get::<&str, _>("role") {
            "converter" => SubstationRole::Converter,
            "transition" => SubstationRole::Transition,
            _ => SubstationRole::Standard,
        };
        let detail = match r.get::<&str, _>("detail") {
            "detailed" => SubstationDetail::Detailed,
            _ => SubstationDetail::Coarse,
        };
        let note = match r.get::<Option<&str>, _>("note") {
            Some("internal_wiring") => Some(SubstationSolverNote::InternalWiring),
            Some("barriers_present") => Some(SubstationSolverNote::BarriersPresent),
            Some("internal_wiring_with_barriers") => {
                Some(SubstationSolverNote::InternalWiringWithBarriers)
            }
            Some("inferred_converter") => Some(SubstationSolverNote::InferredConverter),
            _ => None,
        };
        let way_ids: Vec<i64> = r.get("way_ids");
        let way_is_start: Vec<bool> = r.get("way_is_start");
        let lat: f64 = r.get::<Option<f64>, _>("lat").unwrap_or(0.0);
        let lon: f64 = r.get::<Option<f64>, _>("lon").unwrap_or(0.0);
        substations.push(SubstationInput {
            osm_type,
            osm_id: r.get("osm_id"),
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
            note,
            way_ends: way_ids
                .into_iter()
                .zip(way_is_start)
                .map(|(w, s)| (w, Some(s)))
                .collect(),
        });
    }

    Ok(substations)
}

async fn fetch_lines(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_slim_ways: bool,
) -> Result<(Vec<LineInput>, u128, u128)> {
    let lines_start = Instant::now();
    let way_scope_join = match scope {
        FetchScope::Full => "",
        FetchScope::Delta => "JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id",
    };
    let (nodes_expr, slim_join) = if has_slim_ways {
        (
            "w.nodes".to_string(),
            "LEFT JOIN planet_osm_ways w ON w.id = fl.osm_id",
        )
    } else {
        (
            format!(
                "ARRAY[{}, {}] AS nodes",
                coord_hash_sql("ST_StartPoint(fl.geom)"),
                coord_hash_sql("ST_EndPoint(fl.geom)"),
            ),
            "",
        )
    };

    // Pre-filter candidate lines before spatial joins and defer `planet_osm_ways`
    // lookups to the exact surviving lines.
    let sql = format!(
        "WITH candidate_lines AS (
             SELECT
                 l.osm_id, l.voltages, l.max_voltage, l.voltage_pretty, l.frequency,
                 l.is_dc, l.normally_open, l.transmission_system, l.line_subtype,
                 l.operator, l.geom
             FROM power_line l
             {way_scope_join}
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.disused AND NOT l.construction
               AND (
                   l.max_voltage >= $1
                   OR (NOT l.is_dc AND COALESCE(l.line_subtype, '') IN ('busbar', 'bay'))
                   OR (l.is_dc AND EXISTS (
                       SELECT 1 FROM tmp_mapped_circuit_ways mcw
                       WHERE mcw.osm_id = l.osm_id AND mcw.is_dc
                   ))
               )
         ),
         filtered_lines AS (
             SELECT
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
                 l.geom,
                 COALESCE(fs.sub_type, cs.sub_type) AS sub_type,
                 COALESCE(fs.sub_id, cs.sub_id) AS sub_id
             FROM candidate_lines l
             LEFT JOIN LATERAL (
                 SELECT f.osm_type::text AS sub_type, f.osm_id AS sub_id
                 FROM tmp_substation_class f
                 WHERE NOT l.is_dc
                   AND f.detail = 'detailed' AND f.role <> 'transition'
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
                 ORDER BY ST_Covers(f.geom, l.geom) DESC, f.area ASC
                 LIMIT 1
             ) fs ON true
             LEFT JOIN LATERAL (
                 SELECT c.osm_type::text AS sub_type, c.osm_id AS sub_id
                 FROM tmp_substation_class c
                 WHERE fs.sub_id IS NULL
                   AND NOT l.is_dc
                   AND c.role = 'standard' AND c.detail = 'coarse'
                   AND ST_Covers(c.geom, l.geom)
                 ORDER BY c.area ASC
                 LIMIT 1
             ) cs ON true
             WHERE (
                 l.max_voltage >= $1
                 OR (NOT l.is_dc AND COALESCE(l.line_subtype, '') IN ('busbar', 'bay') AND fs.sub_id IS NOT NULL)
                 OR (l.is_dc AND EXISTS (
                     SELECT 1 FROM tmp_mapped_circuit_ways mcw
                     WHERE mcw.osm_id = l.osm_id AND mcw.is_dc
                 ))
             )
               AND (
                   l.is_dc
                   OR EXISTS (
                       SELECT 1 FROM tmp_mapped_circuit_ways mcw
                       WHERE mcw.osm_id = l.osm_id AND NOT mcw.is_dc
                   )
                   OR NOT EXISTS (
                       SELECT 1 FROM tmp_substation_class cp
                       WHERE cp.role = 'converter' AND cp.detail = 'coarse'
                         AND ST_Intersects(cp.geom, l.geom)
                         AND (ST_Covers(cp.geom, l.geom) OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay'))
                   )
               )
         )
         SELECT
             fl.osm_id,
             fl.voltages,
             fl.max_voltage,
             fl.voltage_pretty,
             fl.frequency,
             fl.is_dc,
             fl.normally_open,
             fl.is_switchable,
             fl.line_subtype,
             fl.operator,
             ST_Length(fl.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(fl.geom), 4326)))) / 1000.0 AS length_km,
             ST_X(ST_Transform(ST_PointOnSurface(fl.geom), 4326)) AS lon,
             ST_Y(ST_Transform(ST_PointOnSurface(fl.geom), 4326)) AS lat,
             ST_XMin(ST_Transform(ST_Envelope(fl.geom), 4326)) AS west,
             ST_YMin(ST_Transform(ST_Envelope(fl.geom), 4326)) AS south,
             ST_XMax(ST_Transform(ST_Envelope(fl.geom), 4326)) AS east,
             ST_YMax(ST_Transform(ST_Envelope(fl.geom), 4326)) AS north,
             {nodes_expr},
             fl.sub_type,
             fl.sub_id
         FROM filtered_lines fl
         {slim_join}"
    );

    let line_rows = sqlx::query(AssertSqlSafe(sql))
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching AC/DC bulk and substation internal lines")?;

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

    let lines_ms = lines_start.elapsed().as_millis();
    let spans_start = Instant::now();
    if has_slim_ways && !lines.is_empty() {
        // Islands-and-gaps decomposition of every contiguous covered vertex run `[first_in..=last_in]`
        // along unsplit bulk AC ways intersecting a detailed non-transition substation.
        let span_sql = format!(
            "WITH candidates AS (
                 SELECT l.osm_id, f.osm_type, f.osm_id AS sub_id,
                        l.geom, f.geom AS sub_geom,
                        ST_NPoints(l.geom) AS npts
                 FROM tmp_substation_class f
                 JOIN power_line l
                   ON l.kind IN ('line', 'cable')
                  AND NOT l.is_dc AND NOT l.disused AND NOT l.construction
                  AND l.max_voltage >= $1
                  AND COALESCE(l.line_subtype, '') NOT IN ('busbar', 'bay')
                  AND ST_Intersects(f.geom, l.geom)
                  AND NOT ST_Covers(f.geom, l.geom)
                 {way_scope_join}
                 WHERE f.detail = 'detailed' AND f.role <> 'transition'
                   AND ST_NPoints(l.geom) >= 3
                   AND NOT (
                       ST_Covers(f.geom, ST_StartPoint(l.geom))
                       AND ST_Covers(f.geom, ST_EndPoint(l.geom))
                       AND ST_Covers(f.hull_geom, l.geom)
                   )
                   AND (
                       (ST_Covers(f.geom, ST_StartPoint(l.geom)) AND ST_Covers(f.geom, ST_PointN(l.geom, 2)))
                       OR (ST_Covers(f.geom, ST_EndPoint(l.geom)) AND ST_Covers(f.geom, ST_PointN(l.geom, ST_NPoints(l.geom) - 1)))
                       OR (NOT ST_Covers(f.geom, ST_StartPoint(l.geom)) AND NOT ST_Covers(f.geom, ST_EndPoint(l.geom)))
                   )
             ),
             covered_pts AS (
                 SELECT c.osm_id, c.osm_type, c.sub_id, c.npts,
                        (dp).path[1] AS pt_idx,
                        (dp).path[1] - row_number() OVER (
                            PARTITION BY c.osm_id, c.osm_type, c.sub_id
                            ORDER BY (dp).path[1]
                        ) AS grp
                 FROM candidates c
                 CROSS JOIN LATERAL ST_DumpPoints(c.geom) AS dp
                 WHERE (dp).geom && c.sub_geom
                   AND ST_Covers(c.sub_geom, (dp).geom)
             ),
             spans AS (
                 SELECT osm_id, osm_type, sub_id, npts,
                        min(pt_idx) AS first_in,
                        max(pt_idx) AS last_in
                 FROM covered_pts
                 GROUP BY osm_id, osm_type, sub_id, npts, grp
                 HAVING max(pt_idx) > min(pt_idx)
             )
             SELECT s.osm_id, s.osm_type::text AS sub_type, s.sub_id, s.first_in, s.last_in,
                    EXISTS (
                        SELECT 1
                        FROM power_point pt
                        WHERE pt.osm_type = 'N'
                          AND pt.kind IN ('switch', 'transformer', 'compensator')
                          AND NOT pt.disused AND NOT pt.construction
                          AND pt.geom && f.geom
                          AND pt.osm_id = ANY(w.nodes[GREATEST(s.first_in, 2):LEAST(s.last_in, s.npts - 1)])
                    ) AS has_interior_equip
             FROM spans s
             JOIN tmp_substation_class f
               ON f.osm_type = s.osm_type AND f.osm_id = s.sub_id
             JOIN planet_osm_ways w ON w.id = s.osm_id
             WHERE NOT (s.first_in = 1 AND s.last_in >= s.npts)"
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

    let spans_ms = spans_start.elapsed().as_millis();
    Ok((lines, lines_ms, spans_ms))
}

async fn fetch_mapped_circuits(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_circuits: bool,
) -> Result<Vec<MappedCircuitInput>> {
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
             WHERE c.kind IN ('circuit', 'route')
               AND NOT c.disused AND NOT c.construction
         ),
         expanded_ways AS (
             SELECT circuit_id, mid AS way_id
             FROM direct_members
             WHERE mtype = 'w'
               AND role NOT IN ({EXCLUDED_CIRCUIT_MEMBER_ROLES})
             UNION
             SELECT dm.circuit_id, (cm->>'id')::bigint AS way_id
             FROM direct_members dm
             JOIN power_circuit child ON child.osm_id = dm.mid
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(child.members, '[]'::jsonb)) AS cm
             WHERE dm.mtype = 'r'
               AND dm.role NOT IN ({EXCLUDED_CIRCUIT_MEMBER_ROLES})
               AND cm->>'type' = 'w'
               AND COALESCE(lower(trim(cm->>'role')), '') NOT IN ({EXCLUDED_CIRCUIT_MEMBER_ROLES})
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
             pc.osm_id, pc.normally_open, pc.transmission_system,
             pc.max_voltage, pc.voltage_pretty, pc.frequency, pc.is_dc,
             COALESCE(wa.way_ids, pc.way_ids, ARRAY[]::bigint[]) AS way_ids,
             COALESCE(sa.sub_refs, ARRAY[]::text[]) AS sub_refs,
             COALESCE(sa.sub_names, ARRAY[]::text[]) AS sub_names
         FROM power_circuit pc
         {scope_join_pc}
         LEFT JOIN way_agg wa ON wa.circuit_id = pc.osm_id
         LEFT JOIN sub_agg sa ON sa.circuit_id = pc.osm_id
         WHERE pc.kind IN ('circuit', 'route')
           AND NOT pc.disused AND NOT pc.construction
         {non_empty_filter}"
    );

    let rows = sqlx::query(AssertSqlSafe(sql))
        .fetch_all(&mut **conn)
        .await
        .context("fetching power_circuit relations")?;

    let mut mapped_circuits = Vec::with_capacity(rows.len());
    for r in rows {
        let freq_raw: Option<String> = r.get("frequency");
        let parsed_freq = classify_frequency(freq_raw.as_deref());
        let is_dc = r.get::<bool, _>("is_dc") || parsed_freq == LineFreq::Dc;
        let freq = if is_dc { LineFreq::Dc } else { parsed_freq };
        let tagged_open: bool = r.get("normally_open");
        let ts_switchable = r
            .get::<Option<&str>, _>("transmission_system")
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case("switchable"));
        let sub_ref_strs: Vec<String> = r.get("sub_refs");
        mapped_circuits.push(MappedCircuitInput {
            osm_id: r.get("osm_id"),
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
