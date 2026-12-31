use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{Acquire, AssertSqlSafe, Row};
use tracing::{debug, info};

use super::seeds::{CORE_MIN_VOLTAGE, LineFreq, classify_frequency};
use super::types::*;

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

/// Active (non-disused, non-construction) `power_line` predicate on table alias `l`.
pub(crate) const ACTIVE_LINE_PRED: &str = "l.kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND NOT l.disused AND NOT l.construction";

/// Switchable transmission-system predicate on table alias `l`.
pub(crate) const SWITCHABLE_PRED: &str =
    "lower(trim(COALESCE(l.transmission_system, ''))) = 'switchable'";

/// Active `power_circuit` relation predicate on table alias `c`.
const ACTIVE_CIRCUIT_PRED: &str =
    "c.kind IN ('circuit', 'route') AND NOT c.disused AND NOT c.construction";

/// Non-line roles in `power=circuit` / `route=power` relations (substations, plants, equipment).
pub(crate) const NON_LINE_CIRCUIT_MEMBER_ROLES: &str = "\
    'substation', 'sub_station', 'endpoint', 'plant', 'generator', \
    'transformer', 'converter', 'switch', 'portal'";

/// Member roles in `power=circuit` / `route=power` relations that identify non-line features
/// (substations, plants, equipment, or inactive/historic ways) and are excluded from member way lists.
pub(crate) const EXCLUDED_CIRCUIT_MEMBER_ROLES: &str = "\
    'substation', 'sub_station', 'endpoint', 'plant', 'generator', \
    'transformer', 'converter', 'switch', 'portal', \
    'historic', 'disused', 'abandoned', 'proposed', 'construction'";

/// Fail fast unless `planet_osm_ways` exists (`osm2pgsql --slim`).
pub(crate) async fn ensure_slim_ways(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<()> {
    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .context("checking planet_osm_ways")?;
    anyhow::ensure!(
        has_slim_ways,
        "planet_osm_ways table is missing; osm2pgsql --slim is required for circuit and grid solving"
    );
    Ok(())
}

/// Build a SQL query returning distinct `(circuit_id, way_id, is_dc)` pairs for
/// `power_circuit` rows matching `source_from_where` (alias `c`), expanding both
/// direct `type='w'` members and 1-level child `type='r'` circuit relations (falling
/// back to `way_ids` when `members` is empty).
pub(crate) fn expanded_circuit_ways_sql(source_from_where: &str, excluded_roles: &str) -> String {
    format!(
        "WITH src AS (
             SELECT c.osm_id AS circuit_id, c.is_dc, c.members, c.way_ids
             FROM power_circuit c
             {source_from_where}
         ),
         direct_members AS (
             SELECT
                 s.circuit_id,
                 s.is_dc,
                 m->>'type' AS mtype,
                 (m->>'id')::bigint AS mid,
                 COALESCE(lower(trim(m->>'role')), '') AS role
             FROM src s
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(s.members, '[]'::jsonb)) AS m
         )
         SELECT DISTINCT circuit_id, way_id, is_dc
         FROM (
             SELECT circuit_id, mid AS way_id, is_dc
             FROM direct_members
             WHERE mtype = 'w'
               AND role NOT IN ({excluded_roles})
             UNION ALL
             SELECT dm.circuit_id, (cm->>'id')::bigint AS way_id, dm.is_dc
             FROM direct_members dm
             JOIN power_circuit child ON child.osm_id = dm.mid
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(child.members, '[]'::jsonb)) AS cm
             WHERE dm.mtype = 'r'
               AND dm.role NOT IN ({excluded_roles})
               AND cm->>'type' = 'w'
               AND COALESCE(lower(trim(cm->>'role')), '') NOT IN ({excluded_roles})
             UNION ALL
             SELECT dm.circuit_id, unnest(child.way_ids) AS way_id, dm.is_dc
             FROM direct_members dm
             JOIN power_circuit child ON child.osm_id = dm.mid
             WHERE dm.mtype = 'r'
               AND dm.role NOT IN ({excluded_roles})
               AND COALESCE(jsonb_array_length(child.members), 0) = 0
             UNION ALL
             SELECT s.circuit_id, unnest(s.way_ids) AS way_id, s.is_dc
             FROM src s
             WHERE COALESCE(jsonb_array_length(s.members), 0) = 0
         ) expanded_raw
         WHERE way_id IS NOT NULL"
    )
}

