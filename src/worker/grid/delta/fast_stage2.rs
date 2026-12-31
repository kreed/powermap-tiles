use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{Acquire, AssertSqlSafe, PgPool, Row};
use tracing::info;

use super::super::persist::{
    circuit_edges_agg_select_sql, circuit_summary_insert_sql, copy_grid_memberships,
    copy_grid_stats, create_edges_agg_table_sql, create_stats_staging_table_sql,
    diff_upsert_grid_stats_sql, reconcile_scoped_stage3, split_circuits_subquery_sql,
};
use super::super::seeds::{GRID_SEEDS, LineFreq, classify_frequency};
use super::super::solve::{GridMembership, solve_circuit_graph};
use super::super::types::*;
use super::super::with_grid_advisory_lock;

#[derive(Debug, Clone, Copy)]
pub struct FastStage2Summary {
    pub circuits: usize,
    pub circuits_changed: usize,
    pub grids: usize,
    pub collisions: usize,
    pub elapsed_ms: u64,
}

const DROP_FAST_STAGE2_TEMP_TABLES_SQL: &str = "\
    DROP TABLE IF EXISTS tmp_fast_stats, tmp_fast_mem, tmp_fast_dropped_mem, \
                         tmp_fast_changed_circuits, tmp_fast_split_updates, \
                         tmp_fast_intertie_updates;";

