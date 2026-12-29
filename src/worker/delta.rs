use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{PgPool, Row};
use tracing::{info, warn};

use super::circuits::{
    BarrierKind, CircuitLinkKind, CircuitSolveOutput, LineInput, MappedCircuitInput,
    MappedRelationKind, OpenReason, SolvedCircuit, SolvedCircuitEdge, SolvedCircuitKind,
    SolvedCircuitMember, SubstationInput, SubstationMode, solve_circuits,
};
use super::grids::{
    CORE_MIN_VOLTAGE, Dsu, GRID_SEEDS, GRID_SOLVE_ADVISORY_LOCK_KEY, GridSeed, GridStatRow,
    LineFreq, PersistedSeamRow, Stage2Topology, classify_frequency, copy_escape,
    copy_escape_text_array, copy_f64_array, format_seams_summary_json, haversine_km,
    partition_split_way,
};
use super::seams::{SeamAnchor, SeamCut, find_weighted_circuit_seams};

/// Maximum number of ways pulled into a single Stage 1 delta neighborhood
/// before falling back to a full Stage 1 + Stage 2 reconciliation pass.
pub const MAX_DELTA_WAYS: usize = 5_000;

/// Minimum corridor length (km) for unnamed grids (matches `grids.rs`).
const MIN_UNNAMED_KM: f64 = 10.0;

/// Maximum weighted min-cut corridors persisted per colliding seed pair.
const MAX_PERSISTED_SEAM_CORRIDORS: usize = 25;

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

/// Topological fingerprint of a solved circuit used to decide whether a Stage 1
/// delta edit requires running Fast Stage 2.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CircuitTopoSig {
    pub circuit_id: i64,
    pub active_ac: bool,
    pub normally_open: bool,
    pub freq: LineFreq,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct EdgeTopoSig {
    pub circuit_a: i64,
    pub circuit_b: i64,
    pub link_kind: String,
    pub via_osm_id: i64,
}

/// Determine whether a Stage 1 delta pass changed electrical topology (requiring
/// Stage 2) vs. pure metadata/geometry (allowing Stage 2 to be skipped).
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

/// Partition Stage 1 circuits solved on a closed local subgraph (`owned ∪ halo`)
/// into `owned` circuits (any circuit touching an owned way, owned substation,
/// or owned mapped relation) vs. untouched `halo` circuits.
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