/// Build a SQL query returning distinct parent `power_circuit.osm_id`s that reference any
/// relation ID in `{child_table}.{child_col}` as an active `type='r'` member.
pub(crate) fn parent_circuits_of_sql(
    child_table: &str,
    child_col: &str,
    excluded_roles: &str,
) -> String {
    format!(
        "SELECT DISTINCT p.osm_id
         FROM {child_table} ch
         JOIN power_circuit p
           ON p.members @> '[{{\"type\": \"r\"}}]'::jsonb
          AND p.members @> jsonb_build_array(jsonb_build_object('type', 'r', 'id', ch.{child_col}))
         WHERE EXISTS (
             SELECT 1
             FROM jsonb_array_elements(p.members) AS m
             WHERE m->>'type' = 'r'
               AND (m->>'id')::bigint = ch.{child_col}
               AND COALESCE(lower(trim(m->>'role')), '') NOT IN ({excluded_roles})
         )"
    )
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

    ensure_slim_ways(conn).await?;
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
    materialize_barriers(conn, scope).await?;
    let barriers_ms = t.elapsed().as_millis();

    let t = Instant::now();
    materialize_substation_classification(conn, scope).await?;
    let sub_class_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let (blocked_nodes, crossing_nodes) = fetch_barrier_and_crossing_nodes(conn).await?;
    let barrier_nodes_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let substations = fetch_substations(conn).await?;
    let subs_ms = t.elapsed().as_millis();

    let (lines, lines_ms, spans_ms) = fetch_lines(conn, scope).await?;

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
        "DROP TABLE IF EXISTS tmp_mapped_circuit_expanded, tmp_mapped_circuit_ways,
                              tmp_barrier_pts, tmp_conv_barrier_nodes, tmp_open_lines,
                              tmp_substation_class;",
    )
    .execute(&mut **conn)
    .await
    .context("dropping fetch scratch temp tables")?;
    Ok(())
}

/// Materializes expanded `(circuit_id, way_id, is_dc)` pairs for active `power_circuit`
/// relations (including 1-level nested child circuit relations, falling back to `c.way_ids`
/// only when `c.members` is empty) once into `tmp_mapped_circuit_expanded`, and derives
/// `tmp_mapped_circuit_ways` from it so line fetching, substation classification, and
/// mapped-circuit loading share one authoritative way-expansion definition.
async fn materialize_mapped_circuit_ways(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
    has_circuits: bool,
) -> Result<()> {
    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_mapped_circuit_expanded (
             circuit_id bigint NOT NULL,
             way_id bigint NOT NULL,
             is_dc boolean NOT NULL
         );
         CREATE TEMP TABLE tmp_mapped_circuit_ways (
             osm_id bigint PRIMARY KEY,
             is_dc boolean NOT NULL
         );",
    )
    .execute(&mut **conn)
    .await
    .context("creating mapped circuit temp tables")?;

    if !has_circuits {
        return Ok(());
    }

    let source_from_where = match scope {
        FetchScope::Full => format!("WHERE {ACTIVE_CIRCUIT_PRED}"),
        FetchScope::Delta => format!(
            "JOIN tmp_delta_scope_mapped sm ON sm.osm_id = c.osm_id
             WHERE {ACTIVE_CIRCUIT_PRED}"
        ),
    };
    let expanded_sql = expanded_circuit_ways_sql(&source_from_where, EXCLUDED_CIRCUIT_MEMBER_ROLES);

    let sql = format!(
        "INSERT INTO tmp_mapped_circuit_expanded (circuit_id, way_id, is_dc)
         {expanded_sql};
         CREATE INDEX ON tmp_mapped_circuit_expanded (circuit_id);
         ANALYZE tmp_mapped_circuit_expanded;

         INSERT INTO tmp_mapped_circuit_ways (osm_id, is_dc)
         SELECT way_id, bool_or(is_dc)
         FROM tmp_mapped_circuit_expanded
         GROUP BY way_id
         ON CONFLICT DO NOTHING;
         ANALYZE tmp_mapped_circuit_ways;"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut **conn)
        .await
        .context("materializing tmp_mapped_circuit_expanded and tmp_mapped_circuit_ways")?;
    Ok(())
}

