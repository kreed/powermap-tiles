pub mod circuits;
pub mod delta;
pub mod fetch;
pub mod persist;
pub mod seams;
pub mod seeds;
pub mod solve;
pub mod types;

use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::PgPool;
use tracing::{info, warn};

pub use seeds::{GRID_SEEDS, GRID_SOLVE_ADVISORY_LOCK_KEY, GridSeed, LineFreq, classify_frequency};
pub use solve::{
    GraphSolveOutput, GridMembership, GridRunSummary, GridStatRow, LineSplitPart, PersistedSeamRow,
    Stage2Output, project_child_memberships, solve_circuit_graph, solve_grids_from_circuits,
};

/// Acquire the global grid-solver PostgreSQL advisory lock, run `f`, roll back
/// on error, and cleanly release the lock (closing the connection if unlock fails).
pub(crate) async fn with_grid_advisory_lock<T, F>(
    pool: &PgPool,
    label: &str,
    f: F,
) -> Result<Option<T>>
where
    F: for<'c> FnOnce(
        &'c mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T>> + Send + 'c>,
    >,
{
    let mut conn = pool
        .acquire()
        .await
        .with_context(|| format!("acquiring connection for {label}"))?;

    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("acquiring grid solver advisory lock for {label}"))?;
    if !locked {
        info!(
            pass = label,
            "another grid solver pass holds the advisory lock; skipping"
        );
        return Ok(None);
    }

    let result = f(&mut conn).await;
    if result.is_err() {
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
    }
    if let Err(err) = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .execute(&mut *conn)
        .await
    {
        warn!(%err, pass = label, "failed to release grid solver advisory lock; closing connection");
        let _ = conn.close().await;
    }
    result.map(Some)
}

/// Compute Stage 1 electrical connectivity (mapped + synthetic circuits &
/// substation buses) and Stage 2 synchronous AC grid membership + weighted
/// seams, then atomically diff-upsert all sidecar tables without taking
/// `ACCESS EXCLUSIVE` locks on Martin's read tables.
pub async fn try_compute_and_store_grids(pool: &PgPool) -> Result<Option<GridRunSummary>> {
    with_grid_advisory_lock(pool, "compute-grids", |conn| {
        Box::pin(compute_and_store_grids_locked(conn))
    })
    .await
}

/// Run a full Stage 1 + Stage 2 pass, returning an error if another pass already
/// holds the advisory lock.
pub async fn compute_and_store_grids(pool: &PgPool) -> Result<GridRunSummary> {
    try_compute_and_store_grids(pool).await?.ok_or_else(|| {
        anyhow::anyhow!("another grid computation pass already holds the advisory lock")
    })
}

async fn compute_and_store_grids_locked(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<GridRunSummary> {
    let start = Instant::now();
    let solve_started_at: String = sqlx::query_scalar("SELECT now()::text")
        .fetch_one(&mut **conn)
        .await
        .context("recording grid solve start timestamp")?;

    let graph = fetch::fetch_circuit_graph(conn).await?;
    let fetch_ms = start.elapsed().as_millis();

    let stage1_start = Instant::now();
    let circuit_out = circuits::solve_circuits(
        &graph.lines,
        &graph.blocked_nodes,
        &graph.crossing_nodes,
        &graph.substations,
        &graph.mapped_circuits,
    );
    let stage1_ms = stage1_start.elapsed().as_millis();

    let stage2_start = Instant::now();
    let stage2 = solve::solve_grids_from_circuits(&circuit_out, &graph.lines, GRID_SEEDS);
    let stage2_ms = stage2_start.elapsed().as_millis();

    let counts = persist::stage_and_commit_full_solve(
        conn,
        &solve_started_at,
        graph.has_slim_ways,
        &graph.lines,
        &circuit_out,
        &stage2,
    )
    .await?;

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let total_circuits = circuit_out.circuits.len();
    let top_summary: Vec<String> = stage2
        .stats
        .iter()
        .take(10)
        .map(|s| format!("{}({}w/{:.0}km)", s.grid_id, s.way_count, s.approx_km))
        .collect();

    info!(
        bulk_lines = graph.lines.len(),
        substations = graph.substations.len(),
        mapped_circuits = graph.mapped_circuits.len(),
        solved_circuits = total_circuits,
        circuit_edges = circuit_out.edges.len(),
        multi_circuit_ways = circuit_out.multi_circuit_ways,
        open_circuit_ways = circuit_out.open_circuit_ways,
        circuit_partitioned_nodes = circuit_out.circuit_partitioned_nodes,
        grids = stage2.stats.len(),
        members = counts.staged_members,
        hvdc_circuits_tagged = stage2.hvdc_circuits_tagged,
        intertie_edges = stage2.intertie_edges.len(),
        multi_grid_members = counts.staged_multi_grid_members,
        split_ways = counts.staged_split_ways,
        split_parts = counts.staged_split_parts,
        collisions = stage2.seed_collisions,
        persisted_seam_hops = stage2.seams.len(),
        freq_blocked_nodes = circuit_out.freq_blocked_nodes,
        freq_blocked_subs = circuit_out.freq_blocked_subs,
        fetch_ms,
        stage1_ms,
        stage2_ms,
        elapsed_ms,
        top = %top_summary.join(", "),
        "two-stage circuit and synchronous grid solve complete"
    );

    Ok(GridRunSummary {
        grids: stage2.stats.len(),
        members: usize::try_from(counts.staged_members).unwrap_or(0),
        circuits: total_circuits,
        collisions: stage2.seed_collisions,
        elapsed_ms,
    })
}