/// Execute a real-time Stage 1 delta pass for pending rows in `power_grid_dirty`.
///
/// Expands dirty primitives to a closed local neighborhood (stopping at
/// substations and mapped circuits) plus a 1-hop halo, runs `solve_circuits`
/// verbatim on that local subgraph, and atomically diff-upserts only the owned
/// circuits, edges, split ways, and `power_circuit_summary` entries.
pub async fn try_run_delta_circuit_pass(pool: &PgPool) -> Result<DeltaCircuitOutcome> {
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for Stage 1 delta pass")?;

    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .context("acquiring advisory lock for Stage 1 delta pass")?;
    if !locked {
        return Ok(DeltaCircuitOutcome::Locked);
    }

    let result = run_delta_circuit_pass_locked(&mut conn).await;
    if result.is_err() {
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
    }
    let unlock_res = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .execute(&mut *conn)
        .await;
    if let Err(err) = unlock_res {
        warn!(%err, "failed to release advisory lock after delta pass; closing connection");
        let _ = conn.close().await;
    }
    result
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

    let dirty_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM power_grid_dirty WHERE dirty_at <= $1::timestamptz")
            .bind(&delta_started_at)
            .fetch_one(&mut **conn)
            .await?;
    if dirty_rows == 0 {
        return Ok(DeltaCircuitOutcome::NothingDirty);
    }

    let has_slim_ways: bool =
        sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await?;
    if !has_slim_ways {
        // Without slim node arrays, fall back to full solve.
        return Ok(DeltaCircuitOutcome::NeedsFullSolve {
            reason: "no_planet_osm_ways",
        });
    }

    // 1. Expand dirty rows into a closed local owned neighborhood + 1-hop halo.
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_delta_params, tmp_delta_dirty, tmp_delta_seed_ways, tmp_delta_seed_subs,
                              tmp_delta_owned_ways, tmp_delta_owned_subs, tmp_delta_owned_mapped,
                              tmp_delta_old_owned, tmp_delta_halo_cids,
                              tmp_delta_scope_ways, tmp_delta_scope_subs, tmp_delta_scope_mapped,
                              tmp_delta_barrier_pts, tmp_delta_conv_nodes, tmp_delta_conv_polys,
                              tmp_delta_dc_subs, tmp_delta_fine_subs,
                              tmp_delta_new_circuit, tmp_delta_new_member, tmp_delta_new_edge,
                              tmp_delta_split_raw, tmp_delta_split_stage;",
    )
    .execute(&mut **conn)
    .await?;

    sqlx::query(
        "CREATE TEMP TABLE tmp_delta_params AS
         SELECT $1::timestamptz AS started_at, $2::integer AS min_v, $3::integer AS max_ways",
    )
    .bind(&delta_started_at)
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
           ON d.table_kind IN ('G', 'P')
          AND d.geom IS NOT NULL
          AND ST_DWithin(l.geom, d.geom, 30)
          AND (
              (l.kind IN ('line', 'cable') AND (l.max_voltage >= (SELECT min_v FROM tmp_delta_params) OR l.is_dc))
              OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay')
          )
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_seed_subs (
             osm_type char(1) NOT NULL,
             osm_id   bigint NOT NULL,
             PRIMARY KEY (osm_type, osm_id)
         );
         INSERT INTO tmp_delta_seed_subs (osm_type, osm_id)
         SELECT osm_type::char(1), osm_id FROM tmp_delta_dirty WHERE table_kind = 'G'
         UNION
         SELECT poly.osm_type, poly.osm_id
         FROM tmp_delta_dirty d
         JOIN power_polygon poly
           ON d.table_kind IN ('L', 'P')
          AND d.geom IS NOT NULL
          AND poly.kind = 'substation'
          AND ST_DWithin(poly.geom, d.geom, 30)
         UNION
         SELECT poly.osm_type, poly.osm_id
         FROM tmp_delta_seed_ways sw
         JOIN power_line l ON l.osm_id = sw.osm_id
         JOIN power_polygon poly
           ON poly.kind = 'substation'
          AND ST_DWithin(poly.geom, l.geom, 30)
         ON CONFLICT DO NOTHING;

         -- Find all previously solved circuits touching seed ways, seed subs, or dirty mapped circuits.
         CREATE TEMP TABLE tmp_delta_old_owned (circuit_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_old_owned (circuit_id)
         SELECT m.circuit_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_seed_ways sw
           ON m.member_kind = 'L' AND m.osm_type = 'W' AND m.osm_id = sw.osm_id
         UNION
         SELECT m.circuit_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_seed_subs ss
           ON m.member_kind = 'S' AND m.osm_type = ss.osm_type AND m.osm_id = ss.osm_id
         UNION
         SELECT d.osm_id
         FROM tmp_delta_dirty d
         JOIN power_solved_circuit sc ON d.table_kind = 'C' AND sc.circuit_id = d.osm_id
         ON CONFLICT DO NOTHING;

         -- Pull in all ways/subs/mapped-relations of old_owned.
         CREATE TEMP TABLE tmp_delta_owned_ways (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_owned_ways (osm_id)
         SELECT osm_id FROM tmp_delta_seed_ways
         UNION
         SELECT m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
         ON CONFLICT DO NOTHING;

         -- Transitive bounded expansion across shared-node unmapped ways (stopping at mapped circuits
         -- and capped at max_ways + 1 so large edits cleanly fall back to full solve).
         WITH RECURSIVE unmapped_walk(osm_id, depth) AS (
             SELECT ow.osm_id, 0
             FROM tmp_delta_owned_ways ow
             UNION
             SELECT l2.osm_id, uw.depth + 1
             FROM unmapped_walk uw
             JOIN power_line l1 ON l1.osm_id = uw.osm_id
             JOIN planet_osm_ways w1 ON w1.id = uw.osm_id
             JOIN power_line l2
               ON l2.osm_id <> uw.osm_id
              AND ST_Intersects(l2.geom, l1.geom)
              AND (
                  (l2.kind IN ('line', 'cable') AND NOT l2.is_dc AND NOT l2.disused AND NOT l2.construction AND l2.max_voltage >= (SELECT min_v FROM tmp_delta_params))
                  OR COALESCE(l2.line_subtype, '') IN ('busbar', 'bay')
              )
             JOIN planet_osm_ways w2 ON w2.id = l2.osm_id AND w2.nodes && w1.nodes
             WHERE uw.depth < 16
               AND NOT EXISTS (
                   SELECT 1 FROM power_solved_circuit_member m
                   JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
                   WHERE m.member_kind = 'L' AND m.osm_type = 'W' AND m.osm_id = l2.osm_id
                     AND NOT sc.is_synthetic
               )
         )
         INSERT INTO tmp_delta_owned_ways (osm_id)
         SELECT DISTINCT osm_id
         FROM unmapped_walk
         LIMIT (SELECT max_ways + 1 FROM tmp_delta_params)
         ON CONFLICT DO NOTHING;

         -- Include any previously solved circuits owning those newly touched ways so no synthetic
         -- circuit is partially cut in half.
         INSERT INTO tmp_delta_old_owned (circuit_id)
         SELECT DISTINCT m.circuit_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_owned_ways ow
           ON m.member_kind = 'L' AND m.osm_type = 'W' AND m.osm_id = ow.osm_id
         ON CONFLICT DO NOTHING;

         INSERT INTO tmp_delta_owned_ways (osm_id)
         SELECT DISTINCT m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_owned_subs (
             osm_type char(1) NOT NULL,
             osm_id   bigint NOT NULL,
             PRIMARY KEY (osm_type, osm_id)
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
           ON poly.kind = 'substation'
          AND ST_DWithin(poly.geom, l.geom, 15)
         ON CONFLICT DO NOTHING;

         -- Pull in any substation circuits on owned_subs into old_owned so substation re-solving is complete.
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
         SELECT pc.osm_id
         FROM power_circuit pc
         WHERE pc.way_ids && ARRAY(SELECT osm_id FROM tmp_delta_owned_ways)
         ON CONFLICT DO NOTHING;

         -- 1-hop halo circuits adjacent to old_owned_circuits (read-only boundary for edge preservation).
         CREATE TEMP TABLE tmp_delta_halo_cids (circuit_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_halo_cids (circuit_id)
         SELECT e.circuit_b
         FROM power_solved_circuit_edge e
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = e.circuit_a
         WHERE NOT EXISTS (SELECT 1 FROM tmp_delta_old_owned x WHERE x.circuit_id = e.circuit_b)
         UNION
         SELECT e.circuit_a
         FROM power_solved_circuit_edge e
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = e.circuit_b
         WHERE NOT EXISTS (SELECT 1 FROM tmp_delta_old_owned x WHERE x.circuit_id = e.circuit_a)
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_scope_ways (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_scope_ways (osm_id)
         SELECT osm_id FROM tmp_delta_owned_ways
         UNION
         SELECT m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_halo_cids h ON h.circuit_id = m.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
         UNION
         SELECT unnest(pc.way_ids)
         FROM power_circuit pc
         JOIN tmp_delta_owned_mapped om ON om.osm_id = pc.osm_id
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_scope_subs (
             osm_type char(1) NOT NULL,
             osm_id   bigint NOT NULL,
             PRIMARY KEY (osm_type, osm_id)
         );
         INSERT INTO tmp_delta_scope_subs (osm_type, osm_id)
         SELECT osm_type, osm_id FROM tmp_delta_owned_subs
         UNION
         SELECT m.osm_type, m.osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_halo_cids h ON h.circuit_id = m.circuit_id
         WHERE m.member_kind = 'S'
         ON CONFLICT DO NOTHING;

         CREATE TEMP TABLE tmp_delta_scope_mapped (osm_id bigint PRIMARY KEY);
         INSERT INTO tmp_delta_scope_mapped (osm_id)
         SELECT osm_id FROM tmp_delta_owned_mapped
         UNION
         SELECT circuit_id FROM tmp_delta_halo_cids WHERE circuit_id > 0
         UNION
         SELECT pc.osm_id
         FROM power_circuit pc
         WHERE pc.way_ids && ARRAY(SELECT osm_id FROM tmp_delta_scope_ways)
         ON CONFLICT DO NOTHING;",
    )
    .execute(&mut **conn)
    .await
    .context("expanding closed Stage 1 delta scope")?;

    let scope_way_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tmp_delta_scope_ways")
            .fetch_one(&mut **conn)
            .await?;
    if scope_way_count as usize > MAX_DELTA_WAYS {
        return Ok(DeltaCircuitOutcome::NeedsFullSolve {
            reason: "delta_scope_exceeded_limit",
        });
    }

    // Load owned sets + old topological signatures & existing grid_ids for change detection.
    let owned_ways: HashSet<i64> =
        sqlx::query_scalar("SELECT osm_id FROM tmp_delta_owned_ways")
            .fetch_all(&mut **conn)
            .await?
            .into_iter()
            .collect();
    let owned_subs: HashSet<(char, i64)> = sqlx::query(
        "SELECT osm_type::text AS osm_type, osm_id FROM tmp_delta_owned_subs",
    )
    .fetch_all(&mut **conn)
    .await?
    .into_iter()
    .filter_map(|r| {
        let t = r.get::<String, _>("osm_type").chars().next()?;
        Some((t, r.get::<i64, _>("osm_id")))
    })
    .collect();
    let owned_mapped: HashSet<i64> =
        sqlx::query_scalar("SELECT osm_id FROM tmp_delta_owned_mapped")
            .fetch_all(&mut **conn)
            .await?
            .into_iter()
            .collect();

    let old_owned_rows = sqlx::query(
        "SELECT sc.circuit_id, sc.kind, sc.normally_open, sc.is_dc, sc.frequency,
                sc.max_voltage, sc.grid_id
         FROM power_solved_circuit sc
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = sc.circuit_id",
    )
    .fetch_all(&mut **conn)
    .await?;

    let mut old_sigs: Vec<CircuitTopoSig> = Vec::with_capacity(old_owned_rows.len());
    let mut existing_grid_ids: HashMap<i64, String> = HashMap::new();
    for r in old_owned_rows {
        let cid: i64 = r.get("circuit_id");
        let kind_str: &str = r.get("kind");
        let normally_open: bool = r.get("normally_open");
        let is_dc: bool = r.get("is_dc");
        let freq = classify_frequency(r.get::<Option<&str>, _>("frequency"));
        let max_v: Option<i32> = r.get("max_voltage");
        let active_ac = !normally_open
            && !is_dc
            && !matches!(freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed)
            && (matches!(kind_str, "synthetic_bus_fine" | "synthetic_bus_coarse")
                || max_v.is_none_or(|v| v >= CORE_MIN_VOLTAGE));
        old_sigs.push(CircuitTopoSig {
            circuit_id: cid,
            active_ac,
            normally_open,
            freq,
        });
        if let Some(gid) = r.get::<Option<String>, _>("grid_id") {
            existing_grid_ids.insert(cid, gid);
        }
    }

    let old_edges: Vec<EdgeTopoSig> = sqlx::query(
        "SELECT e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id
         FROM power_solved_circuit_edge e
         WHERE EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = e.circuit_a)
            OR EXISTS (SELECT 1 FROM tmp_delta_old_owned oo WHERE oo.circuit_id = e.circuit_b)",
    )
    .fetch_all(&mut **conn)
    .await?
    .into_iter()
    .map(|r| EdgeTopoSig {
        circuit_a: r.get("circuit_a"),
        circuit_b: r.get("circuit_b"),
        link_kind: r.get("link_kind"),
        via_osm_id: r.get("via_osm_id"),
    })
    .collect();

    // 2. Fetch local Stage 1 inputs (barriers, crossings, substations, lines, mapped circuits)
    //    scoped strictly to `tmp_delta_scope_ways` and `tmp_delta_scope_subs`.
    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_delta_barrier_pts AS
         WITH scope_geoms AS (
             SELECT geom FROM power_line l JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id
             UNION ALL
             SELECT geom FROM power_polygon p
             JOIN tmp_delta_scope_subs ss ON ss.osm_type = p.osm_type AND ss.osm_id = p.osm_id
         )
         SELECT DISTINCT ON (p.osm_type, p.osm_id)
             p.osm_type,
             p.osm_id,
             p.kind,
             CASE
                 WHEN p.kind = 'converter' THEN 'converter'
                 WHEN p.osm_type = 'N' AND p.normally_open AND p.kind = 'switch' THEN 'switch'
                 WHEN p.osm_type = 'N' AND p.normally_open AND p.kind IN ('insulator', 'portal', 'tower', 'pole') THEN 'jumper_no'
                 ELSE NULL
             END AS barrier_kind,
             (
                 p.kind = 'converter'
                 OR (p.osm_type = 'N' AND p.normally_open AND p.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole'))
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
            OR (p.osm_type = 'N' AND p.normally_open AND p.kind IN ('switch', 'insulator', 'portal', 'tower', 'pole'))
            OR (
                p.osm_type = 'N'
                AND p.line_management IS NOT NULL
                AND 'cross' = ANY(string_to_array(lower(replace(p.line_management, ' ', '')), ';'))
            );
         CREATE INDEX ON tmp_delta_barrier_pts USING gist (geom);

         CREATE TEMP TABLE tmp_delta_conv_nodes AS
         SELECT c.osm_id AS nid, c.geom
         FROM tmp_delta_barrier_pts c
         WHERE c.kind = 'converter' AND c.osm_type = 'N'
         UNION
         SELECT unnest(w.nodes) AS nid, c.geom
         FROM tmp_delta_barrier_pts c
         JOIN planet_osm_ways w ON w.id = c.osm_id
         WHERE c.kind = 'converter' AND c.osm_type = 'W';

         CREATE TEMP TABLE tmp_delta_conv_polys AS
         WITH raw_conv AS (
             SELECT poly.osm_type, poly.osm_id, poly.geom
             FROM power_polygon poly
             JOIN tmp_delta_scope_subs ss ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id
             WHERE poly.kind = 'substation'
               AND power_substation_has_any(poly.substation, ARRAY['converter'])
             UNION
             SELECT poly.osm_type, poly.osm_id, poly.geom
             FROM tmp_delta_barrier_pts c
             JOIN power_polygon poly
               ON poly.kind = 'substation' AND ST_DWithin(poly.geom, c.geom, 30)
             JOIN tmp_delta_scope_subs ss ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id
             WHERE c.kind = 'converter'
         )
         SELECT cp.osm_type, cp.osm_id, cp.geom
         FROM raw_conv cp
         WHERE NOT EXISTS (
             SELECT 1
             FROM tmp_delta_conv_nodes cn
             JOIN power_line l ON ST_Intersects(cp.geom, l.geom) AND NOT l.disused AND NOT l.construction
             JOIN planet_osm_ways w ON w.id = l.osm_id
             WHERE ST_Intersects(cp.geom, cn.geom) AND cn.nid = ANY(w.nodes)
         );

         CREATE TEMP TABLE tmp_delta_dc_subs AS
         SELECT DISTINCT poly.osm_type, poly.osm_id
         FROM power_polygon poly
         JOIN tmp_delta_scope_subs ss ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id
         JOIN power_line dc
           ON dc.is_dc AND NOT dc.disused AND NOT dc.construction
          AND (ST_DWithin(poly.geom, ST_StartPoint(dc.geom), 30) OR ST_DWithin(poly.geom, ST_EndPoint(dc.geom), 30))
         WHERE poly.kind = 'substation' AND NOT poly.disused AND NOT poly.construction;",
    )
    .execute(&mut **conn)
    .await
    .context("materializing scoped delta barrier tables")?;

    let mut blocked_nodes: HashMap<i64, BarrierKind> = HashMap::new();
    for r in sqlx::query(
        "SELECT osm_id AS nid, barrier_kind FROM tmp_delta_barrier_pts WHERE osm_type = 'N' AND is_barrier
         UNION ALL
         SELECT nid, 'converter'::text FROM tmp_delta_conv_nodes",
    )
    .fetch_all(&mut **conn)
    .await?
    {
        let nid: i64 = r.get("nid");
        let bkind = match r.get::<Option<&str>, _>("barrier_kind") {
            Some("converter") => BarrierKind::Converter,
            Some("jumper_no") => BarrierKind::JumperNo,
            _ => BarrierKind::Switch,
        };
        blocked_nodes.entry(nid).or_insert(bkind);
    }

    for nid in sqlx::query_scalar::<_, i64>(
        "SELECT pt.osm_id
         FROM tmp_delta_conv_polys cp
         JOIN power_point pt ON ST_Intersects(cp.geom, pt.geom)
         WHERE pt.osm_type = 'N'
         UNION
         SELECT w.nodes[(dp).path[1]]
         FROM tmp_delta_conv_polys cp
         JOIN power_line l
           ON l.kind IN ('line', 'cable')
          AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
          AND l.max_voltage >= $1 AND ST_Intersects(cp.geom, l.geom)
         JOIN planet_osm_ways w ON w.id = l.osm_id
         CROSS JOIN LATERAL ST_DumpPoints(l.geom) AS dp
         WHERE ST_Intersects(cp.geom, (dp).geom) AND w.nodes[(dp).path[1]] IS NOT NULL",
    )
    .bind(CORE_MIN_VOLTAGE)
    .fetch_all(&mut **conn)
    .await?
    {
        blocked_nodes
            .entry(nid)
            .or_insert(BarrierKind::OpaqueConverterYard);
    }

    let crossing_nodes: HashSet<i64> =
        sqlx::query_scalar("SELECT osm_id FROM tmp_delta_barrier_pts WHERE is_crossing")
            .fetch_all(&mut **conn)
            .await?
            .into_iter()
            .collect();

    let sub_rows = sqlx::query(
        "WITH scoped_lines AS (
             SELECT l.osm_id, l.geom
             FROM power_line l
             JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
               AND l.max_voltage >= $1
         ),
         bulk_endpoints AS (
             SELECT osm_id, true AS is_start, ST_StartPoint(geom) AS pt FROM scoped_lines
             UNION ALL
             SELECT osm_id, false AS is_start, ST_EndPoint(geom) AS pt FROM scoped_lines
         ),
         sub_hits AS (
             SELECT
                 poly.osm_type,
                 poly.osm_id,
                 poly.geom,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start) AS way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start) AS way_is_start,
                 array_agg(e.osm_id ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_ids,
                 array_agg(e.is_start ORDER BY e.osm_id, e.is_start)
                     FILTER (WHERE ST_Intersects(poly.geom, e.pt)) AS inner_way_is_start
             FROM power_polygon poly
             JOIN tmp_delta_scope_subs ss ON ss.osm_type = poly.osm_type AND ss.osm_id = poly.osm_id
             JOIN bulk_endpoints e ON ST_DWithin(poly.geom, e.pt, 15)
             WHERE poly.kind = 'substation'
               AND NOT poly.disused AND NOT poly.construction
               AND NOT power_substation_has_any(poly.substation, ARRAY['converter', 'traction', 'transition'])
               AND NOT EXISTS (
                   SELECT 1 FROM tmp_delta_conv_polys cp
                   WHERE cp.osm_type = poly.osm_type AND cp.osm_id = poly.osm_id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM tmp_delta_dc_subs ds
                   WHERE ds.osm_type = poly.osm_type AND ds.osm_id = poly.osm_id
               )
             GROUP BY poly.osm_type, poly.osm_id, poly.geom
         ),
         sub_classified AS (
             SELECT
                 s.osm_type::text AS osm_type,
                 s.osm_id,
                 s.geom,
                 EXISTS (
                     SELECT 1 FROM power_line b
                     WHERE b.kind IN ('line', 'cable')
                       AND NOT b.disused AND NOT b.construction
                       AND ST_Intersects(s.geom, b.geom)
                       AND (
                           COALESCE(b.line_subtype, '') IN ('busbar', 'bay')
                           OR (b.max_voltage >= $1 AND ST_Covers(s.geom, b.geom))
                       )
                 ) AS has_internal_wiring,
                 (
                     EXISTS (
                         SELECT 1 FROM power_line b
                         WHERE b.kind IN ('line', 'cable')
                           AND NOT b.disused AND NOT b.construction
                           AND b.normally_open AND ST_Intersects(s.geom, b.geom)
                     )
                     OR EXISTS (
                         SELECT 1 FROM tmp_delta_barrier_pts bp
                         WHERE bp.is_barrier
                           AND (ST_Intersects(s.geom, bp.geom) OR (bp.kind = 'converter' AND ST_DWithin(s.geom, bp.geom, 30)))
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
             sc.has_internal_wiring,
             sc.has_barriers,
             CASE
                 WHEN (sc.has_internal_wiring OR sc.has_barriers) AND sc.inner_way_ids IS NOT NULL
                 THEN sc.inner_way_ids
                 ELSE sc.way_ids
             END AS way_ids,
             CASE
                 WHEN (sc.has_internal_wiring OR sc.has_barriers) AND sc.inner_way_ids IS NOT NULL
                 THEN sc.inner_way_is_start
                 ELSE sc.way_is_start
             END AS way_is_start
         FROM sub_classified sc
         LEFT JOIN power_point pt
           ON pt.osm_type = sc.osm_type::char(1) AND pt.osm_id = sc.osm_id",
    )
    .bind(CORE_MIN_VOLTAGE)
    .fetch_all(&mut **conn)
    .await
    .context("fetching scoped delta substations")?;

    let mut substations: Vec<SubstationInput> = Vec::with_capacity(sub_rows.len());
    let mut fine_types: Vec<String> = Vec::new();
    let mut fine_ids: Vec<i64> = Vec::new();

    for r in sub_rows {
        let t_str: String = r.get("osm_type");
        let Some(osm_type) = t_str.chars().next() else {
            continue;
        };
        let osm_id: i64 = r.get("osm_id");
        let has_wiring: bool = r.get("has_internal_wiring");
        let has_barriers: bool = r.get("has_barriers");
        let mode = if has_wiring || has_barriers {
            fine_types.push(t_str.clone());
            fine_ids.push(osm_id);
            SubstationMode::Fine { has_barriers }
        } else {
            SubstationMode::Coarse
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
            mode,
            way_ends: way_ids
                .into_iter()
                .zip(way_is_start)
                .map(|(w, s)| (w, Some(s)))
                .collect(),
        });
    }

    sqlx::query(
        "CREATE TEMP TABLE tmp_delta_fine_subs AS
         SELECT p.osm_type, p.osm_id, p.geom, ST_Area(p.geom) AS area
         FROM unnest($1::text[], $2::bigint[]) AS f(osm_type, osm_id)
         JOIN power_polygon p ON p.osm_type = f.osm_type::char(1) AND p.osm_id = f.osm_id",
    )
    .bind(&fine_types)
    .bind(&fine_ids)
    .execute(&mut **conn)
    .await?;
    sqlx::raw_sql("CREATE INDEX ON tmp_delta_fine_subs USING gist (geom);")
        .execute(&mut **conn)
        .await?;

    let line_rows = sqlx::query(
        "SELECT
             l.osm_id,
             l.max_voltage,
             l.voltage_pretty,
             l.frequency,
             l.is_dc,
             l.line_subtype,
             l.operator,
             ST_Length(l.geom) * cos(radians(ST_Y(ST_Transform(ST_StartPoint(l.geom), 4326)))) / 1000.0 AS length_km,
             ST_X(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lon,
             ST_Y(ST_Transform(ST_PointOnSurface(l.geom), 4326)) AS lat,
             ST_XMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS west,
             ST_YMin(ST_Transform(ST_Envelope(l.geom), 4326)) AS south,
             ST_XMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS east,
             ST_YMax(ST_Transform(ST_Envelope(l.geom), 4326)) AS north,
             w.nodes,
             fs.sub_type,
             fs.sub_id
         FROM power_line l
         JOIN tmp_delta_scope_ways sw ON sw.osm_id = l.osm_id
         LEFT JOIN planet_osm_ways w ON w.id = l.osm_id
         LEFT JOIN LATERAL (
             SELECT f.osm_type::text AS sub_type, f.osm_id AS sub_id
             FROM tmp_delta_fine_subs f
             WHERE ST_Intersects(f.geom, l.geom)
               AND (COALESCE(l.line_subtype, '') IN ('busbar', 'bay') OR ST_Covers(f.geom, l.geom))
             ORDER BY f.area ASC
             LIMIT 1
         ) fs ON true
         WHERE l.kind IN ('line', 'cable')
           AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
           AND (
               l.max_voltage >= $1
               OR (COALESCE(l.line_subtype, '') IN ('busbar', 'bay') AND fs.sub_id IS NOT NULL)
           )
           AND NOT EXISTS (
               SELECT 1 FROM tmp_delta_conv_polys cp
               WHERE ST_Intersects(cp.geom, l.geom)
                 AND (ST_Within(l.geom, ST_Buffer(cp.geom, 10)) OR COALESCE(l.line_subtype, '') IN ('busbar', 'bay'))
           )",
    )
    .bind(CORE_MIN_VOLTAGE)
    .fetch_all(&mut **conn)
    .await
    .context("fetching scoped delta lines")?;

    let mut lines: Vec<LineInput> = Vec::with_capacity(line_rows.len());
    for r in line_rows {
        let freq_raw: Option<String> = r.get("frequency");
        let freq = classify_frequency(freq_raw.as_deref());
        if matches!(freq, LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed) {
            continue;
        }
        let lat: f64 = r.get::<Option<f64>, _>("lat").unwrap_or(0.0);
        let lon: f64 = r.get::<Option<f64>, _>("lon").unwrap_or(0.0);
        let in_substation = match (
            r.get::<Option<String>, _>("sub_type"),
            r.get::<Option<i64>, _>("sub_id"),
        ) {
            (Some(t), Some(id)) => t.chars().next().map(|ch| (ch, id)),
            _ => None,
        };
        lines.push(LineInput {
            osm_id: r.get("osm_id"),
            max_voltage: r.get("max_voltage"),
            voltage_pretty: r.get("voltage_pretty"),
            freq,
            frequency_raw: freq_raw,
            is_dc: r.get("is_dc"),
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
        });
    }

    let mapped_rows = sqlx::query(
        "WITH direct_members AS (
             SELECT
                 c.osm_id AS circuit_id,
                 m->>'type' AS mtype,
                 (m->>'id')::bigint AS mid,
                 COALESCE(lower(trim(m->>'role')), '') AS role
             FROM power_circuit c
             JOIN tmp_delta_scope_mapped sm ON sm.osm_id = c.osm_id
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
                 circuit_id,
                 array_agg(DISTINCT (CASE mtype WHEN 'w' THEN 'W' ELSE 'R' END || mid::text)) AS sub_refs
             FROM direct_members
             WHERE mtype IN ('w', 'r') AND role IN ('substation', 'sub_station', 'endpoint')
             GROUP BY circuit_id
         )
         SELECT
             pc.osm_id, pc.kind, pc.normally_open, pc.transmission_system,
             pc.max_voltage, pc.voltage_pretty, pc.frequency, pc.is_dc,
             COALESCE(wa.way_ids, pc.way_ids, ARRAY[]::bigint[]) AS way_ids,
             COALESCE(sa.sub_refs, ARRAY[]::text[]) AS sub_refs
         FROM power_circuit pc
         JOIN tmp_delta_scope_mapped sm ON sm.osm_id = pc.osm_id
         LEFT JOIN way_agg wa ON wa.circuit_id = pc.osm_id
         LEFT JOIN sub_agg sa ON sa.circuit_id = pc.osm_id
         WHERE NOT pc.disused AND NOT pc.construction",
    )
    .fetch_all(&mut **conn)
    .await
    .context("fetching scoped delta mapped circuits")?;

    let mut mapped_circuits: Vec<MappedCircuitInput> = Vec::with_capacity(mapped_rows.len());
    for r in mapped_rows {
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
            normally_open: tagged_open || ts_switchable,
            open_reason: if tagged_open {
                Some(OpenReason::TaggedOpen)
            } else if ts_switchable {
                Some(OpenReason::TaggedSwitchable)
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
                    let mut ch = s.chars();
                    Some((ch.next()?, ch.as_str().parse::<i64>().ok()?))
                })
                .collect(),
        });
    }

    // 3. Run pure-Rust Stage 1 verbatim on the local subgraph!
    let circuit_out = solve_circuits(
        &lines,
        &blocked_nodes,
        &crossing_nodes,
        &substations,
        &mapped_circuits,
    );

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
        .filter(|e| {
            new_owned_ids.contains(&e.circuit_a) || new_owned_ids.contains(&e.circuit_b)
        })
        .collect();

    let new_sigs: Vec<CircuitTopoSig> = new_owned_circuits
        .iter()
        .map(|c| CircuitTopoSig {
            circuit_id: c.circuit_id,
            active_ac: c.is_active_ac(),
            normally_open: c.normally_open,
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

    // Build split parts for any owned unmapped ways split by interior barriers.
    let mut split_parts = Vec::new();
    let mut split_members: Vec<SolvedCircuitMember> = Vec::new();
    for (li, l) in lines.iter().enumerate() {
        if !owned_ways.contains(&l.osm_id) {
            continue;
        }
        let (rs, re) = circuit_out.line_run_range[li];
        if re - rs <= 1 {
            continue;
        }
        let run_cids: Vec<Option<i64>> = circuit_out.run_circuits[rs..re].to_vec();
        if run_cids.iter().all(|c| c == &run_cids[0]) {
            continue;
        }
        let run_grids: Vec<Vec<String>> = run_cids
            .iter()
            .map(|cid| {
                cid.and_then(|id| existing_grid_ids.get(&id).cloned())
                    .into_iter()
                    .collect()
            })
            .collect();
        let parts = partition_split_way(
            l.osm_id,
            l.nodes.len(),
            &circuit_out.line_runs[rs..re],
            &run_grids,
            &run_cids,
        );
        for p in &parts {
            if let Some(cid) = p.circuit_id {
                split_members.push(SolvedCircuitMember {
                    circuit_id: cid,
                    member_kind: 'L',
                    osm_type: 'W',
                    osm_id: p.osm_id,
                    part_idx: p.part_idx,
                });
            }
        }
        split_parts.extend(parts);
    }

    // 4. Stage scoped new circuits/members/edges & apply atomic scoped diff-upsert.
    sqlx::raw_sql(
        "CREATE TEMP TABLE tmp_delta_new_circuit (LIKE power_solved_circuit);
         CREATE TEMP TABLE tmp_delta_new_member (LIKE power_solved_circuit_member);
         CREATE TEMP TABLE tmp_delta_new_edge (LIKE power_solved_circuit_edge);
         CREATE TEMP TABLE tmp_delta_split_raw (
             osm_id           bigint NOT NULL,
             part_idx         bigint NOT NULL,
             v_start          integer NOT NULL,
             v_end            integer NOT NULL,
             expected_npoints integer NOT NULL,
             grid_id          text,
             grid_ids         text[],
             circuit_id       bigint
         );
         CREATE TEMP TABLE tmp_delta_split_stage (
             osm_id      bigint NOT NULL,
             part_idx    bigint NOT NULL,
             grid_id     text,
             grid_ids    text[],
             circuit_ids text,
             circuits    text,
             geom        geometry(LineString, 3857) NOT NULL,
             PRIMARY KEY (osm_id, part_idx)
         );",
    )
    .execute(&mut **conn)
    .await?;

    if !new_owned_circuits.is_empty() {
        let mut tsv = String::with_capacity(new_owned_circuits.len() * 96);
        for c in &new_owned_circuits {
            use std::fmt::Write as _;
            let _ = write!(
                tsv,
                "{}\t{}\t{}\t",
                c.circuit_id,
                c.kind.as_str(),
                if c.kind.is_synthetic() { "t" } else { "f" }
            );
            match c.mode_reason {
                Some(mr) => tsv.push_str(mr.as_str()),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            tsv.push(if c.normally_open { 't' } else { 'f' });
            tsv.push('\t');
            match c.open_reason {
                Some(or) => tsv.push_str(or.as_str()),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match existing_grid_ids.get(&c.circuit_id) {
                Some(gid) if c.is_active_ac() => tsv.push_str(&copy_escape(gid)),
                _ => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.substation_osm_type {
                Some(t) => tsv.push(t),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.substation_osm_id {
                Some(id) => {
                    let _ = write!(tsv, "{id}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.bus_index {
                Some(v) => {
                    let _ = write!(tsv, "{v}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.bus_count {
                Some(v) => {
                    let _ = write!(tsv, "{v}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match c.max_voltage {
                Some(v) => {
                    let _ = write!(tsv, "{v}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match &c.voltage_pretty {
                Some(vp) => tsv.push_str(&copy_escape(vp)),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match &c.frequency_raw {
                Some(fr) => tsv.push_str(&copy_escape(fr)),
                None => tsv.push_str("\\N"),
            }
            let _ = write!(
                tsv,
                "\t{}\t{:.1}\t",
                if c.is_dc { "t" } else { "f" },
                c.length_km
            );
            if c.substation_names.is_empty() {
                tsv.push_str("\\N");
            } else {
                tsv.push_str(&copy_escape_text_array(&c.substation_names));
            }
            tsv.push('\t');
            tsv.push_str(&copy_f64_array(&c.bbox));
            let _ = writeln!(tsv, "\t{}", c.anomalies.len());
        }
        let mut copy = conn
            .copy_in_raw(
                "COPY tmp_delta_new_circuit (
                     circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
                     grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
                     max_voltage, voltage_pretty, frequency, is_dc, length_km,
                     substation_names, bbox, anomaly_count
                 ) FROM STDIN WITH (FORMAT text)",
            )
            .await?;
        copy.send(tsv.as_bytes()).await?;
        copy.finish().await?;
    }

    {
        let mut seen = HashSet::new();
        let mut tsv = String::new();
        for m in circuit_out
            .members
            .iter()
            .filter(|m| new_owned_ids.contains(&m.circuit_id))
            .chain(split_members.iter())
        {
            if seen.insert((m.circuit_id, m.member_kind, m.osm_type, m.osm_id, m.part_idx)) {
                use std::fmt::Write as _;
                let _ = writeln!(
                    tsv,
                    "{}\t{}\t{}\t{}\t{}",
                    m.circuit_id, m.member_kind, m.osm_type, m.osm_id, m.part_idx
                );
            }
        }
        if !tsv.is_empty() {
            let mut copy = conn
                .copy_in_raw(
                    "COPY tmp_delta_new_member (circuit_id, member_kind, osm_type, osm_id, part_idx)
                     FROM STDIN WITH (FORMAT text)",
                )
                .await?;
            copy.send(tsv.as_bytes()).await?;
            copy.finish().await?;
        }
    }

    if !new_owned_edges.is_empty() {
        let mut tsv = String::with_capacity(new_owned_edges.len() * 40);
        for e in &new_owned_edges {
            use std::fmt::Write as _;
            let _ = write!(
                tsv,
                "{}\t{}\t{}\t",
                e.circuit_a,
                e.circuit_b,
                e.link_kind.as_str()
            );
            match e.via_osm_type {
                Some(t) => tsv.push(t),
                None => tsv.push_str("\\N"),
            }
            let _ = writeln!(tsv, "\t{}\t{}", e.via_osm_id, e.weight);
        }
        let mut copy = conn
            .copy_in_raw(
                "COPY tmp_delta_new_edge (circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight)
                 FROM STDIN WITH (FORMAT text)",
            )
            .await?;
        copy.send(tsv.as_bytes()).await?;
        copy.finish().await?;
    }

    if !split_parts.is_empty() {
        let mut tsv = String::with_capacity(split_parts.len() * 56);
        for sp in &split_parts {
            use std::fmt::Write as _;
            let _ = write!(
                tsv,
                "{}\t{}\t{}\t{}\t{}\t",
                sp.osm_id, sp.part_idx, sp.v_start, sp.v_end, sp.expected_npoints
            );
            match &sp.grid_id {
                Some(gid) => tsv.push_str(&copy_escape(gid)),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match &sp.grid_ids {
                Some(ids) => tsv.push_str(&copy_escape_text_array(ids)),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match sp.circuit_id {
                Some(cid) => {
                    let _ = writeln!(tsv, "{cid}");
                }
                None => tsv.push_str("\\N\n"),
            }
        }
        let mut copy = conn
            .copy_in_raw(
                "COPY tmp_delta_split_raw (osm_id, part_idx, v_start, v_end, expected_npoints, grid_id, grid_ids, circuit_id)
                 FROM STDIN WITH (FORMAT text)",
            )
            .await?;
        copy.send(tsv.as_bytes()).await?;
        copy.finish().await?;

        sqlx::raw_sql(
            "INSERT INTO tmp_delta_split_stage (osm_id, part_idx, grid_id, grid_ids, circuit_ids, geom)
             SELECT
                 r.osm_id, r.part_idx, r.grid_id, r.grid_ids,
                 CASE WHEN r.circuit_id IS NOT NULL THEN ';' || r.circuit_id::text || ';' END,
                 ST_MakeLine(ARRAY(SELECT ST_PointN(l.geom, gs) FROM generate_series(r.v_start, r.v_end) AS gs))
             FROM tmp_delta_split_raw r
             JOIN power_line l ON l.osm_id = r.osm_id
             WHERE ST_NPoints(l.geom) = r.expected_npoints
               AND r.v_start >= 1 AND r.v_end > r.v_start AND r.v_end <= ST_NPoints(l.geom);",
        )
        .execute(&mut **conn)
        .await?;
    }

    // Apply scoped diff-upsert in a single transaction, then refresh ONLY touched
    // `power_circuit_summary` rows and drain processed `power_grid_dirty` rows.
    sqlx::raw_sql(
        "BEGIN;
         -- Collect every (member_kind, osm_type, osm_id) whose summary may change.
         CREATE TEMP TABLE tmp_delta_touched_keys ON COMMIT DROP AS
         SELECT DISTINCT member_kind, osm_type, osm_id
         FROM power_solved_circuit_member m
         JOIN tmp_delta_old_owned oo ON oo.circuit_id = m.circuit_id
         WHERE m.part_idx = -1
         UNION
         SELECT DISTINCT member_kind, osm_type, osm_id
         FROM tmp_delta_new_member
         WHERE part_idx = -1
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

         INSERT INTO power_solved_circuit (
             circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
             grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
             max_voltage, voltage_pretty, frequency, is_dc, length_km,
             substation_names, bbox, anomaly_count
         )
         SELECT
             circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
             grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
             max_voltage, voltage_pretty, frequency, is_dc, length_km,
             substation_names, bbox, anomaly_count
         FROM tmp_delta_new_circuit
         ON CONFLICT (circuit_id) DO UPDATE
         SET kind                = EXCLUDED.kind,
             is_synthetic        = EXCLUDED.is_synthetic,
             mode_reason         = EXCLUDED.mode_reason,
             normally_open       = EXCLUDED.normally_open,
             open_reason         = EXCLUDED.open_reason,
             grid_id             = EXCLUDED.grid_id,
             substation_osm_type = EXCLUDED.substation_osm_type,
             substation_osm_id   = EXCLUDED.substation_osm_id,
             bus_index           = EXCLUDED.bus_index,
             bus_count           = EXCLUDED.bus_count,
             max_voltage         = EXCLUDED.max_voltage,
             voltage_pretty      = EXCLUDED.voltage_pretty,
             frequency           = EXCLUDED.frequency,
             is_dc               = EXCLUDED.is_dc,
             length_km           = EXCLUDED.length_km,
             substation_names    = EXCLUDED.substation_names,
             bbox                = EXCLUDED.bbox,
             anomaly_count       = EXCLUDED.anomaly_count;

         INSERT INTO power_solved_circuit_member (circuit_id, member_kind, osm_type, osm_id, part_idx)
         SELECT circuit_id, member_kind, osm_type, osm_id, part_idx
         FROM tmp_delta_new_member
         ON CONFLICT (circuit_id, member_kind, osm_type, osm_id, part_idx) DO NOTHING;

         INSERT INTO power_solved_circuit_edge (circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight)
         SELECT circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight
         FROM tmp_delta_new_edge
         ON CONFLICT (circuit_a, circuit_b, link_kind, via_osm_id) DO UPDATE
         SET via_osm_type = EXCLUDED.via_osm_type,
             weight       = EXCLUDED.weight;

         DELETE FROM power_grid_line_split sp
         WHERE EXISTS (SELECT 1 FROM tmp_delta_owned_ways ow WHERE ow.osm_id = sp.osm_id);

         INSERT INTO power_grid_line_split (osm_id, part_idx, grid_id, grid_ids, circuit_ids, circuits, geom)
         SELECT
             sp.osm_id,
             sp.part_idx,
             sp.grid_id,
             sp.grid_ids,
             sp.circuit_ids,
             (
                 SELECT jsonb_agg(
                     jsonb_strip_nulls(jsonb_build_object(
                         'id', sc.circuit_id,
                         'k', sc.kind,
                         'syn', NULLIF(sc.is_synthetic, false),
                         'g', sc.grid_id,
                         'mr', sc.mode_reason,
                         'bi', sc.bus_index,
                         'bc', sc.bus_count,
                         'v', sc.voltage_pretty,
                         'mv', sc.max_voltage,
                         'km', NULLIF(sc.length_km, 0.0),
                         'subs', CASE
                             WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
                             THEN to_jsonb(sc.substation_names)
                         END,
                         'bbox', CASE
                             WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
                             THEN jsonb_build_array(
                                 round(sc.bbox[1]::numeric, 5), round(sc.bbox[2]::numeric, 5),
                                 round(sc.bbox[3]::numeric, 5), round(sc.bbox[4]::numeric, 5)
                             )
                         END
                     ))
                     ORDER BY sc.circuit_id
                 )::text
                 FROM power_solved_circuit_member m
                 JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
                 WHERE m.member_kind = 'L' AND m.osm_type = 'W'
                   AND m.osm_id = sp.osm_id AND m.part_idx = sp.part_idx
             ),
             sp.geom
         FROM tmp_delta_split_stage sp;

         -- Refresh ONLY touched keys in power_circuit_summary.
         DELETE FROM power_circuit_summary cs
         WHERE EXISTS (
             SELECT 1 FROM tmp_delta_touched_keys tk
             WHERE tk.member_kind = cs.member_kind
               AND tk.osm_type = cs.osm_type
               AND tk.osm_id = cs.osm_id
         );

         INSERT INTO power_circuit_summary (member_kind, osm_type, osm_id, circuit_ids, circuits)
         SELECT
             m.member_kind,
             m.osm_type,
             m.osm_id,
             ';' || string_agg(sc.circuit_id::text, ';' ORDER BY sc.circuit_id) || ';' AS circuit_ids,
             jsonb_agg(
                 jsonb_strip_nulls(jsonb_build_object(
                     'id', sc.circuit_id,
                     'k', sc.kind,
                     'syn', NULLIF(sc.is_synthetic, false),
                     'g', sc.grid_id,
                     'mr', sc.mode_reason,
                     'bi', sc.bus_index,
                     'bc', sc.bus_count,
                     'or', sc.open_reason,
                     'anom', NULLIF(sc.anomaly_count, 0),
                     'name', pc.name,
                     'ref', pc.ref,
                     'refs', pc.refs,
                     'v', COALESCE(pc.voltage_pretty, sc.voltage_pretty),
                     'mv', COALESCE(pc.max_voltage, sc.max_voltage),
                     'freq', COALESCE(pc.frequency, sc.frequency),
                     'dc', NULLIF(sc.is_dc, false),
                     'cables', pc.cables,
                     'op', pc.operator,
                     'op_wd', pc.operator_wikidata,
                     'start', pc.start_date,
                     'open', NULLIF(sc.normally_open, false),
                     'const', NULLIF(COALESCE(pc.construction, false), false),
                     'disused', NULLIF(COALESCE(pc.disused, false), false),
                     'km', NULLIF(sc.length_km, 0.0),
                     'subs', CASE
                         WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
                         THEN to_jsonb(sc.substation_names)
                     END,
                     'wd', pc.wikidata,
                     'wp', pc.wikipedia,
                     'web', pc.website,
                     'bbox', CASE
                         WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
                         THEN jsonb_build_array(
                             round(sc.bbox[1]::numeric, 5), round(sc.bbox[2]::numeric, 5),
                             round(sc.bbox[3]::numeric, 5), round(sc.bbox[4]::numeric, 5)
                         )
                     END
                 ))
                 ORDER BY (sc.circuit_id < 0) ASC, COALESCE(pc.max_voltage, sc.max_voltage) DESC NULLS LAST, pc.name NULLS LAST, sc.circuit_id
             )::text AS circuits
         FROM tmp_delta_touched_keys tk
         JOIN power_solved_circuit_member m
           ON m.member_kind = tk.member_kind
          AND m.osm_type = tk.osm_type
          AND m.osm_id = tk.osm_id
          AND m.part_idx = -1
         JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
         LEFT JOIN power_circuit pc ON NOT sc.is_synthetic AND pc.osm_id = sc.circuit_id
         GROUP BY m.member_kind, m.osm_type, m.osm_id;

         DELETE FROM power_grid_dirty
         WHERE dirty_at <= (SELECT started_at FROM tmp_delta_params);
         COMMIT;",
    )
    .execute(&mut **conn)
    .await
    .context("applying scoped Stage 1 delta diff-upsert")?;

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let summary = DeltaCircuitSummary {
        dirty_rows: dirty_rows as usize,
        scope_ways: lines.len(),
        scope_subs: substations.len(),
        owned_circuits_before: old_sigs.len(),
        owned_circuits_after: new_owned_circuits.len(),
        topology_changed,
        elapsed_ms,
    };

    info!(
        dirty_rows = summary.dirty_rows,
        scope_ways = summary.scope_ways,
        scope_subs = summary.scope_subs,
        owned_before = summary.owned_circuits_before,
        owned_after = summary.owned_circuits_after,
        topology_changed = summary.topology_changed,
        elapsed_ms = summary.elapsed_ms,
        "real-time Stage 1 circuit delta pass complete"
    );

    Ok(DeltaCircuitOutcome::Applied(summary))
}

/// Fast non-spatial Stage 2 synchronous grid solve reading strictly from the
/// persisted Stage 1 circuit graph (`power_solved_circuit`,
/// `power_solved_circuit_edge`, `power_solved_circuit_member`) with zero
/// PostGIS spatial joins.
///
/// Updates changed `power_solved_circuit.grid_id`, `power_grid_stats`,
/// `power_grid_seams`, core `power_grid_membership`, `power_grid_line_split`,
/// and affected `power_circuit_summary` rows in ~0.5–1.5s.
pub async fn try_run_fast_stage2_solve(pool: &PgPool) -> Result<Option<FastStage2Summary>> {
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for fast Stage 2 solve")?;

    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .context("acquiring advisory lock for fast Stage 2 solve")?;
    if !locked {
        return Ok(None);
    }

    let result = run_fast_stage2_locked(&mut conn).await;
    if result.is_err() {
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
    }
    let unlock_res = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .execute(&mut *conn)
        .await;
    if let Err(err) = unlock_res {
        warn!(%err, "failed to release advisory lock after fast Stage 2; closing connection");
        let _ = conn.close().await;
    }
    result.map(Some)
}

async fn run_fast_stage2_locked(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<FastStage2Summary> {
    let start = Instant::now();

    // 1. Load scalar Stage 1 circuits & edges (zero geometry scans).
    let circuit_rows = sqlx::query(
        "SELECT
             circuit_id, kind, normally_open, grid_id,
             substation_osm_type::text AS sub_type, substation_osm_id,
             max_voltage, frequency, is_dc, length_km,
             substation_names, bbox, anomaly_count
         FROM power_solved_circuit",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading power_solved_circuit for fast Stage 2")?;

    let mut circuits: Vec<SolvedCircuit> = Vec::with_capacity(circuit_rows.len());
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
        let bbox_vec: Option<Vec<f64>> = r.get("bbox");
        let bbox = match bbox_vec.as_deref() {
            Some([w, s, e, n]) => [*w, *s, *e, *n],
            _ => [0.0, 0.0, 0.0, 0.0],
        };
        let lat = (bbox[1] + bbox[3]) / 2.0;
        let lon = (bbox[0] + bbox[2]) / 2.0;
        let sub_type = r
            .get::<Option<String>, _>("sub_type")
            .and_then(|s| s.chars().next());
        let sub_id: Option<i64> = r.get("substation_osm_id");
        let anom_count: i32 = r.get("anomaly_count");
        let mut anomalies = Vec::new();
        if anom_count > 0 {
            // Preserve non-empty anomaly signal so weighted min-cut assigns weight 2.
            anomalies.push(super::circuits::CircuitAnomaly {
                node_id: 0,
                kind: super::circuits::AnomalyKind::UnmarkedCrossing,
                incident_ways: Vec::new(),
            });
        }
        old_grid_ids.insert(cid, r.get("grid_id"));
        cid_to_idx.insert(cid, circuits.len());
        circuits.push(SolvedCircuit {
            circuit_id: cid,
            kind,
            mode_reason: None,
            normally_open: r.get("normally_open"),
            open_reason: None,
            substation_osm_type: sub_type,
            substation_osm_id: sub_id,
            bus_index: None,
            bus_count: None,
            max_voltage: r.get("max_voltage"),
            voltage_pretty: None,
            freq,
            frequency_raw: freq_raw,
            is_dc,
            length_km: r.get("length_km"),
            lat,
            lon,
            bbox,
            substation_names: r.get::<Option<Vec<String>>, _>("substation_names").unwrap_or_default(),
            anchor_osm_id: sub_id.unwrap_or(cid.abs()),
            anchor_is_split: false,
            way_ids: Vec::new(),
            way_runs: Vec::new(),
            anomalies,
        });
    }

    // Load member way IDs to compute accurate way_count & anchor_osm_id per component.
    let member_rows = sqlx::query(
        "SELECT circuit_id, member_kind::text AS mk, osm_type::text AS ot, osm_id, part_idx
         FROM power_solved_circuit_member",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading power_solved_circuit_member for fast Stage 2")?;

    let mut way_circuits_map: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut split_part_circuits: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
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
                split_part_circuits.entry((oid, part_idx)).or_default().push(cid);
            } else {
                way_circuits_map.entry(oid).or_default().push(cid);
            }
        } else if mk == 'S' {
            sub_circuits_map.entry((ot, oid)).or_default().push(cid);
        }
    }

    let edge_rows = sqlx::query(
        "SELECT circuit_a, circuit_b, link_kind, via_osm_type::text AS vt, via_osm_id, weight
         FROM power_solved_circuit_edge",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading power_solved_circuit_edge for fast Stage 2")?;

    let mut edges: Vec<SolvedCircuitEdge> = Vec::with_capacity(edge_rows.len());
    for r in edge_rows {
        let link_kind = match r.get::<&str, _>("link_kind") {
            "substation_endpoint" => CircuitLinkKind::SubstationEndpoint,
            "unmarked_crossing" => CircuitLinkKind::UnmarkedCrossing,
            "voltage_mismatch" => CircuitLinkKind::VoltageMismatch,
            _ => CircuitLinkKind::SharedNode,
        };
        edges.push(SolvedCircuitEdge {
            circuit_a: r.get("circuit_a"),
            circuit_b: r.get("circuit_b"),
            link_kind,
            via_osm_type: r.get::<Option<String>, _>("vt").and_then(|s| s.chars().next()),
            via_osm_id: r.get("via_osm_id"),
            weight: r.get::<i32, _>("weight").max(1) as u32,
        });
    }

    // 2. Pure-Rust Union-Find + seed matching + weighted min-cut on the circuit graph.
    let mut dsu = Dsu::new(circuits.len());
    for e in &edges {
        let (Some(&ia), Some(&ib)) = (cid_to_idx.get(&e.circuit_a), cid_to_idx.get(&e.circuit_b))
        else {
            continue;
        };
        if !circuits[ia].is_active_ac()
            || !circuits[ib].is_active_ac()
            || circuits[ia].freq.conflicts_with(circuits[ib].freq)
        {
            continue;
        }
        dsu.union(ia, ib);
    }

    let mut comps: HashMap<usize, super::grids::CompAcc> = HashMap::new();
    let mut comp_ways_seen: HashMap<usize, HashSet<i64>> = HashMap::new();
    for (cidx, c) in circuits.iter().enumerate() {
        if !c.is_active_ac() {
            continue;
        }
        let root = dsu.find(cidx);
        let v = c.max_voltage.unwrap_or(0);
        let acc = comps.entry(root).or_insert(super::grids::CompAcc {
            way_count: 0,
            approx_km: 0.0,
            max_voltage: c.max_voltage,
            anchor_is_split: false,
            anchor_voltage: v,
            anchor_osm_id: c.anchor_osm_id,
        });
        acc.approx_km += c.length_km;
        acc.max_voltage = match (acc.max_voltage, c.max_voltage) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let seen = comp_ways_seen.entry(root).or_default();
        for &wid in &c.way_ids {
            if seen.insert(wid) {
                acc.way_count += 1;
            }
        }
        if v > acc.anchor_voltage || (v == acc.anchor_voltage && c.anchor_osm_id < acc.anchor_osm_id)
        {
            acc.anchor_voltage = v;
            acc.anchor_osm_id = c.anchor_osm_id;
        }
    }

    // Match curated seeds against each circuit's bbox (closest point in bbox to seed).
    let mut root_seeds: HashMap<usize, Vec<(&GridSeed, usize)>> = HashMap::new();
    for seed in GRID_SEEDS {
        let mut best: Option<(usize, f64, i32, f64)> = None;
        for (cidx, c) in circuits.iter().enumerate() {
            if !c.is_active_ac() || c.freq.conflicts_with(seed.freq) {
                continue;
            }
            if c.bbox == [0.0, 0.0, 0.0, 0.0] {
                continue;
            }
            let clamped_lon = seed.lon.clamp(c.bbox[0], c.bbox[2]);
            let clamped_lat = seed.lat.clamp(c.bbox[1], c.bbox[3]);
            let dist = haversine_km(seed.lat, seed.lon, clamped_lat, clamped_lon);
            if dist > seed.radius_km {
                continue;
            }
            let root = dsu.find(cidx);
            let comp_km = comps.get(&root).map_or(0.0, |a| a.approx_km);
            let v = c.max_voltage.unwrap_or(0);
            let better = match best {
                None => true,
                Some((_, bkm, bv, bd)) => {
                    comp_km > bkm || (comp_km == bkm && (v > bv || (v == bv && dist < bd)))
                }
            };
            if better {
                best = Some((cidx, comp_km, v, dist));
            }
        }
        if let Some((cidx, _, _, _)) = best {
            let root = dsu.find(cidx);
            root_seeds.entry(root).or_default().push((seed, cidx));
        }
    }

    let circuit_out_view = CircuitSolveOutput {
        circuits,
        members: Vec::new(),
        edges,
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

    let mut topo = Stage2Topology {
        dsu,
        comps,
        root_seeds,
    };

    let mut seed_collisions = 0usize;
    let mut persisted_seams: Vec<PersistedSeamRow> = Vec::new();
    let mut root_seams_map: HashMap<usize, Vec<PersistedSeamRow>> = HashMap::new();
    let mut colliding_roots: Vec<usize> = topo
        .root_seeds
        .iter()
        .filter(|(_, l)| l.len() > 1)
        .map(|(&r, _)| r)
        .collect();
    colliding_roots.sort_unstable();

    for root in colliding_roots {
        let list = topo.root_seeds[&root].clone();
        seed_collisions += list.len().saturating_sub(1);
        for i in 0..list.len() {
            for j in (i + 1)..list.len() {
                let a = list[i].0;
                let b = list[j].0;
                let cut = find_weighted_circuit_seams(
                    &circuit_out_view,
                    &[],
                    &mut topo,
                    root,
                    &SeamAnchor::from_seed(a),
                    &SeamAnchor::from_seed(b),
                    MAX_PERSISTED_SEAM_CORRIDORS,
                );
                if let SeamCut::MinCut(corridors) = cut {
                    let (sa, sb) = if a.grid_id <= b.grid_id {
                        (a.grid_id, b.grid_id)
                    } else {
                        (b.grid_id, a.grid_id)
                    };
                    for (corridor_idx, corridor) in corridors.iter().enumerate() {
                        for (hop_idx, elem) in corridor.hops.iter().enumerate() {
                            let (osm_type, osm_id) = elem.osm_ref();
                            let (lat, lon) = elem.coords();
                            let row = PersistedSeamRow {
                                seed_a: sa.to_owned(),
                                seed_b: sb.to_owned(),
                                corridor_idx: corridor_idx as i32,
                                hop_idx: hop_idx as i32,
                                element_kind: elem.element_kind().to_owned(),
                                circuit_id: elem.circuit_id(),
                                osm_type,
                                osm_id,
                                reason: elem.reason().to_owned(),
                                label: None,
                                lat,
                                lon,
                                bbox: elem.bbox(),
                            };
                            root_seams_map.entry(root).or_default().push(row.clone());
                            persisted_seams.push(row);
                        }
                    }
                }
            }
        }
    }

    let mut ordered_comps: Vec<(usize, super::grids::CompAcc)> = topo.comps.into_iter().collect();
    ordered_comps.sort_by(|(ra, a), (rb, b)| {
        b.approx_km
            .partial_cmp(&a.approx_km)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.anchor_osm_id.cmp(&b.anchor_osm_id))
            .then_with(|| ra.cmp(rb))
    });

    let mut used_ids: HashSet<String> = HashSet::new();
    let mut root_label: HashMap<usize, String> = HashMap::new();
    let mut stats: Vec<GridStatRow> = Vec::new();

    for (root, acc) in ordered_comps {
        let (grid_id, name, colliding_seeds) = if let Some(seeds_here) = topo.root_seeds.get(&root) {
            let s = seeds_here[0].0;
            let colliding = if seeds_here.len() > 1 {
                let mut ids: Vec<String> = seeds_here.iter().map(|(sd, _)| sd.grid_id.to_owned()).collect();
                ids.sort();
                Some(ids)
            } else {
                None
            };
            (s.grid_id.to_owned(), Some(s.name.to_owned()), colliding)
        } else if acc.approx_km >= MIN_UNNAMED_KM {
            let base = format!("#{}", acc.anchor_osm_id);
            let id = if used_ids.contains(&base) {
                let mut suffix = 2usize;
                loop {
                    let cand = format!("{base}-{suffix}");
                    if !used_ids.contains(&cand) {
                        break cand;
                    }
                    suffix += 1;
                }
            } else {
                base
            };
            (id, None, None)
        } else {
            continue;
        };
        used_ids.insert(grid_id.clone());
        let seams_json = root_seams_map
            .get(&root)
            .and_then(|rows| format_seams_summary_json(rows));
        stats.push(GridStatRow {
            grid_id: grid_id.clone(),
            name,
            way_count: i32::try_from(acc.way_count).unwrap_or(i32::MAX),
            approx_km: (acc.approx_km * 10.0).round() / 10.0,
            max_voltage: acc.max_voltage,
            colliding_seeds,
            seams_json,
        });
        root_label.insert(root, grid_id);
    }

    let mut new_circuit_grids: HashMap<i64, String> = HashMap::new();
    let mut changed_cids: Vec<i64> = Vec::new();
    let mut changed_gids: Vec<Option<String>> = Vec::new();

    for (cidx, c) in circuit_out_view.circuits.iter().enumerate() {
        let new_gid = if c.is_active_ac() {
            let root = topo.dsu.find(cidx);
            root_label.get(&root).cloned()
        } else {
            None
        };
        if let Some(ref g) = new_gid {
            new_circuit_grids.insert(c.circuit_id, g.clone());
        }
        let prev = old_grid_ids.get(&c.circuit_id).and_then(|o| o.as_deref());
        if prev != new_gid.as_deref() {
            changed_cids.push(c.circuit_id);
            changed_gids.push(new_gid);
        }
    }

    // 3. Apply minimal diff-upsert transaction (updating only changed circuits & members).
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_fast_stats, tmp_fast_seams_raw, tmp_fast_mem,
                              tmp_fast_dropped_mem, tmp_fast_changed_circuits, tmp_fast_split_updates;
         CREATE TEMP TABLE tmp_fast_stats (
             grid_id         text PRIMARY KEY,
             name            text,
             way_count       integer NOT NULL,
             approx_km       double precision NOT NULL,
             max_voltage     integer,
             colliding_seeds text[],
             seams           jsonb
         );
         CREATE TEMP TABLE tmp_fast_seams_raw (
             seed_a       text NOT NULL,
             seed_b       text NOT NULL,
             corridor_idx integer NOT NULL,
             hop_idx      integer NOT NULL,
             element_kind text NOT NULL,
             circuit_id   bigint,
             osm_type     char(1),
             osm_id       bigint,
             reason       text NOT NULL,
             label        text,
             lat          double precision NOT NULL,
             lon          double precision NOT NULL,
             bbox         double precision[]
         );
         CREATE TEMP TABLE tmp_fast_mem (
             osm_type char(1) NOT NULL,
             osm_id   bigint NOT NULL,
             grid_id  text NOT NULL,
             grid_ids text[],
             PRIMARY KEY (osm_type, osm_id)
         );
         CREATE TEMP TABLE tmp_fast_dropped_mem (
             osm_type char(1) NOT NULL,
             osm_id   bigint NOT NULL,
             PRIMARY KEY (osm_type, osm_id)
         );
         CREATE TEMP TABLE tmp_fast_changed_circuits (
             circuit_id bigint PRIMARY KEY,
             grid_id    text
         );
         CREATE TEMP TABLE tmp_fast_split_updates (
             osm_id   bigint NOT NULL,
             part_idx bigint NOT NULL,
             grid_id  text,
             PRIMARY KEY (osm_id, part_idx)
         );",
    )
    .execute(&mut **conn)
    .await?;

    if !stats.is_empty() {
        let mut tsv = String::with_capacity(stats.len() * 80);
        for s in &stats {
            use std::fmt::Write as _;
            tsv.push_str(&copy_escape(&s.grid_id));
            tsv.push('\t');
            match &s.name {
                Some(n) => tsv.push_str(&copy_escape(n)),
                None => tsv.push_str("\\N"),
            }
            let _ = write!(tsv, "\t{}\t{:.1}\t", s.way_count, s.approx_km);
            match s.max_voltage {
                Some(v) => {
                    let _ = write!(tsv, "{v}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match &s.colliding_seeds {
                Some(cs) => tsv.push_str(&copy_escape_text_array(cs)),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match &s.seams_json {
                Some(sj) => tsv.push_str(&copy_escape(sj)),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\n');
        }
        let mut copy = conn
            .copy_in_raw(
                "COPY tmp_fast_stats (grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams)
                 FROM STDIN WITH (FORMAT text)",
            )
            .await?;
        copy.send(tsv.as_bytes()).await?;
        copy.finish().await?;
    }

    if !persisted_seams.is_empty() {
        let mut tsv = String::with_capacity(persisted_seams.len() * 96);
        for row in &persisted_seams {
            use std::fmt::Write as _;
            let _ = write!(
                tsv,
                "{}\t{}\t{}\t{}\t{}\t",
                copy_escape(&row.seed_a),
                copy_escape(&row.seed_b),
                row.corridor_idx,
                row.hop_idx,
                copy_escape(&row.element_kind),
            );
            match row.circuit_id {
                Some(cid) => {
                    let _ = write!(tsv, "{cid}");
                }
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match row.osm_type {
                Some(t) => tsv.push(t),
                None => tsv.push_str("\\N"),
            }
            tsv.push('\t');
            match row.osm_id {
                Some(id) => {
                    let _ = write!(tsv, "{id}");
                }
                None => tsv.push_str("\\N"),
            }
            let _ = writeln!(
                tsv,
                "\t{}\t\\N\t{:.6}\t{:.6}\t{}",
                copy_escape(&row.reason),
                row.lat,
                row.lon,
                copy_f64_array(&row.bbox)
            );
        }
        let mut copy = conn
            .copy_in_raw(
                "COPY tmp_fast_seams_raw (
                     seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
                     osm_type, osm_id, reason, label, lat, lon, bbox
                 ) FROM STDIN WITH (FORMAT text)",
            )
            .await?;
        copy.send(tsv.as_bytes()).await?;
        copy.finish().await?;
    }

    // Project updated core memberships only for ways/subs whose circuits changed grid_id.
    let changed_set: HashSet<i64> = changed_cids.iter().copied().collect();
    if !changed_set.is_empty() {
        let mut mem_tsv = String::new();
        let mut dropped_tsv = String::new();
        for (&wid, cids) in &way_circuits_map {
            if !cids.iter().any(|c| changed_set.contains(c)) {
                continue;
            }
            let mut grids: Vec<String> = cids
                .iter()
                .filter_map(|c| new_circuit_grids.get(c).cloned())
                .collect();
            grids.sort();
            grids.dedup();
            if let Some(primary) = grids.first() {
                mem_tsv.push_str("W\t");
                mem_tsv.push_str(&wid.to_string());
                mem_tsv.push('\t');
                mem_tsv.push_str(&copy_escape(primary));
                mem_tsv.push('\t');
                if grids.len() > 1 {
                    mem_tsv.push_str(&copy_escape_text_array(&grids));
                } else {
                    mem_tsv.push_str("\\N");
                }
                mem_tsv.push('\n');
            } else {
                dropped_tsv.push_str("W\t");
                dropped_tsv.push_str(&wid.to_string());
                dropped_tsv.push('\n');
            }
        }
        for (&(stype, sid), cids) in &sub_circuits_map {
            if (stype == 'W' && way_circuits_map.contains_key(&sid))
                || !cids.iter().any(|c| changed_set.contains(c))
            {
                continue;
            }
            let mut grids: Vec<String> = cids
                .iter()
                .filter_map(|c| new_circuit_grids.get(c).cloned())
                .collect();
            grids.sort();
            grids.dedup();
            if let Some(primary) = grids.first() {
                mem_tsv.push(stype);
                mem_tsv.push('\t');
                mem_tsv.push_str(&sid.to_string());
                mem_tsv.push('\t');
                mem_tsv.push_str(&copy_escape(primary));
                mem_tsv.push('\t');
                if grids.len() > 1 {
                    mem_tsv.push_str(&copy_escape_text_array(&grids));
                } else {
                    mem_tsv.push_str("\\N");
                }
                mem_tsv.push('\n');
            } else {
                dropped_tsv.push(stype);
                dropped_tsv.push('\t');
                dropped_tsv.push_str(&sid.to_string());
                dropped_tsv.push('\n');
            }
        }
        if !mem_tsv.is_empty() {
            let mut copy = conn
                .copy_in_raw(
                    "COPY tmp_fast_mem (osm_type, osm_id, grid_id, grid_ids) FROM STDIN WITH (FORMAT text)",
                )
                .await?;
            copy.send(mem_tsv.as_bytes()).await?;
            copy.finish().await?;
        }
        if !dropped_tsv.is_empty() {
            let mut copy = conn
                .copy_in_raw(
                    "COPY tmp_fast_dropped_mem (osm_type, osm_id) FROM STDIN WITH (FORMAT text)",
                )
                .await?;
            copy.send(dropped_tsv.as_bytes()).await?;
            copy.finish().await?;
        }
    }

    if !changed_cids.is_empty() {
        sqlx::query(
            "INSERT INTO tmp_fast_changed_circuits (circuit_id, grid_id)
             SELECT circuit_id, grid_id
             FROM unnest($1::bigint[], $2::text[]) AS u(circuit_id, grid_id)",
        )
        .bind(&changed_cids)
        .bind(&changed_gids)
        .execute(&mut **conn)
        .await?;
    }

    // Collect split-part updates for changed circuits.
    let mut split_way_ids: Vec<i64> = Vec::new();
    let mut split_part_idxs: Vec<i64> = Vec::new();
    let mut split_gids: Vec<Option<String>> = Vec::new();
    for (&(wid, part_idx), cids) in &split_part_circuits {
        if !cids.iter().any(|c| changed_set.contains(c)) {
            continue;
        }
        let gid = cids.iter().find_map(|c| new_circuit_grids.get(c).cloned());
        split_way_ids.push(wid);
        split_part_idxs.push(part_idx);
        split_gids.push(gid);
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

    sqlx::raw_sql(
        "BEGIN;
         UPDATE power_solved_circuit sc
         SET grid_id = u.grid_id
         FROM tmp_fast_changed_circuits u
         WHERE sc.circuit_id = u.circuit_id
           AND sc.grid_id IS DISTINCT FROM u.grid_id;

         DELETE FROM power_grid_membership m
         WHERE EXISTS (
             SELECT 1 FROM tmp_fast_dropped_mem d
             WHERE d.osm_type = m.osm_type AND d.osm_id = m.osm_id
         );

         INSERT INTO power_grid_membership (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grid_id, grid_ids FROM tmp_fast_mem
         ON CONFLICT (osm_type, osm_id) DO UPDATE
         SET grid_id  = EXCLUDED.grid_id,
             grid_ids = EXCLUDED.grid_ids
         WHERE power_grid_membership.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_membership.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids;

         UPDATE power_grid_line_split sp
         SET grid_id = u.grid_id,
             circuits = (
                 SELECT jsonb_agg(
                     jsonb_strip_nulls(jsonb_build_object(
                         'id', sc.circuit_id,
                         'k', sc.kind,
                         'syn', NULLIF(sc.is_synthetic, false),
                         'g', sc.grid_id,
                         'mr', sc.mode_reason,
                         'bi', sc.bus_index,
                         'bc', sc.bus_count,
                         'v', sc.voltage_pretty,
                         'mv', sc.max_voltage,
                         'km', NULLIF(sc.length_km, 0.0),
                         'subs', CASE
                             WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
                             THEN to_jsonb(sc.substation_names)
                         END,
                         'bbox', CASE
                             WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
                             THEN jsonb_build_array(
                                 round(sc.bbox[1]::numeric, 5), round(sc.bbox[2]::numeric, 5),
                                 round(sc.bbox[3]::numeric, 5), round(sc.bbox[4]::numeric, 5)
                             )
                         END
                     ))
                     ORDER BY sc.circuit_id
                 )::text
                 FROM power_solved_circuit_member m
                 JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
                 WHERE m.member_kind = 'L' AND m.osm_type = 'W'
                   AND m.osm_id = sp.osm_id AND m.part_idx = sp.part_idx
             )
         FROM tmp_fast_split_updates u
         WHERE sp.osm_id = u.osm_id AND sp.part_idx = u.part_idx;

         DELETE FROM power_grid_stats st
         WHERE NOT EXISTS (SELECT 1 FROM tmp_fast_stats s WHERE s.grid_id = st.grid_id);
         INSERT INTO power_grid_stats (
             grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams, updated_at
         )
         SELECT grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams, now()
         FROM tmp_fast_stats
         ON CONFLICT (grid_id) DO UPDATE
         SET name            = EXCLUDED.name,
             way_count       = EXCLUDED.way_count,
             approx_km       = EXCLUDED.approx_km,
             max_voltage     = EXCLUDED.max_voltage,
             colliding_seeds = EXCLUDED.colliding_seeds,
             seams           = EXCLUDED.seams,
             updated_at      = now();

         DELETE FROM power_grid_seams;
         INSERT INTO power_grid_seams (
             seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
             osm_type, osm_id, reason, label, geom, bbox
         )
         SELECT
             r.seed_a, r.seed_b, r.corridor_idx, r.hop_idx, r.element_kind, r.circuit_id,
             r.osm_type, r.osm_id, r.reason, r.label,
             COALESCE(
                 poly.geom,
                 pt.geom,
                 ln.geom,
                 ST_Transform(ST_SetSRID(ST_MakePoint(r.lon, r.lat), 4326), 3857)
             ),
             r.bbox
         FROM tmp_fast_seams_raw r
         LEFT JOIN power_polygon poly
           ON r.element_kind IN ('bus_coarse', 'bus_fine')
          AND poly.osm_type = r.osm_type AND poly.osm_id = r.osm_id
         LEFT JOIN power_point pt
           ON r.element_kind = 'node' AND pt.osm_type = 'N' AND pt.osm_id = r.osm_id
         LEFT JOIN power_line ln
           ON r.element_kind = 'circuit' AND r.osm_type = 'W' AND ln.osm_id = r.osm_id;

         -- Refresh power_circuit_summary ONLY for features belonging to circuits whose grid_id changed.
         WITH affected_keys AS (
             SELECT DISTINCT m.member_kind, m.osm_type, m.osm_id
             FROM power_solved_circuit_member m
             JOIN tmp_fast_changed_circuits fc ON fc.circuit_id = m.circuit_id
             WHERE m.part_idx = -1
         )
         INSERT INTO power_circuit_summary (member_kind, osm_type, osm_id, circuit_ids, circuits)
         SELECT
             m.member_kind,
             m.osm_type,
             m.osm_id,
             ';' || string_agg(sc.circuit_id::text, ';' ORDER BY sc.circuit_id) || ';' AS circuit_ids,
             jsonb_agg(
                 jsonb_strip_nulls(jsonb_build_object(
                     'id', sc.circuit_id,
                     'k', sc.kind,
                     'syn', NULLIF(sc.is_synthetic, false),
                     'g', sc.grid_id,
                     'mr', sc.mode_reason,
                     'bi', sc.bus_index,
                     'bc', sc.bus_count,
                     'or', sc.open_reason,
                     'anom', NULLIF(sc.anomaly_count, 0),
                     'name', pc.name,
                     'ref', pc.ref,
                     'refs', pc.refs,
                     'v', COALESCE(pc.voltage_pretty, sc.voltage_pretty),
                     'mv', COALESCE(pc.max_voltage, sc.max_voltage),
                     'freq', COALESCE(pc.frequency, sc.frequency),
                     'dc', NULLIF(sc.is_dc, false),
                     'cables', pc.cables,
                     'op', pc.operator,
                     'op_wd', pc.operator_wikidata,
                     'start', pc.start_date,
                     'open', NULLIF(sc.normally_open, false),
                     'const', NULLIF(COALESCE(pc.construction, false), false),
                     'disused', NULLIF(COALESCE(pc.disused, false), false),
                     'km', NULLIF(sc.length_km, 0.0),
                     'subs', CASE
                         WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
                         THEN to_jsonb(sc.substation_names)
                     END,
                     'wd', pc.wikidata,
                     'wp', pc.wikipedia,
                     'web', pc.website,
                     'bbox', CASE
                         WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
                         THEN jsonb_build_array(
                             round(sc.bbox[1]::numeric, 5), round(sc.bbox[2]::numeric, 5),
                             round(sc.bbox[3]::numeric, 5), round(sc.bbox[4]::numeric, 5)
                         )
                     END
                 ))
                 ORDER BY (sc.circuit_id < 0) ASC, COALESCE(pc.max_voltage, sc.max_voltage) DESC NULLS LAST, pc.name NULLS LAST, sc.circuit_id
             )::text AS circuits
         FROM affected_keys ak
         JOIN power_solved_circuit_member m
           ON m.member_kind = ak.member_kind
          AND m.osm_type = ak.osm_type
          AND m.osm_id = ak.osm_id
          AND m.part_idx = -1
         JOIN power_solved_circuit sc ON sc.circuit_id = m.circuit_id
         LEFT JOIN power_circuit pc ON NOT sc.is_synthetic AND pc.osm_id = sc.circuit_id
         GROUP BY m.member_kind, m.osm_type, m.osm_id
         ON CONFLICT (member_kind, osm_type, osm_id) DO UPDATE
         SET circuit_ids = EXCLUDED.circuit_ids,
             circuits    = EXCLUDED.circuits;
         COMMIT;",
    )
    .execute(&mut **conn)
    .await
    .context("committing fast Stage 2 circuit-graph solve")?;

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let summary = FastStage2Summary {
        circuits: circuit_out_view.circuits.len(),
        circuits_changed: changed_cids.len(),
        grids: stats.len(),
        collisions: seed_collisions,
        elapsed_ms,
    };
    info!(
        circuits = summary.circuits,
        circuits_changed = summary.circuits_changed,
        grids = summary.grids,
        collisions = summary.collisions,
        elapsed_ms = summary.elapsed_ms,
        "fast non-spatial Stage 2 circuit-graph solve complete"
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_change_detector_ignores_identical_metadata_edits_and_catches_edge_or_open_changes() {
        let c1 = CircuitTopoSig {
            circuit_id: 1001,
            active_ac: true,
            normally_open: false,
            freq: LineFreq::Hz60,
        };
        let e1 = EdgeTopoSig {
            circuit_a: -10,
            circuit_b: 1001,
            link_kind: "shared_node".to_owned(),
            via_osm_id: 500,
        };
        // Identical topology -> no Stage 2 needed
        assert!(!has_topology_changed(&[c1.clone()], &[c1.clone()], &[e1.clone()], &[e1.clone()]));

        // Flipping normally_open -> topology changed!
        let mut c1_open = c1.clone();
        c1_open.normally_open = true;
        c1_open.active_ac = false;
        assert!(has_topology_changed(&[c1.clone()], &[c1_open], &[e1.clone()], &[e1.clone()]));

        // Removing an edge -> topology changed!
        assert!(has_topology_changed(&[c1.clone()], &[c1], &[e1], &[]));
    }

    #[test]
    fn classify_owned_circuits_separates_owned_from_halo() {
        let lines = vec![
            LineInput {
                osm_id: 10,
                max_voltage: Some(230_000),
                voltage_pretty: Some("230 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                line_subtype: None,
                operator: None,
                length_km: 10.0,
                lat: 30.65,
                lon: -97.70,
                bbox: [-97.8, 30.6, -97.6, 30.7],
                nodes: vec![1, 2],
                in_substation: None,
            },
            LineInput {
                osm_id: 20,
                max_voltage: Some(230_000),
                voltage_pretty: Some("230 kV".to_owned()),
                freq: LineFreq::Hz60,
                frequency_raw: Some("60".to_owned()),
                is_dc: false,
                line_subtype: None,
                operator: None,
                length_km: 10.0,
                lat: 30.75,
                lon: -97.70,
                bbox: [-97.8, 30.7, -97.6, 30.8],
                nodes: vec![2, 3],
                in_substation: None,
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
            mode: SubstationMode::Coarse,
            way_ends: vec![(10, Some(false)), (20, Some(true))],
        }];

        let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &[]);
        // Way 10 and Substation W500 are owned; Way 20 is halo.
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