/// Exact barrier + crossing point predicate matching the partial GiST index
/// `power_point_barriers_idx` (`sql/01_indexes.sql`).
const BARRIER_POINT_PREDICATE: &str = "\
    p.kind = 'converter' \
    OR (p.kind = 'transformer' AND lower(trim(COALESCE(p.transformer, ''))) = 'variable_frequency') \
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
                 WHEN p.kind = 'converter'
                   OR (p.kind = 'transformer' AND lower(trim(COALESCE(p.transformer, ''))) = 'variable_frequency')
                     THEN 'converter'
                 WHEN p.osm_type = 'N' AND p.normally_open AND p.kind = 'switch' THEN 'switch'
                 WHEN p.osm_type = 'N' AND lower(trim(COALESCE(p.jumper, ''))) = 'no' THEN 'jumper_no'
                 ELSE NULL
             END AS barrier_kind,
             (
                 p.kind = 'converter'
                 OR (p.kind = 'transformer' AND lower(trim(COALESCE(p.transformer, ''))) = 'variable_frequency')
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

    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_conv_barrier_nodes AS
         SELECT c.osm_id AS nid, c.geom
         FROM tmp_barrier_pts c
         WHERE c.barrier_kind = 'converter' AND c.osm_type = 'N'
         UNION
         SELECT unnest(w.nodes) AS nid, c.geom
         FROM tmp_barrier_pts c
         JOIN planet_osm_ways w ON w.id = c.osm_id
         WHERE c.barrier_kind = 'converter' AND c.osm_type = 'W';
         CREATE INDEX ON tmp_conv_barrier_nodes USING gist (geom);
         ANALYZE tmp_conv_barrier_nodes;",
    )
    .execute(&mut **conn)
    .await
    .context("materializing tmp_conv_barrier_nodes")?;

    Ok(())
}

