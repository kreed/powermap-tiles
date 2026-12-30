use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, PgPool, Row};
use tracing::info;

use super::circuits::{
    AnomalyKind, CircuitAnomaly, CircuitLinkKind, CircuitSolveOutput, SolvedCircuit,
    SolvedCircuitEdge, SolvedCircuitKind, solve_circuits,
};
use super::fetch::{FetchScope, fetch_circuit_graph_scoped};
use super::persist::{
    circuit_edges_agg_select_sql, circuit_summary_insert_sql, copy_and_materialize_split_lines,
    copy_grid_memberships, copy_grid_stats, copy_seams_raw, copy_solved_circuit_edges,
    copy_solved_circuit_members, copy_solved_circuits, copy_solved_substations,
    diff_upsert_grid_stats_sql, diff_upsert_seams_sql, enrich_stage1_coordinates,
    seams_materialize_select_sql, split_circuit_jsonb_expr, upsert_solved_circuit_sql,
};
use super::seeds::{CORE_MIN_VOLTAGE, GRID_SEEDS, LineFreq, classify_frequency};
use super::solve::{GridMembership, build_split_way_parts, solve_grids_from_circuits};
use super::with_grid_advisory_lock;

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

#[derive(Debug, Clone, Copy)]
pub struct FastStage2Summary {
    pub circuits: usize,
    pub circuits_changed: usize,
    pub grids: usize,
    pub collisions: usize,
    pub elapsed_ms: u64,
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
    pub link_kind: String,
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
            SolvedCircuitKind::SyntheticBusFine | SolvedCircuitKind::SyntheticBusCoarse => c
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

const DROP_FAST_STAGE2_TEMP_TABLES_SQL: &str = "\
    DROP TABLE IF EXISTS tmp_fast_stats, tmp_fast_seams_raw, tmp_fast_seams_stage, \
                         tmp_fast_mem, tmp_fast_dropped_mem, tmp_fast_changed_circuits, \
                         tmp_fast_split_updates, tmp_fast_intertie_updates;";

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
         SELECT $1::timestamptz AS started_at, $2::integer AS min_v, $3::integer AS max_ways",
    )
    .bind(delta_started_at)
    .bind(CORE_MIN_VOLTAGE)
    .bind(MAX_DELTA_WAYS as i32)
    .execute(&mut **conn)
    .await
    .context("creating tmp_delta_params")?;

    sqlx::raw_sql(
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
         SELECT unnest(pc.way_ids)
         FROM tmp_delta_dirty d
         JOIN power_circuit pc ON d.table_kind = 'C' AND pc.osm_id = d.osm_id
         UNION
         SELECT l.osm_id
         FROM tmp_delta_dirty d
         JOIN power_line l
           ON d.table_kind IN ('G', 'P') AND d.geom IS NOT NULL AND ST_DWithin(l.geom, d.geom, 30)
          AND (
              (l.kind IN ('line', 'cable') AND (l.max_voltage >= (SELECT min_v FROM tmp_delta_params) OR l.is_dc))
              OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
          )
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
         ON CONFLICT DO NOTHING;",
    )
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
    // Using an explicit frontier visits each way at most once (linear in visited ways),
    // avoiding the exponential simple-path blowup of `WITH RECURSIVE ... UNION ALL ... CYCLE`
    // in dense substation busbar/bay meshes.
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
                      (l2.kind IN ('line', 'cable') AND NOT l2.disused AND NOT l2.construction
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

    sqlx::raw_sql(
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

         -- 1-hop read-only halo circuits for boundary edge preservation.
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
         SELECT unnest(pc.way_ids) FROM power_circuit pc
         JOIN tmp_delta_owned_mapped om ON om.osm_id = pc.osm_id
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
         ON CONFLICT DO NOTHING;",
    )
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

    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await?;
    if !has_slim_ways {
        return Ok(DeltaCircuitOutcome::NeedsFullSolve {
            reason: "no_planet_osm_ways",
        });
    }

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

    // Load prior topological signatures & existing grid_ids for owned circuits.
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
        let kind_str: &str = r.get("kind");
        let non_bridging: bool = r.get("non_bridging");
        let is_dc: bool = r.get("is_dc");
        let freq = if is_dc {
            LineFreq::Dc
        } else {
            classify_frequency(r.get::<Option<&str>, _>("frequency"))
        };
        let max_v: Option<i32> = r.get("max_voltage");
        let active_ac = !non_bridging
            && !is_dc
            && !matches!(freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed)
            && (matches!(kind_str, "synthetic_bus_fine" | "synthetic_bus_coarse")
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
        let lk: String = r.get("link_kind");
        let vid: i64 = r.get("via_osm_id");
        let is_it: bool = r.get("is_intertie");
        if is_it {
            existing_intertie_edges.insert((ca, cb, CircuitLinkKind::from_db_str(&lk), vid));
        }
        old_edges.push(EdgeTopoSig {
            circuit_a: ca,
            circuit_b: cb,
            link_kind: lk,
            via_osm_id: vid,
        });
    }

    let load_old_ms = t_load_old.elapsed().as_millis() as u64;

    // Reuse the single shared Stage 1 loader scoped to the delta neighborhood + halo.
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
            is_dc: c.is_dc,
            non_bridging: c.non_bridging,
            freq: c.freq,
        })
        .collect();
    let new_edge_sigs: Vec<EdgeTopoSig> = new_owned_edges
        .iter()
        .map(|e| EdgeTopoSig {
            circuit_a: e.circuit_a,
            circuit_b: e.circuit_b,
            link_kind: e.link_kind.as_str().to_owned(),
            via_osm_id: e.via_osm_id,
        })
        .collect();
    let topology_changed = has_topology_changed(&old_sigs, &new_sigs, &old_edges, &new_edge_sigs);

    // Build split parts for owned unmapped ways split by interior barriers.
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

    // Stage and commit scoped Stage 1 diff-upsert using shared COPY helpers.
    let t_stage_copy = Instant::now();
    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_delta_new_circuit (LIKE power_solved_circuit);
         CREATE TEMP TABLE tmp_delta_new_member (LIKE power_solved_circuit_member);
         CREATE TEMP TABLE tmp_delta_new_edge (LIKE power_solved_circuit_edge);
         CREATE TEMP TABLE tmp_delta_new_substation (LIKE power_solved_substation);
         CREATE TEMP TABLE tmp_delta_split_raw (
             osm_id bigint NOT NULL, part_idx bigint NOT NULL,
             v_start integer NOT NULL, v_end integer NOT NULL,
             expected_npoints integer NOT NULL,
             grid_id text, grid_ids text[], circuit_id bigint
         );
         CREATE TEMP TABLE tmp_delta_split_stage (
             osm_id bigint NOT NULL, part_idx bigint NOT NULL,
             grid_id text, grid_ids text[], circuit_ids text, circuits text,
             geom geometry(LineString, 3857) NOT NULL,
             PRIMARY KEY (osm_id, part_idx)
         );",
    )
    .execute(&mut **conn)
    .await?;

    copy_solved_circuits(
        conn,
        "tmp_delta_new_circuit",
        new_owned_circuits.iter().copied(),
        &circuit_out.substations,
        |c| {
            if c.is_active_ac() || (c.is_dc && !c.non_bridging) {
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

    let delta_edges_select = circuit_edges_agg_select_sql(
        "power_solved_circuit",
        "power_solved_circuit_edge",
        Some("tmp_delta_edge_scope"),
    );
    let delta_summary_insert = circuit_summary_insert_sql(
        "power_circuit_summary",
        "power_solved_circuit",
        "power_solved_circuit_member",
        "tmp_delta_edges",
        Some("tmp_delta_touched_keys"),
        false,
    );
    let upsert_circuits = upsert_solved_circuit_sql("tmp_delta_new_circuit");
    let split_jsonb_expr = split_circuit_jsonb_expr();
    let commit_sql = format!(
        "BEGIN;
         CREATE TEMP TABLE tmp_delta_touched_keys ON COMMIT DROP AS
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
             circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, via_lon, via_lat, weight, is_intertie
         )
         SELECT circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, via_lon, via_lat, weight, is_intertie
         FROM tmp_delta_new_edge
         ON CONFLICT (circuit_a, circuit_b, link_kind, via_osm_id) DO UPDATE
         SET via_osm_type = EXCLUDED.via_osm_type,
             via_lon = EXCLUDED.via_lon,
             via_lat = EXCLUDED.via_lat,
             weight = EXCLUDED.weight,
             is_intertie = EXCLUDED.is_intertie
         WHERE (
             power_solved_circuit_edge.via_osm_type, power_solved_circuit_edge.via_lon,
             power_solved_circuit_edge.via_lat, power_solved_circuit_edge.weight,
             power_solved_circuit_edge.is_intertie
         ) IS DISTINCT FROM (
             EXCLUDED.via_osm_type, EXCLUDED.via_lon,
             EXCLUDED.via_lat, EXCLUDED.weight,
             EXCLUDED.is_intertie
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

         CREATE TEMP TABLE tmp_delta_edges (
             circuit_id bigint PRIMARY KEY,
             edge_count integer NOT NULL,
             edges jsonb NOT NULL
         ) ON COMMIT DROP;
         INSERT INTO tmp_delta_edges (circuit_id, edge_count, edges)
         {delta_edges_select};

         DELETE FROM power_grid_line_split sp
         WHERE EXISTS (SELECT 1 FROM tmp_delta_owned_ways ow WHERE ow.osm_id = sp.osm_id);

         INSERT INTO power_grid_line_split (osm_id, part_idx, grid_id, grid_ids, circuit_ids, circuits, geom)
         SELECT
             sp.osm_id, sp.part_idx, sp.grid_id, sp.grid_ids, sp.circuit_ids,
             (
                 SELECT jsonb_agg({split_jsonb_expr} ORDER BY sc.circuit_id)::text
                 FROM power_solved_circuit_member m
                 JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
                 LEFT JOIN tmp_delta_edges ce ON ce.circuit_id = sc.circuit_id
                 WHERE m.member_kind = 'L' AND m.osm_type = 'W'
                   AND m.osm_id = sp.osm_id AND m.part_idx = sp.part_idx
             ),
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

         DELETE FROM power_circuit_summary cs
         WHERE EXISTS (
             SELECT 1 FROM tmp_delta_touched_keys tk
             WHERE tk.member_kind = cs.member_kind AND tk.osm_type = cs.osm_type AND tk.osm_id = cs.osm_id
         );

         {delta_summary_insert};

         DELETE FROM power_grid_dirty WHERE dirty_at <= (SELECT started_at FROM tmp_delta_params);
         COMMIT;"
    );
    sqlx::raw_sql(AssertSqlSafe(commit_sql))
        .execute(&mut **conn)
        .await
        .context("applying scoped Stage 1 delta diff-upsert")?;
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

/// Fast non-spatial Stage 2 synchronous grid solve reading strictly from
/// `power_solved_circuit*` and delegating to the shared `solve_grids_from_circuits`.
pub async fn try_run_fast_stage2_solve(pool: &PgPool) -> Result<Option<FastStage2Summary>> {
    with_grid_advisory_lock(pool, "fast Stage 2 solve", |conn| {
        Box::pin(run_fast_stage2_locked(conn))
    })
    .await
}

async fn run_fast_stage2_locked(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<FastStage2Summary> {
    let start = Instant::now();

    // 1. Load scalar Stage 1 circuits, anomalies, members, edges, and excluded substations
    //    (zero geometry scans).
    let circuit_rows = sqlx::query(
        "SELECT circuit_id, kind, non_bridging, grid_id,
                substation_osm_type::text AS sub_type, substation_osm_id,
                max_voltage, frequency, is_dc, length_km, effective_km,
                substation_names, bbox
         FROM power_solved_circuit",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading power_solved_circuit for fast Stage 2")?;

    let mut circuits = Vec::with_capacity(circuit_rows.len());
    let mut old_grid_ids: HashMap<i64, Option<String>> = HashMap::with_capacity(circuit_rows.len());
    let mut cid_to_idx: HashMap<i64, usize> = HashMap::with_capacity(circuit_rows.len());

    for r in circuit_rows {
        let cid: i64 = r.get("circuit_id");
        let kind = match r.get::<&str, _>("kind") {
            "mapped_circuit" => SolvedCircuitKind::MappedCircuit,
            "synthetic_circuit" => SolvedCircuitKind::SyntheticCircuit,
            "synthetic_bus_fine" => SolvedCircuitKind::SyntheticBusFine,
            "synthetic_bus_coarse" => SolvedCircuitKind::SyntheticBusCoarse,
            _ => continue,
        };
        let freq_raw: Option<String> = r.get("frequency");
        let is_dc: bool = r.get("is_dc");
        let freq = if is_dc {
            LineFreq::Dc
        } else {
            classify_frequency(freq_raw.as_deref())
        };
        let bbox = match r.get::<Option<Vec<f64>>, _>("bbox").as_deref() {
            Some([w, s, e, n]) => [*w, *s, *e, *n],
            _ => [0.0; 4],
        };
        let sub_id: Option<i64> = r.get("substation_osm_id");
        old_grid_ids.insert(cid, r.get("grid_id"));
        cid_to_idx.insert(cid, circuits.len());
        circuits.push(SolvedCircuit {
            circuit_id: cid,
            kind,
            non_bridging: r.get("non_bridging"),
            non_bridging_reason: None,
            non_bridging_via_node_id: None,
            substation_osm_type: r
                .get::<Option<String>, _>("sub_type")
                .and_then(|s| s.chars().next()),
            substation_osm_id: sub_id,
            bus_index: None,
            bus_count: None,
            max_voltage: r.get("max_voltage"),
            voltage_pretty: None,
            freq,
            frequency_raw: freq_raw,
            is_dc,
            length_km: r.get("length_km"),
            effective_km: r.get("effective_km"),
            lat: (bbox[1] + bbox[3]) / 2.0,
            lon: (bbox[0] + bbox[2]) / 2.0,
            bbox,
            substation_names: r
                .get::<Option<Vec<String>>, _>("substation_names")
                .unwrap_or_default(),
            anchor_osm_id: sub_id.unwrap_or(cid.abs()),
            anchor_is_split: false,
            way_ids: Vec::new(),
            anomalies: Vec::new(),
        });
    }

    // Load real persisted QA anomalies so weighted min-cut seams in fast Stage 2
    // expand to the exact same anomaly nodes as full Stage 2.
    let anomaly_rows = sqlx::query(
        "SELECT sc.circuit_id,
                (e->>'nid')::bigint AS nid,
                e->>'k' AS kind,
                ARRAY(SELECT jsonb_array_elements_text(COALESCE(e->'w', '[]'::jsonb))::bigint) AS ways
         FROM power_solved_circuit sc
         CROSS JOIN LATERAL jsonb_array_elements(sc.anomalies) AS e
         WHERE sc.anomalies IS NOT NULL",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading circuit anomalies for fast Stage 2")?;
    for r in anomaly_rows {
        let cid: i64 = r.get("circuit_id");
        let nid: i64 = r.get("nid");
        let kind_str: &str = r.get("kind");
        if let (Some(&cidx), Some(kind)) =
            (cid_to_idx.get(&cid), AnomalyKind::from_db_str(kind_str))
            && nid > 0
        {
            circuits[cidx].anomalies.push(CircuitAnomaly {
                node_id: nid,
                kind,
                incident_ways: r.get::<Option<Vec<i64>>, _>("ways").unwrap_or_default(),
            });
        }
    }

    let member_rows = sqlx::query(
        "SELECT circuit_id, member_kind::text AS mk, osm_type::text AS ot, osm_id, part_idx
         FROM power_solved_circuit_member",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading power_solved_circuit_member for fast Stage 2")?;

    let mut way_circuits_map: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut split_part_circuits: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
    let mut split_ways: HashSet<i64> = HashSet::new();
    let mut sub_circuits_map: HashMap<(char, i64), Vec<i64>> = HashMap::new();

    for r in member_rows {
        let cid: i64 = r.get("circuit_id");
        let mk = r.get::<String, _>("mk").chars().next().unwrap_or('L');
        let ot = r.get::<String, _>("ot").chars().next().unwrap_or('W');
        let oid: i64 = r.get("osm_id");
        let part_idx: i64 = r.get("part_idx");

        if mk == 'L' && ot == 'W' {
            if let Some(&cidx) = cid_to_idx.get(&cid) {
                circuits[cidx].way_ids.push(oid);
                if oid < circuits[cidx].anchor_osm_id || circuits[cidx].way_ids.len() == 1 {
                    circuits[cidx].anchor_osm_id = oid;
                }
            }
            if part_idx >= 0 {
                split_ways.insert(oid);
                split_part_circuits
                    .entry((oid, part_idx))
                    .or_default()
                    .push(cid);
            } else {
                way_circuits_map.entry(oid).or_default().push(cid);
            }
        } else if mk == 'S' {
            sub_circuits_map.entry((ot, oid)).or_default().push(cid);
        }
    }
    for c in &mut circuits {
        if !c.way_ids.is_empty() && split_ways.contains(&c.anchor_osm_id) {
            c.anchor_is_split = true;
        }
    }

    // Match full Stage 2 substation membership exclusion: coarse converter yards and
    // frequency-conflicted coarse substations must not be assigned a grid_id.
    let excluded_subs: HashSet<(char, i64)> = sqlx::query(
        "SELECT osm_type::text AS ot, osm_id
         FROM power_solved_substation
         WHERE (role = 'converter' AND detail = 'coarse')
            OR note = 'frequency_conflict'",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading excluded substations for fast Stage 2")?
    .into_iter()
    .filter_map(|r| {
        Some((
            r.get::<String, _>("ot").chars().next()?,
            r.get::<i64, _>("osm_id"),
        ))
    })
    .collect();

    let edge_rows = sqlx::query(
        "SELECT circuit_a, circuit_b, link_kind, via_osm_type::text AS vt, via_osm_id, weight, is_intertie
         FROM power_solved_circuit_edge",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading power_solved_circuit_edge for fast Stage 2")?;

    let edges: Vec<SolvedCircuitEdge> = edge_rows
        .into_iter()
        .map(|r| {
            let link_kind = CircuitLinkKind::from_db_str(r.get("link_kind"));
            SolvedCircuitEdge {
                circuit_a: r.get("circuit_a"),
                circuit_b: r.get("circuit_b"),
                link_kind,
                via_osm_type: r
                    .get::<Option<String>, _>("vt")
                    .and_then(|s| s.chars().next()),
                via_osm_id: r.get("via_osm_id"),
                weight: r.get::<i32, _>("weight").max(0) as u32,
                is_intertie: r.get("is_intertie"),
            }
        })
        .collect();

    // 2. Run the SINGLE shared Stage 2 solver in circuit-only mode (`lines = &[]`).
    let load_ms = start.elapsed().as_millis() as u64;
    let t_solve = Instant::now();
    let circuit_count = circuits.len();
    let circuit_out_view = CircuitSolveOutput {
        circuits,
        members: Vec::new(),
        edges,
        substations: Vec::new(),
        line_runs: Vec::new(),
        line_run_range: Vec::new(),
        run_circuits: Vec::new(),
        line_circuits: Vec::new(),
        substation_incident_circuits: HashMap::new(),
        freq_blocked_nodes: 0,
        freq_blocked_subs: 0,
        multi_circuit_ways: 0,
        open_circuit_ways: 0,
        circuit_partitioned_nodes: 0,
    };
    let stage2 = solve_grids_from_circuits(&circuit_out_view, &[], GRID_SEEDS);
    let solve_ms = t_solve.elapsed().as_millis() as u64;

    // Track `is_intertie` edge updates so fast Stage 2 keeps boundary edges in sync.
    let mut intertie_ca = Vec::new();
    let mut intertie_cb = Vec::new();
    let mut intertie_lk = Vec::new();
    let mut intertie_vid = Vec::new();
    let mut intertie_flag = Vec::new();
    for e in &circuit_out_view.edges {
        let now_it =
            stage2
                .intertie_edges
                .contains(&(e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id));
        if now_it != e.is_intertie {
            intertie_ca.push(e.circuit_a);
            intertie_cb.push(e.circuit_b);
            intertie_lk.push(e.link_kind.as_str().to_owned());
            intertie_vid.push(e.via_osm_id);
            intertie_flag.push(now_it);
        }
    }

    // Compute exact diff against persisted `grid_id`s.
    let mut changed_cids = Vec::new();
    let mut changed_gids = Vec::new();
    for c in &circuit_out_view.circuits {
        let new_gid = stage2.circuit_grid_ids.get(&c.circuit_id).cloned();
        let prev = old_grid_ids.get(&c.circuit_id).and_then(|o| o.as_deref());
        if prev != new_gid.as_deref() {
            changed_cids.push(c.circuit_id);
            changed_gids.push(new_gid);
        }
    }
    let changed_set: HashSet<i64> = changed_cids.iter().copied().collect();

    let mut updated_mems: Vec<GridMembership> = Vec::new();
    let mut dropped_types: Vec<String> = Vec::new();
    let mut dropped_ids: Vec<i64> = Vec::new();

    if !changed_set.is_empty() {
        let mut collect_member = |osm_type: char, osm_id: i64, cids: &[i64], excluded: bool| {
            if !cids.iter().any(|c| changed_set.contains(c)) {
                return;
            }
            if excluded {
                dropped_types.push(osm_type.to_string());
                dropped_ids.push(osm_id);
                return;
            }
            let mut grids: Vec<String> = cids
                .iter()
                .filter_map(|c| stage2.circuit_grid_ids.get(c).cloned())
                .collect();
            grids.sort();
            grids.dedup();
            if let Some(primary) = grids.first().cloned() {
                let grid_ids = (grids.len() > 1).then_some(grids);
                updated_mems.push(GridMembership {
                    osm_type,
                    osm_id,
                    grid_id: primary,
                    grid_ids,
                });
            } else {
                dropped_types.push(osm_type.to_string());
                dropped_ids.push(osm_id);
            }
        };
        for (&wid, cids) in &way_circuits_map {
            collect_member('W', wid, cids, false);
        }
        for (&(stype, sid), cids) in &sub_circuits_map {
            if !(stype == 'W' && way_circuits_map.contains_key(&sid)) {
                collect_member(stype, sid, cids, excluded_subs.contains(&(stype, sid)));
            }
        }
    }

    // Collect split-way parts whose own circuit changed OR whose neighbor circuit /
    // intertie edge changed (so their embedded `circuits` JSON edges stay fresh).
    let mut split_refresh_cids: HashSet<i64> = changed_set.clone();
    for (&ca, &cb) in intertie_ca.iter().zip(intertie_cb.iter()) {
        split_refresh_cids.insert(ca);
        split_refresh_cids.insert(cb);
    }
    if !changed_set.is_empty() {
        for e in &circuit_out_view.edges {
            if changed_set.contains(&e.circuit_a) {
                split_refresh_cids.insert(e.circuit_b);
            }
            if changed_set.contains(&e.circuit_b) {
                split_refresh_cids.insert(e.circuit_a);
            }
        }
    }

    let mut split_way_ids = Vec::new();
    let mut split_part_idxs = Vec::new();
    let mut split_gids = Vec::new();
    for (&(wid, part_idx), cids) in &split_part_circuits {
        if cids.iter().any(|c| split_refresh_cids.contains(c)) {
            split_way_ids.push(wid);
            split_part_idxs.push(part_idx);
            split_gids.push(
                cids.iter()
                    .find_map(|c| stage2.circuit_grid_ids.get(c).cloned()),
            );
        }
    }

    // 3. Stage & commit minimal diff-upsert transaction using shared COPY helpers.
    let t_stage_copy = Instant::now();
    sqlx::raw_sql(DROP_FAST_STAGE2_TEMP_TABLES_SQL)
        .execute(&mut **conn)
        .await?;
    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_fast_intertie_updates (
             circuit_a bigint NOT NULL, circuit_b bigint NOT NULL,
             link_kind text NOT NULL, via_osm_id bigint NOT NULL,
             is_intertie boolean NOT NULL,
             PRIMARY KEY (circuit_a, circuit_b, link_kind, via_osm_id)
         );
         CREATE TEMP TABLE tmp_fast_stats (
             grid_id text PRIMARY KEY, name text, way_count integer NOT NULL,
             approx_km double precision NOT NULL, max_voltage integer,
             colliding_seeds text[], seams jsonb
         );
         CREATE TEMP TABLE tmp_fast_seams_raw (
             seed_a text NOT NULL, seed_b text NOT NULL,
             corridor_idx integer NOT NULL, hop_idx integer NOT NULL,
             element_kind text NOT NULL, circuit_id bigint,
             osm_type char(1), osm_id bigint,
             reason text NOT NULL, label text,
             lat double precision NOT NULL, lon double precision NOT NULL,
             bbox double precision[]
         );
         CREATE TEMP TABLE tmp_fast_seams_stage (LIKE power_grid_seams);
         ALTER TABLE tmp_fast_seams_stage ADD PRIMARY KEY (seed_a, seed_b, corridor_idx, hop_idx);
         CREATE TEMP TABLE tmp_fast_mem (
             osm_type char(1) NOT NULL, osm_id bigint NOT NULL,
             grid_id text NOT NULL, grid_ids text[],
             PRIMARY KEY (osm_type, osm_id)
         );
         CREATE TEMP TABLE tmp_fast_dropped_mem (
             osm_type char(1) NOT NULL, osm_id bigint NOT NULL,
             PRIMARY KEY (osm_type, osm_id)
         );
         CREATE TEMP TABLE tmp_fast_changed_circuits (
             circuit_id bigint PRIMARY KEY, grid_id text
         );
         CREATE TEMP TABLE tmp_fast_split_updates (
             osm_id bigint NOT NULL, part_idx bigint NOT NULL, grid_id text,
             PRIMARY KEY (osm_id, part_idx)
         );",
    )
    .execute(&mut **conn)
    .await?;

    copy_grid_stats(conn, "tmp_fast_stats", &stage2.stats).await?;
    if !stage2.seams.is_empty() {
        copy_seams_raw(conn, "tmp_fast_seams_raw", &stage2.seams).await?;
        let seams_mat_sql = format!(
            "INSERT INTO tmp_fast_seams_stage (
                 seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
                 osm_type, osm_id, reason, label, geom, bbox
             ) {};",
            seams_materialize_select_sql("tmp_fast_seams_raw")
        );
        sqlx::raw_sql(AssertSqlSafe(seams_mat_sql))
            .execute(&mut **conn)
            .await
            .context("materializing tmp_fast_seams_stage geometries")?;
    }
    copy_grid_memberships(conn, "tmp_fast_mem", &updated_mems).await?;

    if !dropped_ids.is_empty() {
        sqlx::query(
            "INSERT INTO tmp_fast_dropped_mem (osm_type, osm_id)
             SELECT osm_type::char(1), osm_id
             FROM unnest($1::text[], $2::bigint[]) AS u(osm_type, osm_id)
             ON CONFLICT DO NOTHING",
        )
        .bind(&dropped_types)
        .bind(&dropped_ids)
        .execute(&mut **conn)
        .await?;
    }
    if !changed_cids.is_empty() {
        sqlx::query(
            "INSERT INTO tmp_fast_changed_circuits (circuit_id, grid_id)
             SELECT circuit_id, grid_id FROM unnest($1::bigint[], $2::text[]) AS u(circuit_id, grid_id)",
        )
        .bind(&changed_cids)
        .bind(&changed_gids)
        .execute(&mut **conn)
        .await?;
    }
    if !split_way_ids.is_empty() {
        sqlx::query(
            "INSERT INTO tmp_fast_split_updates (osm_id, part_idx, grid_id)
             SELECT osm_id, part_idx, grid_id
             FROM unnest($1::bigint[], $2::bigint[], $3::text[]) AS u(osm_id, part_idx, grid_id)",
        )
        .bind(&split_way_ids)
        .bind(&split_part_idxs)
        .bind(&split_gids)
        .execute(&mut **conn)
        .await?;
    }
    if !intertie_ca.is_empty() {
        sqlx::query(
            "INSERT INTO tmp_fast_intertie_updates (circuit_a, circuit_b, link_kind, via_osm_id, is_intertie)
             SELECT circuit_a, circuit_b, link_kind, via_osm_id, is_intertie
             FROM unnest($1::bigint[], $2::bigint[], $3::text[], $4::bigint[], $5::boolean[])
                  AS u(circuit_a, circuit_b, link_kind, via_osm_id, is_intertie)",
        )
        .bind(&intertie_ca)
        .bind(&intertie_cb)
        .bind(&intertie_lk)
        .bind(&intertie_vid)
        .bind(&intertie_flag)
        .execute(&mut **conn)
        .await?;
    }

    let stage_copy_ms = t_stage_copy.elapsed().as_millis() as u64;
    let t_commit = Instant::now();

    let fast_edges_select = circuit_edges_agg_select_sql(
        "power_solved_circuit",
        "power_solved_circuit_edge",
        Some("tmp_fast_edge_scope"),
    );
    let fast_summary_upsert = circuit_summary_insert_sql(
        "power_circuit_summary",
        "power_solved_circuit",
        "power_solved_circuit_member",
        "tmp_fast_edges",
        Some("tmp_fast_affected_keys"),
        true,
    );
    let split_jsonb_expr = split_circuit_jsonb_expr();
    let upsert_stats = diff_upsert_grid_stats_sql("tmp_fast_stats");
    let upsert_seams = diff_upsert_seams_sql("tmp_fast_seams_stage");
    let commit_sql = format!(
        "BEGIN;
         UPDATE power_solved_circuit sc
         SET grid_id = u.grid_id
         FROM tmp_fast_changed_circuits u
         WHERE sc.circuit_id = u.circuit_id AND sc.grid_id IS DISTINCT FROM u.grid_id;

         UPDATE power_solved_circuit_edge e
         SET is_intertie = u.is_intertie
         FROM tmp_fast_intertie_updates u
         WHERE e.circuit_a = u.circuit_a AND e.circuit_b = u.circuit_b
           AND e.link_kind = u.link_kind AND e.via_osm_id = u.via_osm_id
           AND e.is_intertie IS DISTINCT FROM u.is_intertie;

         DELETE FROM power_grid_membership m
         WHERE EXISTS (
             SELECT 1 FROM tmp_fast_dropped_mem d WHERE d.osm_type = m.osm_type AND d.osm_id = m.osm_id
         );

         INSERT INTO power_grid_membership (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grid_id, grid_ids FROM tmp_fast_mem
         ON CONFLICT (osm_type, osm_id) DO UPDATE
         SET grid_id = EXCLUDED.grid_id, grid_ids = EXCLUDED.grid_ids
         WHERE power_grid_membership.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_membership.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids;

         CREATE TEMP TABLE tmp_fast_affected_keys ON COMMIT DROP AS
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_fast_changed_circuits fc ON fc.circuit_id = m.circuit_id
         WHERE m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM power_solved_circuit_edge e
         JOIN tmp_fast_changed_circuits fc ON fc.circuit_id = e.circuit_a
         JOIN power_solved_circuit_member m ON m.circuit_id = e.circuit_b AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM power_solved_circuit_edge e
         JOIN tmp_fast_changed_circuits fc ON fc.circuit_id = e.circuit_b
         JOIN power_solved_circuit_member m ON m.circuit_id = e.circuit_a AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM tmp_fast_intertie_updates iu
         JOIN power_solved_circuit_member m ON m.circuit_id = iu.circuit_a AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
         FROM tmp_fast_intertie_updates iu
         JOIN power_solved_circuit_member m ON m.circuit_id = iu.circuit_b AND m.part_idx = -1;

         CREATE TEMP TABLE tmp_fast_edge_scope (circuit_id bigint PRIMARY KEY) ON COMMIT DROP;
         INSERT INTO tmp_fast_edge_scope (circuit_id)
         SELECT DISTINCT m.circuit_id
         FROM tmp_fast_affected_keys ak
         JOIN power_solved_circuit_member m
           ON m.member_kind = ak.member_kind AND m.osm_type = ak.osm_type
          AND m.osm_id = ak.osm_id AND m.part_idx = -1
         UNION
         SELECT DISTINCT m.circuit_id
         FROM tmp_fast_split_updates u
         JOIN power_solved_circuit_member m
           ON m.member_kind = 'L' AND m.osm_type = 'W'
          AND m.osm_id = u.osm_id AND m.part_idx = u.part_idx;

         CREATE TEMP TABLE tmp_fast_edges (
             circuit_id bigint PRIMARY KEY,
             edge_count integer NOT NULL,
             edges jsonb NOT NULL
         ) ON COMMIT DROP;
         INSERT INTO tmp_fast_edges (circuit_id, edge_count, edges)
         {fast_edges_select};

         UPDATE power_grid_line_split sp
         SET grid_id = u.grid_id,
             circuits = (
                 SELECT jsonb_agg({split_jsonb_expr} ORDER BY sc.circuit_id)::text
                 FROM power_solved_circuit_member m
                 JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
                 LEFT JOIN tmp_fast_edges ce ON ce.circuit_id = sc.circuit_id
                 WHERE m.member_kind = 'L' AND m.osm_type = 'W'
                   AND m.osm_id = sp.osm_id AND m.part_idx = sp.part_idx
             )
         FROM tmp_fast_split_updates u
         WHERE sp.osm_id = u.osm_id AND sp.part_idx = u.part_idx;

         {upsert_stats};
         {upsert_seams};
         {fast_summary_upsert};
         COMMIT;"
    );
    sqlx::raw_sql(AssertSqlSafe(commit_sql))
        .execute(&mut **conn)
        .await
        .context("committing fast Stage 2 circuit-graph solve")?;
    let commit_ms = t_commit.elapsed().as_millis() as u64;

    sqlx::raw_sql(DROP_FAST_STAGE2_TEMP_TABLES_SQL)
        .execute(&mut **conn)
        .await
        .context("dropping fast Stage 2 temp tables")?;

    let summary = FastStage2Summary {
        circuits: circuit_count,
        circuits_changed: changed_cids.len(),
        grids: stage2.stats.len(),
        collisions: stage2.seed_collisions,
        elapsed_ms: start.elapsed().as_millis() as u64,
    };
    info!(
        circuits = summary.circuits,
        circuits_changed = summary.circuits_changed,
        grids = summary.grids,
        collisions = summary.collisions,
        load_ms,
        solve_ms,
        stage_copy_ms,
        commit_ms,
        elapsed_ms = summary.elapsed_ms,
        "fast non-spatial Stage 2 circuit-graph solve complete"
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::super::circuits::{LineInput, SubstationDetail, SubstationInput, SubstationRole};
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
            link_kind: "shared_node".to_owned(),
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
                voltage_pretty: Some("230 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                normally_open: false,
                is_switchable: false,
                line_subtype: None,
                operator: None,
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
                voltage_pretty: Some("230 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                normally_open: false,
                is_switchable: false,
                line_subtype: None,
                operator: None,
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
            voltage_pretty: Some("230 kV".to_owned()),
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