/// Fast non-spatial Stage 2 synchronous grid solve reading strictly from
/// `power_solved_circuit*` and delegating to `solve_circuit_graph`.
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

    // 1. Load scalar Stage 1 circuits, members, edges, and excluded substations.
    let circuit_rows = sqlx::query(
        "SELECT circuit_id, kind, non_bridging, grid_id,
                substation_osm_type::text AS sub_type, substation_osm_id,
                max_voltage, voltages, frequency, is_dc, length_km, effective_km,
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
        let Some(kind) = SolvedCircuitKind::from_db_str(r.get("kind")) else {
            continue;
        };
        let freq_raw: Option<String> = r.get("frequency");
        let freq = if r.get::<bool, _>("is_dc") {
            LineFreq::Dc
        } else {
            classify_frequency(freq_raw.as_deref())
        };
        let bbox = match r.get::<Option<Vec<f64>>, _>("bbox").as_deref() {
            Some([w, s, e, n]) => [*w, *s, *e, *n],
            _ => [0.0; 4],
        };
        let sub_id: Option<i64> = r.get("substation_osm_id");
        let non_bridging: bool = r.get("non_bridging");
        old_grid_ids.insert(cid, r.get("grid_id"));
        cid_to_idx.insert(cid, circuits.len());
        circuits.push(SolvedCircuit {
            circuit_id: cid,
            kind,
            non_bridging_reason: non_bridging.then_some(NonBridgingReason::TaggedOpen),
            non_bridging_via_node_id: None,
            substation_osm_type: r
                .get::<Option<String>, _>("sub_type")
                .and_then(|s| s.chars().next()),
            substation_osm_id: sub_id,
            bus_index: None,
            bus_count: None,
            max_voltage: r.get("max_voltage"),
            voltages: r.get::<Option<Vec<i32>>, _>("voltages").unwrap_or_default(),
            freq,
            frequency_raw: freq_raw,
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
            notes: Vec::new(),
        });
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
        c.way_ids.sort_unstable();
        c.way_ids.dedup();
        if let Some(&first_way) = c.way_ids.first() {
            c.anchor_osm_id = first_way;
            c.anchor_is_split = split_ways.contains(&first_way);
        }
    }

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
        "SELECT circuit_a, circuit_b, link_kind, via_osm_type::text AS vt, via_osm_id, is_intertie
         FROM power_solved_circuit_edge",
    )
    .fetch_all(&mut **conn)
    .await
    .context("loading power_solved_circuit_edge for fast Stage 2")?;

    let mut edges = Vec::with_capacity(edge_rows.len());
    let mut old_intertie = Vec::with_capacity(edge_rows.len());
    for r in edge_rows {
        edges.push(SolvedCircuitEdge {
            circuit_a: r.get("circuit_a"),
            circuit_b: r.get("circuit_b"),
            link_kind: CircuitLinkKind::from_db_str(r.get("link_kind")),
            via_osm_type: r
                .get::<Option<String>, _>("vt")
                .and_then(|s| s.chars().next()),
            via_osm_id: r.get("via_osm_id"),
        });
        old_intertie.push(r.get::<bool, _>("is_intertie"));
    }

    // 2. Run the shared pure-graph Stage 2 solver (`lines = &[]`).
    let load_ms = start.elapsed().as_millis() as u64;
    let t_solve = Instant::now();
    let stage2 = solve_circuit_graph(&circuits, &edges, &[], GRID_SEEDS);
    let solve_ms = t_solve.elapsed().as_millis() as u64;

    let mut intertie_ca = Vec::new();
    let mut intertie_cb = Vec::new();
    let mut intertie_lk = Vec::new();
    let mut intertie_vid = Vec::new();
    let mut intertie_flag = Vec::new();
    for (e, was_it) in edges.iter().zip(old_intertie) {
        let now_it =
            stage2
                .intertie_edges
                .contains(&(e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id));
        if now_it != was_it {
            intertie_ca.push(e.circuit_a);
            intertie_cb.push(e.circuit_b);
            intertie_lk.push(e.link_kind.as_str().to_owned());
            intertie_vid.push(e.via_osm_id);
            intertie_flag.push(now_it);
        }
    }

    let mut changed_cids = Vec::new();
    let mut changed_gids = Vec::new();
    for c in &circuits {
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

    let mut split_refresh_cids: HashSet<i64> = changed_set.clone();
    for (&ca, &cb) in intertie_ca.iter().zip(intertie_cb.iter()) {
        split_refresh_cids.insert(ca);
        split_refresh_cids.insert(cb);
    }
    if !changed_set.is_empty() {
        for e in &edges {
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

    // 3. Stage & commit minimal diff-upsert transaction using shared helpers.
    let t_stage_copy = Instant::now();
    sqlx::raw_sql(DROP_FAST_STAGE2_TEMP_TABLES_SQL)
        .execute(&mut **conn)
        .await?;
    let stats_ddl = create_stats_staging_table_sql("tmp_fast_stats");
    let create_sql = format!(
        "CREATE TEMP TABLE tmp_fast_intertie_updates (
             circuit_a bigint NOT NULL, circuit_b bigint NOT NULL,
             link_kind text NOT NULL, via_osm_id bigint NOT NULL,
             is_intertie boolean NOT NULL,
             PRIMARY KEY (circuit_a, circuit_b, link_kind, via_osm_id)
         );
         {stats_ddl}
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
         );"
    );
    sqlx::raw_sql(AssertSqlSafe(create_sql))
        .execute(&mut **conn)
        .await?;

    copy_grid_stats(conn, "tmp_fast_stats", &stage2.stats).await?;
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

    let fast_edges_ddl = create_edges_agg_table_sql("tmp_fast_edges", true);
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
    let split_circuits_subquery = split_circuits_subquery_sql(
        "power_solved_circuit_member",
        "power_solved_circuit",
        "tmp_fast_edges",
    );
    let upsert_stats = diff_upsert_grid_stats_sql("tmp_fast_stats");
    let commit_sql = format!(
        "UPDATE power_solved_circuit sc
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

         {fast_edges_ddl}
         INSERT INTO tmp_fast_edges (circuit_id, edge_count, edges)
         {fast_edges_select};

         UPDATE power_grid_line_split sp
         SET grid_id = u.grid_id,
             circuits = ({split_circuits_subquery})
         FROM tmp_fast_split_updates u
         WHERE sp.osm_id = u.osm_id AND sp.part_idx = u.part_idx;

         {upsert_stats};
         {fast_summary_upsert};"
    );
    {
        let mut tx = conn
            .begin()
            .await
            .context("begin fast Stage 2 circuit-graph solve transaction")?;
        sqlx::raw_sql(AssertSqlSafe(commit_sql))
            .execute(&mut *tx)
            .await
            .context("committing fast Stage 2 circuit-graph solve")?;

        if !changed_cids.is_empty() || !dropped_ids.is_empty() || !split_way_ids.is_empty() {
            sqlx::raw_sql(
                "CREATE TEMP TABLE tmp_fast_s3_ways (osm_id bigint PRIMARY KEY) ON COMMIT DROP;
                 INSERT INTO tmp_fast_s3_ways (osm_id)
                 SELECT DISTINCT m.osm_id
                 FROM tmp_fast_changed_circuits fc
                 JOIN power_solved_circuit_member m
                   ON m.circuit_id = fc.circuit_id AND m.member_kind = 'L' AND m.osm_type = 'W'
                 UNION
                 SELECT osm_id FROM tmp_fast_dropped_mem WHERE osm_type = 'W'
                 UNION
                 SELECT osm_id FROM tmp_fast_split_updates
                 ON CONFLICT DO NOTHING;

                 CREATE TEMP TABLE tmp_fast_s3_subs (
                     osm_type char(1) NOT NULL,
                     osm_id bigint NOT NULL,
                     PRIMARY KEY (osm_type, osm_id)
                 ) ON COMMIT DROP;
                 INSERT INTO tmp_fast_s3_subs (osm_type, osm_id)
                 SELECT DISTINCT m.osm_type, m.osm_id
                 FROM tmp_fast_changed_circuits fc
                 JOIN power_solved_circuit_member m
                   ON m.circuit_id = fc.circuit_id AND m.member_kind = 'S'
                 UNION
                 SELECT osm_type, osm_id
                 FROM tmp_fast_dropped_mem
                 WHERE osm_type IN ('W', 'R')
                 ON CONFLICT DO NOTHING;",
            )
            .execute(&mut *tx)
            .await
            .context("building scoped Stage 3 focus scope for fast Stage 2")?;
            reconcile_scoped_stage3(&mut tx, "tmp_fast_s3_ways", "tmp_fast_s3_subs", None).await?;
        }

        tx.commit()
            .await
            .context("committing fast Stage 2 circuit-graph solve")?;
    }
    let commit_ms = t_commit.elapsed().as_millis() as u64;

    sqlx::raw_sql(DROP_FAST_STAGE2_TEMP_TABLES_SQL)
        .execute(&mut **conn)
        .await
        .context("dropping fast Stage 2 temp tables")?;

    let summary = FastStage2Summary {
        circuits: circuits.len(),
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
