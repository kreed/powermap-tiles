use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{Acquire, AssertSqlSafe, PgPool, Row};
use tracing::info;

use super::super::circuits::solve_circuits;
use super::super::fetch::{
    EXCLUDED_CIRCUIT_MEMBER_ROLES, FetchScope, ensure_slim_ways, expanded_circuit_ways_sql,
    fetch_circuit_graph_scoped, parent_circuits_of_sql,
};
use super::super::persist::{
    circuit_edges_agg_select_sql, circuit_summary_insert_sql, copy_and_materialize_split_lines,
    copy_solved_circuit_edges, copy_solved_circuit_members, copy_solved_circuits,
    copy_solved_substations, create_edges_agg_table_sql, create_split_staging_tables_sql,
    enrich_stage1_coordinates, reconcile_scoped_stage3, split_circuits_subquery_sql,
    upsert_solved_circuit_sql,
};
use super::super::seeds::{CORE_MIN_VOLTAGE, LineFreq, classify_frequency};
use super::super::solve::build_split_way_parts;
use super::super::types::*;
use super::super::with_grid_advisory_lock;

/// Maximum number of pending `power_grid_dirty` rows before skipping local
/// delta expansion and falling back directly to a full Stage 1 + Stage 2 pass.
pub const MAX_DELTA_DIRTY_ROWS: usize = 1_000;