/// Computes ONE authoritative classification table (`tmp_substation_class`) for every
/// active non-traction substation touching at least one bulk AC or bulk DC line.
async fn materialize_substation_classification(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    scope: FetchScope,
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
    let wired_converter_expr = "s.is_explicit_converter AND EXISTS (
         SELECT 1
         FROM tmp_conv_barrier_nodes cn
         JOIN power_line l
           ON ST_Intersects(s.geom, l.geom) AND NOT l.disused AND NOT l.construction
         JOIN planet_osm_ways w ON w.id = l.osm_id
         WHERE ST_Intersects(s.geom, cn.geom) AND cn.nid = ANY(w.nodes)
     )";

    // In Full mode, `bulk_endpoints` already contains every bulk DC endpoint,
    // avoiding a duplicate scan of `power_line`.
    let dc_sub_candidates_cte = match scope {
        FetchScope::Full => format!(
            "dc_sub_candidates AS MATERIALIZED (
                 SELECT DISTINCT poly.osm_type, poly.osm_id
                 FROM bulk_endpoints dc
                 JOIN power_polygon poly
                   ON poly.kind = 'substation'
                  AND NOT poly.disused AND NOT poly.construction
                  AND NOT power_substation_has_any(poly.substation, ARRAY['transition', 'traction', 'converter'])
                  AND ST_DWithin(poly.geom, dc.pt, {SUB_WIDE_TOL_M})
                 WHERE dc.is_dc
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
                       LEFT JOIN tmp_mapped_circuit_ways mcw ON mcw.osm_id = l.osm_id
                       WHERE {ACTIVE_LINE_PRED} AND l.is_dc
                         AND (l.max_voltage >= {CORE_MIN_VOLTAGE} OR mcw.is_dc IS TRUE)
                         AND ST_DWithin(poly.geom, l.geom, {SUB_WIDE_TOL_M})
                         AND (
                             ST_DWithin(poly.geom, ST_StartPoint(l.geom), {SUB_WIDE_TOL_M})
                             OR ST_DWithin(poly.geom, ST_EndPoint(l.geom), {SUB_WIDE_TOL_M})
                         )
                   )
             )"
        ),
    };

    // In Full mode, materialize the tiny set of open/switchable lines into an indexed
    // temp table so `sub_features` doesn't probe the full `power_line` GiST index per substation.
    let open_lines_exists_expr = match scope {
        FetchScope::Full => {
            let open_sql = format!(
                "CREATE TEMP TABLE tmp_open_lines AS
                 SELECT l.geom
                 FROM power_line l
                 WHERE {ACTIVE_LINE_PRED}
                   AND (l.normally_open OR {SWITCHABLE_PRED});
                 CREATE INDEX ON tmp_open_lines USING gist (geom);
                 ANALYZE tmp_open_lines;"
            );
            sqlx::raw_sql(AssertSqlSafe(open_sql))
                .execute(&mut **conn)
                .await
                .context("materializing tmp_open_lines")?;
            "EXISTS (SELECT 1 FROM tmp_open_lines b WHERE ST_Intersects(s.geom, b.geom))"
                .to_string()
        }
        FetchScope::Delta => format!(
            "EXISTS (
                 SELECT 1 FROM power_line l
                 WHERE {ACTIVE_LINE_PRED}
                   AND (l.normally_open OR {SWITCHABLE_PRED})
                   AND ST_Intersects(s.geom, l.geom)
             )"
        ),
    };

    let sql = format!(
        "CREATE TEMP TABLE tmp_substation_class AS
         WITH scoped_bulk_lines AS (
             SELECT l.osm_id, l.is_dc, l.geom
             FROM power_line l
             {way_scope_join}
             LEFT JOIN tmp_mapped_circuit_ways mcw ON mcw.osm_id = l.osm_id
             WHERE {ACTIVE_LINE_PRED}
               AND (l.max_voltage >= {CORE_MIN_VOLTAGE} OR (l.is_dc AND mcw.is_dc IS TRUE))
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
                         SELECT 1 FROM power_line l
                         WHERE {ACTIVE_LINE_PRED} AND NOT l.is_dc
                           AND ST_Intersects(s.geom, l.geom)
                           AND COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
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
                                 SELECT 1 FROM power_line l
                                 WHERE {ACTIVE_LINE_PRED} AND NOT l.is_dc
                                   AND l.max_voltage >= {CORE_MIN_VOLTAGE}
                                   AND ST_Covers(s.geom, l.geom)
                                 LIMIT 3
                             ) cov
                         ) >= 3
                     )
                 ) AS has_internal_wiring,
                 (
                     {open_lines_exists_expr}
                     OR EXISTS (
                         SELECT 1 FROM tmp_barrier_pts bp
                         WHERE bp.is_barrier AND ST_Intersects(s.geom, bp.geom)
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
                         SELECT 1 FROM power_line l
                         WHERE {ACTIVE_LINE_PRED} AND NOT l.is_dc
                           AND l.max_voltage >= {CORE_MIN_VOLTAGE}
                           AND ST_DWithin(sf.geom, l.geom, {SUB_WIDE_TOL_M})
                           AND (ST_DWithin(sf.geom, ST_StartPoint(l.geom), {SUB_WIDE_TOL_M})
                                OR ST_DWithin(sf.geom, ST_EndPoint(l.geom), {SUB_WIDE_TOL_M}))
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
                     WHEN d.can_be_detailed AND (sr.has_internal_wiring OR sr.has_barriers)
                         THEN 'detailed'
                     ELSE 'coarse'
                 END AS detail,
                 CASE
                     WHEN sr.is_inferred_converter THEN 'inferred_converter'
                     WHEN NOT d.can_be_detailed THEN NULL
                     WHEN sr.has_internal_wiring AND sr.has_barriers THEN 'internal_wiring_with_barriers'
                     WHEN sr.has_internal_wiring THEN 'internal_wiring'
                     WHEN sr.has_barriers THEN 'barriers_present'
                     ELSE NULL
                 END AS note,
                 CASE
                     WHEN NOT sr.is_transition
                      AND d.can_be_detailed
                      AND (sr.has_internal_wiring OR sr.has_barriers)
                      AND sr.inner_way_ids IS NOT NULL
                         THEN sr.inner_way_ids
                     WHEN sr.is_transition OR sr.is_explicit_converter OR sr.is_inferred_converter
                         THEN sr.wide_way_ids
                     ELSE sr.std_way_ids
                 END AS way_ids,
                 CASE
                     WHEN NOT sr.is_transition
                      AND d.can_be_detailed
                      AND (sr.has_internal_wiring OR sr.has_barriers)
                      AND sr.inner_way_ids IS NOT NULL
                         THEN sr.inner_way_is_start
                     WHEN sr.is_transition OR sr.is_explicit_converter OR sr.is_inferred_converter
                         THEN sr.wide_way_is_start
                     ELSE sr.std_way_is_start
                 END AS way_is_start
             FROM sub_resolved sr
             CROSS JOIN LATERAL (
                 SELECT (
                     sr.is_transition
                     OR (NOT sr.is_inferred_converter AND (NOT sr.is_explicit_converter OR sr.has_wired_converter))
                 ) AS can_be_detailed
             ) d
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

    match scope {
        FetchScope::Full => {
            let mut tx = conn
                .begin()
                .await
                .context("begin materialize tmp_substation_class")?;
            sqlx::raw_sql("SET LOCAL work_mem = '256MB'")
                .execute(&mut *tx)
                .await
                .context("setting work_mem for tmp_substation_class")?;
            sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&mut *tx)
                .await
                .context("materializing tmp_substation_class")?;
            tx.commit()
                .await
                .context("commit materialize tmp_substation_class")?;
        }
        FetchScope::Delta => {
            sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&mut **conn)
                .await
                .context("materializing tmp_substation_class")?;
        }
    }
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
) -> Result<(HashMap<i64, BarrierKind>, HashSet<i64>)> {
    let mut blocked_nodes: HashMap<i64, BarrierKind> = HashMap::new();

    for r in sqlx::query(
        "SELECT osm_id AS nid, barrier_kind FROM tmp_barrier_pts WHERE osm_type = 'N' AND is_barrier
         UNION ALL
         SELECT nid, 'converter'::text AS barrier_kind FROM tmp_conv_barrier_nodes",
    )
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

    let conv_poly_sql = format!(
        "SELECT pt.osm_id
         FROM tmp_substation_class cp
         JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
         WHERE cp.role = 'converter' AND cp.detail = 'coarse'
           AND pt.osm_type = 'N'
         UNION
         SELECT w.nodes[(dp).path[1]]
         FROM tmp_substation_class cp
         JOIN power_line l
           ON {ACTIVE_LINE_PRED} AND NOT l.is_dc
          AND NOT l.normally_open AND NOT ({SWITCHABLE_PRED})
          AND l.max_voltage >= {CORE_MIN_VOLTAGE} AND ST_Intersects(cp.geom, l.geom)
         JOIN planet_osm_ways w ON w.id = l.osm_id
         CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
         WHERE cp.role = 'converter' AND cp.detail = 'coarse'
           AND ST_Intersects(cp.geom, (dp).geom)
           AND w.nodes[(dp).path[1]] IS NOT NULL"
    );
    let conv_poly_nodes: Vec<i64> = sqlx::query_scalar(AssertSqlSafe(conv_poly_sql))
        .fetch_all(&mut **conn)
        .await
        .context("fetching opaque converter polygon barrier node IDs")?;
    for nid in conv_poly_nodes {
        blocked_nodes
            .entry(nid)
            .or_insert(BarrierKind::OpaqueConverterYard);
    }

    let crossing_nodes: HashSet<i64> =
        sqlx::query_scalar("SELECT osm_id FROM tmp_barrier_pts WHERE is_crossing")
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
             COALESCE(NULLIF(btrim(pt.name), ''), NULLIF(btrim(pt.ref), '')) AS name,
             pt.max_voltage,
             pt.voltages,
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
        let Some(osm_type) = r.get::<String, _>("osm_type").chars().next() else {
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
            voltages: r.get::<Option<Vec<i32>>, _>("voltages").unwrap_or_default(),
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
) -> Result<(Vec<LineInput>, u128, u128)> {
    let lines_start = Instant::now();
    let way_scope_join = match scope {
        FetchScope::Full => "",
        FetchScope::Delta => "JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id",
    };

    let sql = format!(
        "WITH detailed_sub_covered_ids AS (
             SELECT DISTINCT l.osm_id
             FROM tmp_substation_class f
             JOIN power_line l
               ON {ACTIVE_LINE_PRED}
              AND NOT l.is_dc
              AND (l.max_voltage IS NULL OR l.max_voltage < $1)
              AND COALESCE(l.line_subtype, '') NOT IN ('busbar', 'bay')
              AND ST_Covers(f.geom, l.geom)
             {way_scope_join}
             WHERE f.detail = 'detailed' AND f.role <> 'transition'
         ),
         candidate_lines AS (
             SELECT
                 l.osm_id, l.voltages, l.max_voltage, l.frequency,
                 l.is_dc, l.normally_open, ({SWITCHABLE_PRED}) AS is_switchable,
                 l.line_subtype, l.geom, mcw.is_dc AS mapped_is_dc
             FROM power_line l
             {way_scope_join}
             LEFT JOIN tmp_mapped_circuit_ways mcw ON mcw.osm_id = l.osm_id
             WHERE {ACTIVE_LINE_PRED}
               AND (
                   l.max_voltage >= $1
                   OR (NOT l.is_dc AND COALESCE(l.line_subtype, '') IN ('busbar', 'bay'))
                   OR (l.is_dc AND mcw.is_dc IS TRUE)
               )
             UNION ALL
             SELECT
                 l.osm_id, l.voltages, l.max_voltage, l.frequency,
                 l.is_dc, l.normally_open, ({SWITCHABLE_PRED}) AS is_switchable,
                 l.line_subtype, l.geom, mcw.is_dc AS mapped_is_dc
             FROM detailed_sub_covered_ids dsl
             JOIN power_line l ON l.osm_id = dsl.osm_id
             LEFT JOIN tmp_mapped_circuit_ways mcw ON mcw.osm_id = l.osm_id
         ),
         filtered_lines AS (
             SELECT
                 l.osm_id,
                 l.voltages,
                 l.max_voltage,
                 l.frequency,
                 l.is_dc,
                 l.normally_open,
                 l.is_switchable,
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
                 OR (NOT l.is_dc AND fs.sub_id IS NOT NULL)
                 OR (l.is_dc AND l.mapped_is_dc IS TRUE)
             )
               AND (
                   l.is_dc
                   OR l.mapped_is_dc IS FALSE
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
             fl.frequency,
             fl.is_dc,
             fl.normally_open,
             fl.is_switchable,
             ST_Length(fl.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(fl.geom), 4326)))) / 1000.0 AS length_km,
             ST_X(ST_Transform(ST_PointOnSurface(fl.geom), 4326)) AS lon,
             ST_Y(ST_Transform(ST_PointOnSurface(fl.geom), 4326)) AS lat,
             ST_XMin(ST_Transform(ST_Envelope(fl.geom), 4326)) AS west,
             ST_YMin(ST_Transform(ST_Envelope(fl.geom), 4326)) AS south,
             ST_XMax(ST_Transform(ST_Envelope(fl.geom), 4326)) AS east,
             ST_YMax(ST_Transform(ST_Envelope(fl.geom), 4326)) AS north,
             w.nodes,
             fl.sub_type,
             fl.sub_id
         FROM filtered_lines fl
         LEFT JOIN planet_osm_ways w ON w.id = fl.osm_id"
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
        let parsed_freq = classify_frequency(freq_raw.as_deref());
        if matches!(parsed_freq, LineFreq::Traction | LineFreq::Mixed) {
            continue;
        }
        let freq = if r.get::<bool, _>("is_dc") {
            LineFreq::Dc
        } else {
            parsed_freq
        };
        let lat: f64 = r.get::<Option<f64>, _>("lat").unwrap_or(0.0);
        let lon: f64 = r.get::<Option<f64>, _>("lon").unwrap_or(0.0);
        let in_substation = if freq == LineFreq::Dc {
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
            freq,
            frequency_raw: freq_raw,
            non_bridging_reason: NonBridgingReason::from_osm_tags(
                r.get("normally_open"),
                r.get("is_switchable"),
            ),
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
    if !lines.is_empty() {
        let span_sql = format!(
            "WITH candidates AS (
                 SELECT l.osm_id, f.osm_type, f.osm_id AS sub_id,
                        l.geom, f.geom AS sub_geom,
                        ST_NPoints(l.geom) AS npts
                 FROM tmp_substation_class f
                 JOIN power_line l
                   ON {ACTIVE_LINE_PRED} AND NOT l.is_dc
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
            if lines[li].in_substation.is_some() || lines[li].is_dc() || lines[li].nodes.len() < 3 {
                continue;
            }
            let Some(sub_type) = r.get::<String, _>("sub_type").chars().next() else {
                continue;
            };
            let first_in: i32 = r.get("first_in");
            let last_in: i32 = r.get("last_in");
            let start_idx = (first_in.max(1) as usize) - 1;
            let end_idx = ((last_in.max(1) as usize) - 1).min(lines[li].nodes.len() - 1);
            if end_idx > start_idx && !(start_idx == 0 && end_idx + 1 >= lines[li].nodes.len()) {
                lines[li].sub_spans.push(SubstationBoundarySpan {
                    sub_key: (sub_type, r.get("sub_id")),
                    start_idx,
                    end_idx,
                    has_interior_equip: r.get("has_interior_equip"),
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

    let (scope_join_c, non_empty_filter) = match scope {
        FetchScope::Full => (
            "",
            "AND (
                 COALESCE(array_length(wa.way_ids, 1), 0) > 0
                 OR COALESCE(array_length(sa.sub_refs, 1), 0) > 0
             )",
        ),
        FetchScope::Delta => ("JOIN tmp_delta_scope_mapped sm ON sm.osm_id = c.osm_id", ""),
    };

    let sql = format!(
        "WITH way_agg AS (
             SELECT circuit_id, array_agg(DISTINCT way_id ORDER BY way_id) AS way_ids
             FROM tmp_mapped_circuit_expanded
             GROUP BY circuit_id
         ),
         sub_members AS (
             SELECT
                 c.osm_id AS circuit_id,
                 m->>'type' AS mtype,
                 (m->>'id')::bigint AS mid
             FROM power_circuit c
             {scope_join_c}
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
             WHERE {ACTIVE_CIRCUIT_PRED}
               AND m->>'type' IN ('n', 'w', 'r')
               AND COALESCE(lower(trim(m->>'role')), '') IN ('substation', 'sub_station', 'endpoint')
         ),
         sub_agg AS (
             SELECT
                 dm.circuit_id,
                 array_agg(DISTINCT (CASE dm.mtype WHEN 'w' THEN 'W' ELSE 'R' END || dm.mid::text))
                     FILTER (WHERE dm.mtype IN ('w', 'r')) AS sub_refs,
                 array_agg(DISTINCT lbl.label ORDER BY lbl.label)
                     FILTER (WHERE lbl.label IS NOT NULL) AS sub_names
             FROM sub_members dm
             LEFT JOIN power_point pt
               ON pt.osm_type = (CASE dm.mtype WHEN 'n' THEN 'N' WHEN 'w' THEN 'W' ELSE 'R' END)::char(1)
              AND pt.osm_id = dm.mid
             CROSS JOIN LATERAL (
                 SELECT COALESCE(NULLIF(btrim(pt.name), ''), NULLIF(btrim(pt.ref), '')) AS label
             ) lbl
             GROUP BY dm.circuit_id
         )
         SELECT
             c.osm_id, c.normally_open, c.transmission_system,
             c.max_voltage, c.voltages, c.frequency, c.is_dc,
             COALESCE(wa.way_ids, ARRAY[]::bigint[]) AS way_ids,
             COALESCE(sa.sub_refs, ARRAY[]::text[]) AS sub_refs,
             COALESCE(sa.sub_names, ARRAY[]::text[]) AS sub_names
         FROM power_circuit c
         {scope_join_c}
         LEFT JOIN way_agg wa ON wa.circuit_id = c.osm_id
         LEFT JOIN sub_agg sa ON sa.circuit_id = c.osm_id
         WHERE {ACTIVE_CIRCUIT_PRED}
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
        let freq = if r.get::<bool, _>("is_dc") {
            LineFreq::Dc
        } else {
            parsed_freq
        };
        let ts_switchable = r
            .get::<Option<&str>, _>("transmission_system")
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case("switchable"));
        let sub_ref_strs: Vec<String> = r.get("sub_refs");
        mapped_circuits.push(MappedCircuitInput {
            osm_id: r.get("osm_id"),
            non_bridging_reason: NonBridgingReason::from_osm_tags(
                r.get("normally_open"),
                ts_switchable,
            ),
            max_voltage: r.get("max_voltage"),
            voltages: r.get::<Option<Vec<i32>>, _>("voltages").unwrap_or_default(),
            freq,
            frequency_raw: freq_raw,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_circuit_ways_and_parent_sql_cover_child_relations_and_fallbacks() {
        let expanded = expanded_circuit_ways_sql(
            "WHERE c.kind IN ('circuit', 'route')",
            EXCLUDED_CIRCUIT_MEMBER_ROLES,
        );
        assert!(expanded.contains("mtype = 'r'"));
        assert!(expanded.contains("JOIN power_circuit child ON child.osm_id = dm.mid"));
        assert!(expanded.contains("cm->>'type' = 'w'"));
        assert!(expanded.contains("unnest(child.way_ids)"));
        assert!(expanded.contains("unnest(s.way_ids)"));

        let parents = parent_circuits_of_sql(
            "tmp_delta_owned_mapped",
            "osm_id",
            EXCLUDED_CIRCUIT_MEMBER_ROLES,
        );
        assert!(parents.contains("p.members @> '[{\"type\": \"r\"}]'::jsonb"));
        assert!(parents.contains("jsonb_build_object('type', 'r', 'id', ch.osm_id)"));
    }
}