/// Maximum number of ways pulled into a single Stage 1 delta neighborhood
/// before falling back to a full Stage 1 + Stage 2 reconciliation pass.
pub const MAX_DELTA_WAYS: usize = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaCircuitSummary {
    pub dirty_rows: usize,
    pub scope_ways: usize,
    pub scope_subs: usize,
    pub owned_circuits_before: usize,
    pub owned_circuits_after: usize,
    pub topology_changed: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaCircuitOutcome {
    NothingDirty,
    Locked,
    NeedsFullSolve { reason: &'static str },
    Applied(DeltaCircuitSummary),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CircuitTopoSig {
    pub circuit_id: i64,
    pub active_ac: bool,
    pub is_dc: bool,
    pub non_bridging: bool,
    pub freq: LineFreq,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct EdgeTopoSig {
    pub circuit_a: i64,
    pub circuit_b: i64,
    pub link_kind: CircuitLinkKind,
    pub via_osm_id: i64,
}

pub(crate) fn has_topology_changed(
    old_circuits: &[CircuitTopoSig],
    new_circuits: &[CircuitTopoSig],
    old_edges: &[EdgeTopoSig],
    new_edges: &[EdgeTopoSig],
) -> bool {
    let old_c: HashSet<&CircuitTopoSig> = old_circuits.iter().collect();
    let new_c: HashSet<&CircuitTopoSig> = new_circuits.iter().collect();
    if old_c != new_c {
        return true;
    }
    let old_e: HashSet<&EdgeTopoSig> = old_edges.iter().collect();
    let new_e: HashSet<&EdgeTopoSig> = new_edges.iter().collect();
    old_e != new_e
}

pub(crate) fn classify_owned_circuits(
    circuit_out: &CircuitSolveOutput,
    owned_ways: &HashSet<i64>,
    owned_subs: &HashSet<(char, i64)>,
    owned_mapped: &HashSet<i64>,
) -> HashSet<i64> {
    let mut owned = HashSet::new();
    for c in &circuit_out.circuits {
        let is_owned = match c.kind {
            SolvedCircuitKind::MappedCircuit => {
                owned_mapped.contains(&c.circuit_id)
                    || c.way_ids.iter().any(|w| owned_ways.contains(w))
            }
            SolvedCircuitKind::SyntheticCircuit => c.way_ids.iter().any(|w| owned_ways.contains(w)),
            SolvedCircuitKind::InternalPathDetailed | SolvedCircuitKind::InternalPathCoarse => c
                .substation_osm_type
                .zip(c.substation_osm_id)
                .is_some_and(|k| owned_subs.contains(&k)),
        };
        if is_owned {
            owned.insert(c.circuit_id);
        }
    }
    owned
}

/// Returns the number of pending dirty primitives waiting in `power_grid_dirty`.
pub async fn pending_dirty_count(pool: &PgPool) -> Result<u64> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_grid_dirty') IS NOT NULL")
            .fetch_one(pool)
            .await
            .context("checking power_grid_dirty existence")?;
    if !exists {
        return Ok(0);
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM power_grid_dirty")
        .fetch_one(pool)
        .await
        .context("counting rows in power_grid_dirty")?;
    Ok(count.max(0) as u64)
}

const DROP_DELTA_TEMP_TABLES_SQL: &str = "\
    DROP TABLE IF EXISTS tmp_delta_params, tmp_delta_dirty, tmp_delta_seed_ways, tmp_delta_seed_subs, \
                         tmp_delta_owned_ways, tmp_delta_owned_subs, tmp_delta_owned_mapped, \
                         tmp_delta_old_owned, tmp_delta_halo_cids, \
                         tmp_delta_walk_frontier, tmp_delta_walk_next, \
                         tmp_delta_scope_ways, tmp_delta_scope_subs, tmp_delta_scope_mapped, \
                         tmp_delta_new_circuit, tmp_delta_new_member, tmp_delta_new_edge, \
                         tmp_delta_new_substation, tmp_delta_split_raw, tmp_delta_split_stage;";

/// Execute a real-time Stage 1 delta pass for pending rows in `power_grid_dirty`.
pub async fn try_run_delta_circuit_pass(pool: &PgPool) -> Result<DeltaCircuitOutcome> {
    match with_grid_advisory_lock(pool, "Stage 1 delta pass", |conn| {
        Box::pin(run_delta_circuit_pass_locked(conn))
    })
    .await?
    {
        Some(outcome) => Ok(outcome),
        None => Ok(DeltaCircuitOutcome::Locked),
    }
}

async fn expand_delta_scope(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    delta_started_at: &str,
) -> Result<i64> {
    sqlx::raw_sql(DROP_DELTA_TEMP_TABLES_SQL)
        .execute(&mut **conn)
        .await?;

    sqlx::query(
        "CREATE TEMP TABLE tmp_delta_params AS
         SELECT $1::timestamptz AS started_at, $2::integer AS min_v",
    )
    .bind(delta_started_at)
    .bind(CORE_MIN_VOLTAGE)
    .execute(&mut **conn)
    .await
    .context("creating tmp_delta_params")?;

    let expanded_dirty_sql = expanded_circuit_ways_sql(
        "JOIN tmp_delta_dirty d ON d.table_kind = 'C' AND d.osm_id = c.osm_id",
        EXCLUDED_CIRCUIT_MEMBER_ROLES,
    );
    let seed_sql = format!(
        "CREATE TEMP TABLE tmp_delta_dirty AS
         SELECT table_kind, osm_type, osm_id, geom, way_ids
         FROM power_grid_dirty
         WHERE dirty_at <= (SELECT started_at FROM tmp_delta_params);

         CREATE TEMP TABLE tmp_delta_seed_ways (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_seed_ways (osm_id)
         SELECT osm_id FROM tmp_delta_dirty WHERE table_kind = 'L'
         UNION
         SELECT unnest(way_ids) FROM tmp_delta_dirty WHERE table_kind = 'C' AND way_ids IS NOT NULL
         UNION
         SELECT way_id FROM ({expanded_dirty_sql}) ew
         UNION
         SELECT l.osm_id
         FROM tmp_delta_dirty d
         JOIN power_line l
           ON d.table_kind IN ('G', 'P') AND d.geom IS NOT NULL AND ST_DWithin(l.geom, d.geom, 30)
          AND (
              (l.kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND (l.max_voltage >= (SELECT min_v FROM tmp_delta_params) OR l.is_dc))
              OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
          )
         UNION
         SELECT l.osm_id
         FROM tmp_delta_dirty d
         JOIN power_line l
           ON d.table_kind = 'G' AND d.geom IS NOT NULL
          AND l.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
          AND NOT l.disused AND NOT l.construction AND NOT l.is_dc
          AND l.geom && d.geom AND ST_Covers(d.geom, l.geom)
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_seed_subs (
             osm_type char(1) NOT NULL, osm_id bigint NOT NULL, PRIMARY KEY (osm_type, osm_id)
         );
         INSERT INTO tmp_delta_seed_subs (osm_type, osm_id)
         SELECT osm_type::char(1), osm_id FROM tmp_delta_dirty WHERE table_kind = 'G'
         UNION
         SELECT poly.osm_type, poly.osm_id
         FROM tmp_delta_dirty d
         JOIN power_polygon poly
           ON d.table_kind IN ('L', 'P') AND d.geom IS NOT NULL
          AND poly.kind = 'substation' AND NOT poly.disused AND NOT poly.construction
          AND ST_DWithin(poly.geom, d.geom, 30)
         UNION
         SELECT poly.osm_type, poly.osm_id
         FROM tmp_delta_seed_ways sw
         JOIN power_line l ON l.osm_id = sw.osm_id
         JOIN power_polygon poly
           ON poly.kind = 'substation' AND NOT poly.disused AND NOT poly.construction
          AND ST_DWithin(poly.geom, l.geom, 30)
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_old_owned (circuit_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_old_owned (circuit_id)
         SELECT m.circuit_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_seed_ways sw ON m.member_kind = 'L' AND m.osm_type = 'W' AND m.osm_id = sw.osm_id
         UNION
         SELECT m.circuit_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_seed_subs ss ON m.member_kind = 'S' AND m.osm_type = ss.osm_type AND m.osm_id = ss.osm_id
         UNION
         SELECT d.osm_id
         FROM tmp_delta_dirty d
         JOIN power_solved_circuit sc ON d.table_kind = 'C' AND sc.circuit_id = d.osm_id
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_owned_ways (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_owned_ways (osm_id)
         SELECT osm_id FROM tmp_delta_seed_ways
         UNION
         SELECT m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
         ON CONFLICT DO NOTHING;"
    );
    sqlx::raw_sql(AssertSqlSafe(seed_sql))
        .execute(&mut **conn)
        .await
        .context("seeding Stage 1 delta owned ways")?;

    let pre_walk_ways: i64 = sqlx::query_scalar("SELECT count(*) FROM tmp_delta_owned_ways")
        .fetch_one(&mut **conn)
        .await?;
    if pre_walk_ways as usize > MAX_DELTA_WAYS {
        return Ok(pre_walk_ways);
    }

    // Bounded visited-set BFS across shared-node unmapped ways (stopping at mapped circuits).
    if pre_walk_ways > 0 {
        sqlx::raw_sql(
            "CREATE TEMP TABLE tmp_delta_walk_frontier (osm_id bigint PRIMARY KEY);
             CREATE TEMP TABLE tmp_delta_walk_next (osm_id bigint PRIMARY KEY);
             INSERT INTO tmp_delta_walk_frontier (osm_id)
             SELECT osm_id FROM tmp_delta_owned_ways;",
        )
        .execute(&mut **conn)
        .await
        .context("initializing unmapped delta BFS frontier")?;

        let mut total_ways = pre_walk_ways;
        let max_ways_limit = (MAX_DELTA_WAYS + 1) as i64;
        for _depth in 0..16 {
            let res = sqlx::query(
                "INSERT INTO tmp_delta_walk_next (osm_id)
                 SELECT DISTINCT l2.osm_id
                 FROM tmp_delta_walk_frontier f
                 JOIN power_line l1 ON l1.osm_id = f.osm_id
                 JOIN planet_osm_ways w1 ON w1.id = f.osm_id
                 JOIN power_line l2
                   ON l2.osm_id <> f.osm_id
                  AND ST_Intersects(l2.geom, l1.geom)
                  AND (
                      (l2.kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND NOT l2.disused AND NOT l2.construction
                       AND (l2.max_voltage >= $1 OR l2.is_dc))
                      OR COALESCE(l2.line_subtype, '') IN ('busbar', 'bay')
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM tmp_delta_owned_ways ex WHERE ex.osm_id = l2.osm_id
                  )
                 JOIN planet_osm_ways w2 ON w2.id = l2.osm_id AND w2.nodes && w1.nodes
                 WHERE NOT EXISTS (
                     SELECT 1 FROM power_solved_circuit_member m
                     JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
                     WHERE m.member_kind = 'L' AND m.osm_type = 'W'
                       AND m.osm_id = l2.osm_id AND NOT sc.is_synthetic
                 )
                 LIMIT $2
                 ON CONFLICT DO NOTHING",
            )
            .bind(CORE_MIN_VOLTAGE)
            .bind(max_ways_limit)
            .execute(&mut **conn)
            .await
            .context("walking unmapped delta neighborhood")?;

            let added = res.rows_affected() as i64;
            if added == 0 {
                break;
            }
            total_ways += added;
            if total_ways as usize > MAX_DELTA_WAYS {
                return Ok(total_ways);
            }

            sqlx::raw_sql(
                "INSERT INTO tmp_delta_owned_ways (osm_id)
                 SELECT osm_id FROM tmp_delta_walk_next
                 ON CONFLICT DO NOTHING;
                 TRUNCATE tmp_delta_walk_frontier;
                 INSERT INTO tmp_delta_walk_frontier (osm_id)
                 SELECT osm_id FROM tmp_delta_walk_next;
                 TRUNCATE tmp_delta_walk_next;",
            )
            .execute(&mut **conn)
            .await
            .context("advancing unmapped delta BFS frontier")?;
        }
    }

    let parent_of_owned_sql = parent_circuits_of_sql(
        "tmp_delta_owned_mapped",
        "osm_id",
        EXCLUDED_CIRCUIT_MEMBER_ROLES,
    );
    let expanded_owned_sql = expanded_circuit_ways_sql(
        "JOIN tmp_delta_owned_mapped om ON om.osm_id = c.osm_id",
        EXCLUDED_CIRCUIT_MEMBER_ROLES,
    );
    let parent_of_scoped_sql = parent_circuits_of_sql(
        "tmp_delta_scope_mapped",
        "osm_id",
        EXCLUDED_CIRCUIT_MEMBER_ROLES,
    );
    let finish_scope_sql = format!(
        "INSERT INTO tmp_delta_old_owned (circuit_id)
         SELECT DISTINCT m.circuit_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_owned_ways ow ON m.member_kind = 'L' AND m.osm_type = 'W' AND m.osm_id = ow.osm_id
         ON CONFLICT DO NOTHING;

         INSERT INTO tmp_delta_owned_ways (osm_id)
         SELECT DISTINCT m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_owned_subs (
             osm_type char(1) NOT NULL, osm_id bigint NOT NULL, PRIMARY KEY (osm_type, osm_id)
         );
         INSERT INTO tmp_delta_owned_subs (osm_type, osm_id)
         SELECT osm_type, osm_id FROM tmp_delta_seed_subs
         UNION
         SELECT m.osm_type, m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.member_kind = 'S'
         UNION
         SELECT poly.osm_type, poly.osm_id
         FROM tmp_delta_owned_ways ow
         JOIN power_line l ON l.osm_id = ow.osm_id
         JOIN power_polygon poly
           ON poly.kind = 'substation' AND NOT poly.disused AND NOT poly.construction
          AND ST_DWithin(poly.geom, l.geom, 30)
         ON CONFLICT DO NOTHING;

         INSERT INTO tmp_delta_old_owned (circuit_id)
         SELECT DISTINCT sc.circuit_id
         FROM power_solved_circuit sc
         JOIN tmp_delta_owned_subs os
           ON sc.substation_osm_type = os.osm_type AND sc.substation_osm_id = os.osm_id
         ON CONFLICT DO NOTHING;

         INSERT INTO tmp_delta_owned_ways (osm_id)
         SELECT DISTINCT m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_owned_mapped (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_owned_mapped (osm_id)
         SELECT osm_id FROM tmp_delta_dirty WHERE table_kind = 'C'
         UNION
         SELECT circuit_id FROM tmp_delta_old_owned WHERE circuit_id > 0
         UNION
         SELECT pc.osm_id FROM power_circuit pc
         WHERE pc.way_ids && ARRAY(SELECT osm_id FROM tmp_delta_owned_ways)
         ON CONFLICT DO NOTHING;

         INSERT INTO tmp_delta_owned_mapped (osm_id)
         {parent_of_owned_sql}
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_halo_cids (circuit_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_halo_cids (circuit_id)
         SELECT e.circuit_b FROM power_solved_circuit_edge e
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = e.circuit_a
         WHERE NOT EXISTS (SELECT 1 FROM tmp_delta_old_owned x WHERE x.circuit_id = e.circuit_b)
         UNION
         SELECT e.circuit_a FROM power_solved_circuit_edge e
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = e.circuit_b
         WHERE NOT EXISTS (SELECT 1 FROM tmp_delta_old_owned x WHERE x.circuit_id = e.circuit_a)
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_scope_ways (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_scope_ways (osm_id)
         SELECT osm_id FROM tmp_delta_owned_ways
         UNION
         SELECT m.osm_id FROM power_solved_circuit_member m
         JOIN tmp_delta_halo_cids h ON h.circuit_id = m.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
         UNION
         SELECT way_id FROM ({expanded_owned_sql}) ew
         UNION
         SELECT l.osm_id
         FROM tmp_delta_owned_subs os
         JOIN power_polygon poly ON poly.osm_type = os.osm_type AND poly.osm_id = os.osm_id
         JOIN power_line l
           ON l.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
          AND NOT l.disused AND NOT l.construction AND NOT l.is_dc
          AND ST_Covers(poly.geom, l.geom)
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_scope_subs (
             osm_type char(1) NOT NULL, osm_id bigint NOT NULL, PRIMARY KEY (osm_type, osm_id)
         );
         INSERT INTO tmp_delta_scope_subs (osm_type, osm_id)
         SELECT osm_type, osm_id FROM tmp_delta_owned_subs
         UNION
         SELECT m.osm_type, m.osm_id FROM power_solved_circuit_member m
         JOIN tmp_delta_halo_cids h ON h.circuit_id = m.circuit_id
         WHERE m.member_kind = 'S'
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_scope_mapped (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_scope_mapped (osm_id)
         SELECT osm_id FROM tmp_delta_owned_mapped
         UNION
         SELECT circuit_id FROM tmp_delta_halo_cids WHERE circuit_id > 0
         UNION
         SELECT pc.osm_id FROM power_circuit pc
         WHERE pc.way_ids && ARRAY(SELECT osm_id FROM tmp_delta_scope_ways)
         ON CONFLICT DO NOTHING;

         INSERT INTO tmp_delta_scope_mapped (osm_id)
         {parent_of_scoped_sql}
         ON CONFLICT DO NOTHING;"
    );
    sqlx::raw_sql(AssertSqlSafe(finish_scope_sql))
        .execute(&mut **conn)
        .await
        .context("expanding closed Stage 1 delta scope")?;

    let scope_ways: i64 = sqlx::query_scalar("SELECT count(*) FROM tmp_delta_scope_ways")
        .fetch_one(&mut **conn)
        .await?;
    Ok(scope_ways)
}

async fn run_delta_circuit_pass_locked(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<DeltaCircuitOutcome> {
    let start = Instant::now();

    let tables_ready: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.power_grid_dirty') IS NOT NULL
            AND to_regclass('public.power_solved_circuit') IS NOT NULL
            AND to_regclass('public.power_circuit_summary') IS NOT NULL",
    )
    .fetch_one(&mut **conn)
    .await?;
    if !tables_ready {
        return Ok(DeltaCircuitOutcome::NothingDirty);
    }

    let has_baseline: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM power_solved_circuit LIMIT 1)")
            .fetch_one(&mut **conn)
            .await?;
    if !has_baseline {
        return Ok(DeltaCircuitOutcome::NeedsFullSolve {
            reason: "no_solved_circuits_baseline",
        });
    }

    let delta_started_at: String = sqlx::query_scalar("SELECT now()::text")
        .fetch_one(&mut **conn)
        .await?;

    let dirty_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM power_grid_dirty WHERE dirty_at <= $1::timestamptz",
    )
    .bind(&delta_started_at)
    .fetch_one(&mut **conn)
    .await?;
    if dirty_rows == 0 {
        return Ok(DeltaCircuitOutcome::NothingDirty);
    }
    if dirty_rows as usize > MAX_DELTA_DIRTY_ROWS {
        return Ok(DeltaCircuitOutcome::NeedsFullSolve {
            reason: "dirty_rows_exceeded_limit",
        });
    }

    ensure_slim_ways(conn).await?;

    let t_expand = Instant::now();
    let scope_way_count = expand_delta_scope(conn, &delta_started_at).await?;
    let expand_ms = t_expand.elapsed().as_millis() as u64;
    if scope_way_count as usize > MAX_DELTA_WAYS {
        let _ = sqlx::raw_sql(DROP_DELTA_TEMP_TABLES_SQL)
            .execute(&mut **conn)
            .await;
        return Ok(DeltaCircuitOutcome::NeedsFullSolve {
            reason: "delta_scope_exceeded_limit",
        });
    }

    let t_load_old = Instant::now();

    let owned_ways: HashSet<i64> = sqlx::query_scalar("SELECT osm_id FROM tmp_delta_owned_ways")
        .fetch_all(&mut **conn)
        .await?
        .into_iter()
        .collect();
    let owned_subs: HashSet<(char, i64)> =
        sqlx::query("SELECT osm_type::text AS osm_type, osm_id FROM tmp_delta_owned_subs")
            .fetch_all(&mut **conn)
            .await?
            .into_iter()
            .filter_map(|r| {
                Some((
                    r.get::<String, _>("osm_type").chars().next()?,
                    r.get::<i64, _>("osm_id"),
                ))
            })
            .collect();
    let owned_mapped: HashSet<i64> =
        sqlx::query_scalar("SELECT osm_id FROM tmp_delta_owned_mapped")
            .fetch_all(&mut **conn)
            .await?
            .into_iter()
            .collect();

    let old_owned_rows = sqlx::query(
        "SELECT sc.circuit_id, sc.kind, sc.non_bridging, sc.is_dc, sc.frequency, sc.max_voltage, sc.grid_id
         FROM power_solved_circuit sc
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = sc.circuit_id",
    )
    .fetch_all(&mut **conn)
    .await?;

    let mut old_sigs = Vec::with_capacity(old_owned_rows.len());
    let mut existing_grid_ids: HashMap<i64, String> = HashMap::new();
    for r in old_owned_rows {
        let cid: i64 = r.get("circuit_id");
        let kind = SolvedCircuitKind::from_db_str(r.get("kind"));
        let non_bridging: bool = r.get("non_bridging");
        let is_dc: bool = r.get("is_dc");
        let freq = if is_dc {
            LineFreq::Dc
        } else {
            classify_frequency(r.get::<Option<&str>, _>("frequency"))
        };
        let max_v: Option<i32> = r.get("max_voltage");
        let active_ac = !non_bridging
            && !matches!(freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed)
            && (kind.is_some_and(SolvedCircuitKind::is_internal_path)
                || max_v.is_none_or(|v| v >= CORE_MIN_VOLTAGE));
        old_sigs.push(CircuitTopoSig {
            circuit_id: cid,
            active_ac,
            is_dc,
            non_bridging,
            freq,
        });
        if let Some(gid) = r.get::<Option<String>, _>("grid_id") {
            existing_grid_ids.insert(cid, gid);
        }
    }

    let old_edge_rows = sqlx::query(
        "SELECT e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id, e.is_intertie
         FROM power_solved_circuit_edge e
         WHERE EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = e.circuit_a)
         UNION
         SELECT e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id, e.is_intertie
         FROM power_solved_circuit_edge e
         WHERE EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = e.circuit_b)",
    )
    .fetch_all(&mut **conn)
    .await?;

    let mut old_edges = Vec::with_capacity(old_edge_rows.len());
    let mut existing_intertie_edges: HashSet<(i64, i64, CircuitLinkKind, i64)> = HashSet::new();
    for r in old_edge_rows {
        let ca: i64 = r.get("circuit_a");
        let cb: i64 = r.get("circuit_b");
        let link_kind = CircuitLinkKind::from_db_str(r.get("link_kind"));
        let vid: i64 = r.get("via_osm_id");
        if r.get::<bool, _>("is_intertie") {
            existing_intertie_edges.insert((ca, cb, link_kind, vid));
        }
        old_edges.push(EdgeTopoSig {
            circuit_a: ca,
            circuit_b: cb,
            link_kind,
            via_osm_id: vid,
        });
    }

    let load_old_ms = t_load_old.elapsed().as_millis() as u64;

    let t_fetch = Instant::now();
    let graph = fetch_circuit_graph_scoped(conn, FetchScope::Delta).await?;
    let fetch_ms = t_fetch.elapsed().as_millis() as u64;

    let t_stage1 = Instant::now();
    let circuit_out = solve_circuits(
        &graph.lines,
        &graph.blocked_nodes,
        &graph.crossing_nodes,
        &graph.substations,
        &graph.mapped_circuits,
    );
    let stage1_ms = t_stage1.elapsed().as_millis() as u64;

    let new_owned_ids =
        classify_owned_circuits(&circuit_out, &owned_ways, &owned_subs, &owned_mapped);
    let new_owned_circuits: Vec<&SolvedCircuit> = circuit_out
        .circuits
        .iter()
        .filter(|c| new_owned_ids.contains(&c.circuit_id))
        .collect();
    let new_owned_edges: Vec<&SolvedCircuitEdge> = circuit_out
        .edges
        .iter()
        .filter(|e| new_owned_ids.contains(&e.circuit_a) || new_owned_ids.contains(&e.circuit_b))
        .collect();

    let new_sigs: Vec<CircuitTopoSig> = new_owned_circuits
        .iter()
        .map(|c| CircuitTopoSig {
            circuit_id: c.circuit_id,
            active_ac: c.is_active_ac(),
            is_dc: c.is_dc(),
            non_bridging: c.is_non_bridging(),
            freq: c.freq,
        })
        .collect();
    let new_edge_sigs: Vec<EdgeTopoSig> = new_owned_edges
        .iter()
        .map(|e| EdgeTopoSig {
            circuit_a: e.circuit_a,
            circuit_b: e.circuit_b,
            link_kind: e.link_kind,
            via_osm_id: e.via_osm_id,
        })
        .collect();
    let topology_changed = has_topology_changed(&old_sigs, &new_sigs, &old_edges, &new_edge_sigs);

    let mut split_parts = Vec::new();
    let mut split_members = Vec::new();
    for (li, l) in graph.lines.iter().enumerate() {
        if !owned_ways.contains(&l.osm_id) {
            continue;
        }
        let (rs, re) = circuit_out.line_run_range[li];
        if re - rs <= 1 {
            continue;
        }
        let run_cids = &circuit_out.run_circuits[rs..re];
        if run_cids.iter().all(|c| c == &run_cids[0]) {
            continue;
        }
        let (parts, members) = build_split_way_parts(
            l.osm_id,
            l.nodes.len(),
            &circuit_out.line_runs[rs..re],
            run_cids,
            &existing_grid_ids,
        );
        split_members.extend(members);
        split_parts.extend(parts);
    }

    let t_stage_copy = Instant::now();
    let split_ddl = create_split_staging_tables_sql("tmp_delta_split_raw", "tmp_delta_split_stage");
    let create_stage_sql = format!(
        "CREATE TEMP TABLE tmp_delta_new_circuit (LIKE power_solved_circuit);
         CREATE TEMP TABLE tmp_delta_new_member (LIKE power_solved_circuit_member);
         CREATE TEMP TABLE tmp_delta_new_edge (LIKE power_solved_circuit_edge);
         CREATE TEMP TABLE tmp_delta_new_substation (LIKE power_solved_substation);
         {split_ddl}"
    );
    sqlx::raw_sql(AssertSqlSafe(create_stage_sql))
        .execute(&mut **conn)
        .await?;

    copy_solved_circuits(
        conn,
        "tmp_delta_new_circuit",
        new_owned_circuits.iter().copied(),
        |c| {
            if c.is_active_ac() || c.is_active_dc() {
                existing_grid_ids.get(&c.circuit_id).map(String::as_str)
            } else {
                None
            }
        },
    )
    .await?;
    copy_solved_circuit_members(
        conn,
        "tmp_delta_new_member",
        circuit_out
            .members
            .iter()
            .filter(|m| new_owned_ids.contains(&m.circuit_id))
            .chain(split_members.iter()),
    )
    .await?;
    copy_solved_circuit_edges(
        conn,
        "tmp_delta_new_edge",
        new_owned_edges.iter().copied(),
        |e| {
            existing_intertie_edges.contains(&(e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id))
        },
    )
    .await?;
    let t_enrich = Instant::now();
    enrich_stage1_coordinates(
        conn,
        "tmp_delta_new_circuit",
        "tmp_delta_new_edge",
        &graph.lines,
        new_owned_circuits.iter().copied(),
        new_owned_edges.iter().copied(),
    )
    .await?;
    let enrich_ms = t_enrich.elapsed().as_millis() as u64;
    copy_solved_substations(
        conn,
        "tmp_delta_new_substation",
        circuit_out
            .substations
            .iter()
            .filter(|s| owned_subs.contains(&(s.osm_type, s.osm_id))),
    )
    .await?;
    copy_and_materialize_split_lines(
        conn,
        "tmp_delta_split_raw",
        "tmp_delta_split_stage",
        &split_parts,
    )
    .await?;
    let stage_copy_ms = (t_stage_copy.elapsed().as_millis() as u64).saturating_sub(enrich_ms);

    let t_commit = Instant::now();

    let delta_edges_ddl = create_edges_agg_table_sql("tmp_delta_edges", true);
    let delta_edges_select = circuit_edges_agg_select_sql(
        "power_solved_circuit",
        "power_solved_circuit_edge",
        Some("tmp_delta_edge_scope"),
    );
    let delta_summary_stage_insert = circuit_summary_insert_sql(
        "tmp_delta_summary_next",
        "power_solved_circuit",
        "power_solved_circuit_member",
        "tmp_delta_edges",
        Some("tmp_delta_touched_keys"),
        false,
    );
    let upsert_circuits = upsert_solved_circuit_sql("tmp_delta_new_circuit");
    let split_circuits_subquery = split_circuits_subquery_sql(
        "power_solved_circuit_member",
        "power_solved_circuit",
        "tmp_delta_edges",
    );
    let commit_sql = format!(
        "CREATE TEMP TABLE tmp_delta_touched_keys ON COMMIT DROP AS
         SELECT DISTINCT member_kind, osm_type, osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM power_solved_circuit_edge e
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = e.circuit_a
         JOIN power_solved_circuit_member m ON m.circuit_id = e.circuit_b AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM power_solved_circuit_edge e
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = e.circuit_b
         JOIN power_solved_circuit_member m ON m.circuit_id = e.circuit_a AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM tmp_delta_new_edge e
         JOIN power_solved_circuit_member m ON m.circuit_id = e.circuit_a AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM tmp_delta_new_edge e
         JOIN power_solved_circuit_member m ON m.circuit_id = e.circuit_b AND m.part_idx = -1
         UNION
         SELECT DISTINCT member_kind, osm_type, osm_id FROM tmp_delta_new_member WHERE part_idx = -1
         UNION
         SELECT 'L'::char(1), 'W'::char(1), osm_id FROM tmp_delta_owned_ways
         UNION
         SELECT 'S'::char(1), osm_type, osm_id FROM tmp_delta_owned_subs;

         DELETE FROM power_solved_circuit_edge e
         WHERE EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = e.circuit_a)
            OR EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = e.circuit_b);
         DELETE FROM power_solved_circuit_member m
         WHERE EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = m.circuit_id);
         DELETE FROM power_solved_circuit c
         WHERE EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = c.circuit_id)
           AND NOT EXISTS (SELECT 1 FROM tmp_delta_new_circuit nc WHERE nc.circuit_id = c.circuit_id);

         {upsert_circuits};

         INSERT INTO power_solved_circuit_member (circuit_id, member_kind, osm_type, osm_id, part_idx)
         SELECT circuit_id, member_kind, osm_type, osm_id, part_idx FROM tmp_delta_new_member
         ON CONFLICT (circuit_id, member_kind, osm_type, osm_id, part_idx) DO NOTHING;

         INSERT INTO power_solved_circuit_edge (
             circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, via_lon, via_lat, is_intertie
         )
         SELECT circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, via_lon, via_lat, is_intertie
         FROM tmp_delta_new_edge
         ON CONFLICT (circuit_a, circuit_b, link_kind, via_osm_id) DO UPDATE
         SET via_osm_type = EXCLUDED.via_osm_type,
             via_lon = EXCLUDED.via_lon,
             via_lat = EXCLUDED.via_lat,
             is_intertie = EXCLUDED.is_intertie
         WHERE (
             power_solved_circuit_edge.via_osm_type, power_solved_circuit_edge.via_lon,
             power_solved_circuit_edge.via_lat, power_solved_circuit_edge.is_intertie
         ) IS DISTINCT FROM (
             EXCLUDED.via_osm_type, EXCLUDED.via_lon,
             EXCLUDED.via_lat, EXCLUDED.is_intertie
         );

         DELETE FROM power_solved_substation s
         WHERE EXISTS (
             SELECT 1 FROM tmp_delta_owned_subs os
             WHERE os.osm_type = s.osm_type AND os.osm_id = s.osm_id
         )
           AND NOT EXISTS (
               SELECT 1 FROM tmp_delta_new_substation ns
               WHERE ns.osm_type = s.osm_type AND ns.osm_id = s.osm_id
           );
         INSERT INTO power_solved_substation (osm_type, osm_id, role, detail, note)
         SELECT osm_type, osm_id, role, detail, note FROM tmp_delta_new_substation
         ON CONFLICT (osm_type, osm_id) DO UPDATE
         SET role = EXCLUDED.role, detail = EXCLUDED.detail, note = EXCLUDED.note
         WHERE (power_solved_substation.role, power_solved_substation.detail, power_solved_substation.note)
             IS DISTINCT FROM (EXCLUDED.role, EXCLUDED.detail, EXCLUDED.note);

         CREATE TEMP TABLE tmp_delta_edge_scope (circuit_id bigint PRIMARY KEY) ON COMMIT DROP;
         INSERT INTO tmp_delta_edge_scope (circuit_id)
         SELECT DISTINCT m.circuit_id
         FROM tmp_delta_touched_keys tk
         JOIN power_solved_circuit_member m
           ON m.member_kind = tk.member_kind AND m.osm_type = tk.osm_type
          AND m.osm_id = tk.osm_id AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.circuit_id
         FROM tmp_delta_split_stage sp
         JOIN power_solved_circuit_member m
           ON m.member_kind = 'L' AND m.osm_type = 'W'
          AND m.osm_id = sp.osm_id AND m.part_idx = sp.part_idx;

         {delta_edges_ddl}
         INSERT INTO tmp_delta_edges (circuit_id, edge_count, edges)
         {delta_edges_select};

         DELETE FROM power_grid_line_split sp
         WHERE EXISTS (SELECT 1 FROM tmp_delta_owned_ways ow WHERE ow.osm_id = sp.osm_id);

         INSERT INTO power_grid_line_split (osm_id, part_idx, grid_id, circuit_ids, circuits, geom)
         SELECT
             sp.osm_id, sp.part_idx, sp.grid_id, sp.circuit_ids,
             ({split_circuits_subquery}),
             sp.geom
         FROM tmp_delta_split_stage sp;

         DELETE FROM power_grid_membership m
         WHERE m.osm_type = 'W'
           AND EXISTS (SELECT 1 FROM tmp_delta_owned_ways ow WHERE ow.osm_id = m.osm_id)
           AND NOT EXISTS (
               SELECT 1 FROM power_solved_circuit_member cm
               WHERE cm.member_kind = 'L' AND cm.osm_type = 'W'
                 AND cm.osm_id = m.osm_id AND cm.part_idx = -1
           );
         DELETE FROM power_grid_membership m
         WHERE EXISTS (SELECT 1 FROM tmp_delta_owned_subs os WHERE os.osm_type = m.osm_type AND os.osm_id = m.osm_id)
           AND NOT EXISTS (
               SELECT 1 FROM power_solved_circuit_member cm
               WHERE cm.member_kind = 'S' AND cm.osm_type = m.osm_type
                 AND cm.osm_id = m.osm_id AND cm.part_idx = -1
           );

         INSERT INTO power_grid_membership (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grids[1], CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT 'W'::char(1) AS osm_type, m.osm_id,
                    array_agg(DISTINCT sc.grid_id ORDER BY sc.grid_id) AS grids
             FROM tmp_delta_owned_ways ow
             JOIN power_solved_circuit_member m
               ON m.member_kind = 'L' AND m.osm_type = 'W'
              AND m.osm_id = ow.osm_id AND m.part_idx = -1
             JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
             WHERE sc.grid_id IS NOT NULL
             GROUP BY m.osm_id
             UNION ALL
             SELECT os.osm_type, os.osm_id,
                    array_agg(DISTINCT sc.grid_id ORDER BY sc.grid_id) AS grids
             FROM tmp_delta_owned_subs os
             JOIN power_solved_circuit_member m
               ON m.member_kind = 'S' AND m.osm_type = os.osm_type
              AND m.osm_id = os.osm_id AND m.part_idx = -1
             JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
             WHERE sc.grid_id IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM power_solved_substation ss
                   WHERE ss.osm_type = os.osm_type AND ss.osm_id = os.osm_id
                     AND (ss.role = 'converter' OR ss.note = 'frequency_conflict')
               )
             GROUP BY os.osm_type, os.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO UPDATE
         SET grid_id = EXCLUDED.grid_id, grid_ids = EXCLUDED.grid_ids
         WHERE power_grid_membership.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_membership.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids;

         CREATE TEMP TABLE tmp_delta_summary_next (LIKE power_circuit_summary) ON COMMIT DROP;
         {delta_summary_stage_insert};

         DELETE FROM power_circuit_summary cs
         WHERE EXISTS (
             SELECT 1 FROM tmp_delta_touched_keys tk
             WHERE tk.member_kind = cs.member_kind AND tk.osm_type = cs.osm_type AND tk.osm_id = cs.osm_id
         )
           AND NOT EXISTS (
               SELECT 1 FROM tmp_delta_summary_next ns
               WHERE ns.member_kind = cs.member_kind AND ns.osm_type = cs.osm_type AND ns.osm_id = cs.osm_id
           );

         INSERT INTO power_circuit_summary (member_kind, osm_type, osm_id, circuit_ids, circuits, content_hash)
         SELECT member_kind, osm_type, osm_id, circuit_ids, circuits, content_hash
         FROM tmp_delta_summary_next
         ON CONFLICT (member_kind, osm_type, osm_id) DO UPDATE
         SET circuit_ids = EXCLUDED.circuit_ids,
             circuits = EXCLUDED.circuits,
             content_hash = EXCLUDED.content_hash
         WHERE power_circuit_summary.content_hash IS DISTINCT FROM EXCLUDED.content_hash;

         DELETE FROM power_grid_dirty WHERE dirty_at <= (SELECT started_at FROM tmp_delta_params);"
    );
    {
        let mut tx = conn
            .begin()
            .await
            .context("begin Stage 1 delta diff-upsert transaction")?;
        sqlx::raw_sql(AssertSqlSafe(commit_sql))
            .execute(&mut *tx)
            .await
            .context("applying scoped Stage 1 delta diff-upsert")?;
        reconcile_scoped_stage3(
            &mut tx,
            "tmp_delta_owned_ways",
            "tmp_delta_owned_subs",
            Some("tmp_delta_dirty"),
        )
        .await?;
        tx.commit()
            .await
            .context("committing Stage 1 delta diff-upsert transaction")?;
    }
    let commit_ms = t_commit.elapsed().as_millis() as u64;

    sqlx::raw_sql(DROP_DELTA_TEMP_TABLES_SQL)
        .execute(&mut **conn)
        .await
        .context("dropping Stage 1 delta temp tables")?;

    let summary = DeltaCircuitSummary {
        dirty_rows: dirty_rows as usize,
        scope_ways: graph.lines.len(),
        scope_subs: graph.substations.len(),
        owned_circuits_before: old_sigs.len(),
        owned_circuits_after: new_owned_circuits.len(),
        topology_changed,
        elapsed_ms: start.elapsed().as_millis() as u64,
    };
    info!(
        dirty_rows = summary.dirty_rows,
        scope_ways = summary.scope_ways,
        scope_subs = summary.scope_subs,
        owned_before = summary.owned_circuits_before,
        owned_after = summary.owned_circuits_after,
        topology_changed = summary.topology_changed,
        expand_ms,
        load_old_ms,
        fetch_ms,
        stage1_ms,
        stage_copy_ms,
        enrich_ms,
        commit_ms,
        elapsed_ms = summary.elapsed_ms,
        "real-time Stage 1 circuit delta pass complete"
    );
    Ok(DeltaCircuitOutcome::Applied(summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_change_detector_ignores_identical_metadata_edits_and_catches_edge_or_open_changes()
    {
        let c1 = CircuitTopoSig {
            circuit_id: 1001,
            active_ac: true,
            is_dc: false,
            non_bridging: false,
            freq: LineFreq::Hz60,
        };
        let e1 = EdgeTopoSig {
            circuit_a: -10,
            circuit_b: 1001,
            link_kind: CircuitLinkKind::SharedNode,
            via_osm_id: 500,
        };
        assert!(!has_topology_changed(
            std::slice::from_ref(&c1),
            std::slice::from_ref(&c1),
            std::slice::from_ref(&e1),
            std::slice::from_ref(&e1),
        ));

        let mut c1_open = c1.clone();
        c1_open.non_bridging = true;
        c1_open.active_ac = false;
        assert!(has_topology_changed(
            std::slice::from_ref(&c1),
            &[c1_open],
            std::slice::from_ref(&e1),
            std::slice::from_ref(&e1),
        ));
        assert!(has_topology_changed(
            std::slice::from_ref(&c1),
            std::slice::from_ref(&c1),
            std::slice::from_ref(&e1),
            &[],
        ));
    }

    #[test]
    fn classify_owned_circuits_separates_owned_from_halo() {
        let lines = vec![
            LineInput {
                osm_id: 10,
                voltages: vec![230_000],
                max_voltage: Some(230_000),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                non_bridging_reason: None,
                length_km: 10.0,
                lat: 30.65,
                lon: -97.70,
                bbox: [-97.8, 30.6, -97.6, 30.7],
                nodes: vec![1, 2],
                in_substation: None,
                sub_spans: Vec::new(),
            },
            LineInput {
                osm_id: 20,
                voltages: vec![230_000],
                max_voltage: Some(230_000),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                non_bridging_reason: None,
                length_km: 10.0,
                lat: 30.75,
                lon: -97.70,
                bbox: [-97.8, 30.7, -97.6, 30.8],
                nodes: vec![2, 3],
                in_substation: None,
                sub_spans: Vec::new(),
            },
        ];
        let subs = vec![SubstationInput {
            osm_type: 'W',
            osm_id: 500,
            name: Some("Boundary Sub".to_owned()),
            max_voltage: Some(230_000),
            voltages: vec![230_000],
            lat: 30.70,
            lon: -97.70,
            bbox: [-97.71, 30.69, -97.69, 30.71],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Coarse,
            note: None,
            way_ends: vec![(10, Some(false)), (20, Some(true))],
        }];

        let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &[]);
        let owned = classify_owned_circuits(
            &out,
            &HashSet::from([10]),
            &HashSet::from([('W', 500)]),
            &HashSet::new(),
        );
        let way10_cid = out
            .circuits
            .iter()
            .find(|c| c.way_ids.contains(&10))
            .unwrap()
            .circuit_id;
        let sub_cid = out
            .circuits
            .iter()
            .find(|c| c.substation_osm_id == Some(500))
            .unwrap()
            .circuit_id;
        let way20_cid = out
            .circuits
            .iter()
            .find(|c| c.way_ids.contains(&20))
            .unwrap()
            .circuit_id;

        assert!(owned.contains(&way10_cid));
        assert!(owned.contains(&sub_cid));
        assert!(!owned.contains(&way20_cid));
    }
}
