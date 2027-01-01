//! Continuous history synchronization from live `osm2pgsql` tables (`power_line`,
//! `power_point`, `power_polygon`) via the `power_history_dirty` statement-trigger outbox.
//!
//! Mirrors the visual-change deduplication, 7-day blip filtering, and UTC-day quantization
//! semantics of `super::dedup` while executing set-based SQL batches directly inside PostGIS.

use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{PgPool, Postgres, Transaction};
use tracing::{info, warn};

use super::dedup::{DAY_SECS, DEFAULT_MIN_DURATION_SECS, MAX_VT_TS};

/// Default number of dirty keys drained per transaction batch.
pub const DEFAULT_SYNC_BATCH_SIZE: i64 = 2_000;

const META_LOWZOOM_DIRTY_KEY: &str = "history_lowzoom_dirty_at";
const META_LOWZOOM_REFRESHED_KEY: &str = "history_lowzoom_refreshed_at";
const META_POINT_LOWZOOM_DIRTY_KEY: &str = "history_point_lowzoom_dirty_at";
const META_POINT_LOWZOOM_REFRESHED_KEY: &str = "history_point_lowzoom_refreshed_at";
const SYNC_ADVISORY_LOCK_KEY: i64 = 7_065_776_572_686_973;

#[derive(Debug, Default, Clone, Copy)]
pub struct SyncSummary {
    pub dirty_claimed: u64,
    pub lines_updated: u64,
    pub points_updated: u64,
    pub polygons_updated: u64,
    pub lowzoom_dirty: bool,
    pub point_lowzoom_dirty: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum HistoryClusterTarget {
    All,
    Lines,
    Points,
    Polygons,
}

#[derive(Debug, Clone)]
pub struct ClusterTableResult {
    pub table: &'static str,
    pub index: &'static str,
    pub elapsed_ms: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReconcileSummary {
    pub lines_enqueued: u64,
    pub points_enqueued: u64,
    pub polygons_enqueued: u64,
    pub sync: SyncSummary,
}

/// Returns `true` when all three historical archive tables exist in `public`.
pub async fn history_tables_exist(pool: &PgPool) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT to_regclass('public.power_line_history') IS NOT NULL
            AND to_regclass('public.power_point_history') IS NOT NULL
            AND to_regclass('public.power_polygon_history') IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .context("checking whether power_*_history tables exist")
}

/// Returns the current number of pending keys in `power_history_dirty`.
pub async fn dirty_count(pool: &PgPool) -> Result<u64> {
    let has_table: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_history_dirty') IS NOT NULL")
            .fetch_one(pool)
            .await
            .context("checking whether power_history_dirty exists")?;
    if !has_table {
        return Ok(0);
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM power_history_dirty")
        .fetch_one(pool)
        .await
        .context("counting power_history_dirty rows")?;
    Ok(count.max(0) as u64)
}

/// Visual-change predicate for `power_line` vs open `power_line_history` row.
const LINE_VISUAL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.voltages IS DISTINCT FROM l.voltages
    OR h.is_dc IS DISTINCT FROM l.is_dc
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
    OR h.normally_open IS DISTINCT FROM l.normally_open
    OR h.circuits IS DISTINCT FROM l.circuits
    OR h.cables IS DISTINCT FROM l.cables
    OR NOT (
        h.geom = l.geom
        OR (
            NOT ST_IsEmpty(h.geom)
            AND NOT ST_IsEmpty(l.geom)
            AND ST_DWithin(ST_Envelope(h.geom), ST_Envelope(l.geom), 120)
            AND COALESCE(
                ST_HausdorffDistance(
                    ST_SimplifyPreserveTopology(h.geom, 150),
                    ST_SimplifyPreserveTopology(l.geom, 150)
                ),
                1e9
            ) <= 120
        )
    )
)";

/// Visual-change predicate for `power_point` vs open `power_point_history` row.
const POINT_VISUAL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
    OR (
        l.kind IN ('tower', 'pole', 'portal', 'switch', 'insulator', 'transformer', 'compensator', 'converter', 'connection', 'tap')
        AND (
            h.normally_open IS DISTINCT FROM l.normally_open
            OR h.jumper IS DISTINCT FROM l.jumper
            OR h.line_management IS DISTINCT FROM l.line_management
        )
    )
    OR (
        l.kind NOT IN ('tower', 'pole', 'portal', 'switch', 'insulator', 'transformer', 'compensator', 'converter', 'connection', 'tap')
        AND (
            h.voltages IS DISTINCT FROM l.voltages
            OR h.is_dc IS DISTINCT FROM l.is_dc
        )
    )
    OR (l.kind = 'substation' AND h.substation IS DISTINCT FROM l.substation)
    OR (
        l.kind IN ('plant', 'generator')
        AND (
            h.fuel IS DISTINCT FROM l.fuel
            OR h.capacity IS DISTINCT FROM l.capacity
        )
    )
    OR (l.kind IN ('plant', 'substation') AND h.name IS DISTINCT FROM l.name)
    OR NOT ST_DWithin(
        h.geom,
        l.geom,
        CASE
            WHEN l.kind IN ('tower', 'pole', 'portal', 'switch', 'insulator', 'transformer', 'compensator', 'converter', 'connection', 'tap')
            THEN 25
            ELSE 120
        END
    )
)";

/// Visual-change predicate for `power_polygon` vs open `power_polygon_history` row.
const POLYGON_VISUAL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.substation IS DISTINCT FROM l.substation
    OR h.fuel IS DISTINCT FROM l.fuel
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
    OR NOT (
        h.geom = l.geom
        OR (
            NOT ST_IsEmpty(h.geom)
            AND NOT ST_IsEmpty(l.geom)
            AND ST_DWithin(ST_Envelope(h.geom), ST_Envelope(l.geom), 25)
            AND COALESCE(
                ST_HausdorffDistance(
                    ST_SimplifyPreserveTopology(h.geom, 10),
                    ST_SimplifyPreserveTopology(l.geom, 10)
                ),
                1e9
            ) <= 25
        )
    )
)";

/// Line low-zoom eligibility predicate matching `sql/history/02_postload.sql`.
/// Wrapped in `COALESCE(..., false)` so `RETURNING` decoded into `bool` never sees SQL `NULL`.
fn line_lowzoom_eligible(prefix: &str) -> String {
    format!(
        "COALESCE({prefix}kind IN ('line', 'minor_line', 'cable', 'minor_cable') \
         AND ({prefix}max_voltage >= 40000 OR {prefix}is_dc) \
         AND NOT {prefix}disused, false)"
    )
}

/// Point low-zoom eligibility predicate matching `sql/history/02_postload.sql`.
/// Wrapped in `COALESCE(..., false)` so `RETURNING` decoded into `bool` never sees SQL `NULL`.
fn point_lowzoom_eligible(prefix: &str) -> String {
    format!(
        "COALESCE(({prefix}kind = 'substation' AND ({prefix}max_voltage >= 40000 OR {prefix}is_dc)) \
         OR ({prefix}kind = 'plant' AND NOT {prefix}disused AND {prefix}capacity > 30000000), false)"
    )
}

struct SyncTableSpec {
    table_kind: char,
    live_table: &'static str,
    history_table: &'static str,
    has_osm_type: bool,
    /// Comma-separated non-key, non-vf/vt columns shared by live & history (ending with geom).
    data_cols: &'static str,
    visual_changed_expr: &'static str,
    lowzoom_eligible: Option<fn(&str) -> String>,
    inplace_lowzoom_cols: &'static [&'static str],
}

impl SyncTableSpec {
    fn cols(&self) -> impl Iterator<Item = &str> {
        self.data_cols.split(',').map(str::trim)
    }

    fn key_match(&self, lhs: &str, rhs: &str) -> String {
        if self.has_osm_type {
            format!("{lhs}.osm_type = {rhs}.osm_type AND {lhs}.osm_id = {rhs}.osm_id")
        } else {
            format!("{lhs}.osm_id = {rhs}.osm_id")
        }
    }

    fn key_cols(&self, prefix: &str) -> String {
        if self.has_osm_type {
            format!("{prefix}osm_type, {prefix}osm_id")
        } else {
            format!("{prefix}osm_id")
        }
    }

    fn any_col_changed_expr(&self) -> String {
        let checks: Vec<_> = self
            .cols()
            .map(|c| format!("h.{c} IS DISTINCT FROM l.{c}"))
            .collect();
        format!("({})", checks.join(" OR "))
    }

    fn set_clause(&self) -> String {
        self.cols()
            .map(|c| format!("{c} = l.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn insert_cols(&self) -> (String, String) {
        let data_live = self
            .cols()
            .map(|c| format!("l.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        (
            format!("{}, {}, vf, vt", self.key_cols(""), self.data_cols),
            format!("{}, {data_live}, d.day_ts, $1", self.key_cols("l.")),
        )
    }
}

const LINE_SYNC_SPEC: SyncTableSpec = SyncTableSpec {
    table_kind: 'L',
    live_table: "power_line",
    history_table: "power_line_history",
    has_osm_type: false,
    data_cols: "kind, line_subtype, location, layer, construction, disused, normally_open, \
                voltages, max_voltage, frequency, is_dc, cables, circuits, \
                name, ref, refs, operator, operator_wikidata, start_date, wikidata, wikipedia, website, geom",
    visual_changed_expr: LINE_VISUAL_CHANGED_EXPR,
    lowzoom_eligible: Some(line_lowzoom_eligible),
    inplace_lowzoom_cols: &[
        "kind",
        "max_voltage",
        "is_dc",
        "construction",
        "disused",
        "geom",
    ],
};

const POINT_SYNC_SPEC: SyncTableSpec = SyncTableSpec {
    table_kind: 'P',
    live_table: "power_point",
    history_table: "power_point_history",
    has_osm_type: true,
    data_cols: "kind, substation, compensator, switch, transformer, rating, \
                location, construction, disused, normally_open, jumper, line_management, \
                voltages, max_voltage, frequency, is_dc, fuel, capacity, \
                name, ref, refs, operator, operator_wikidata, start_date, wikidata, wikipedia, website, geom",
    visual_changed_expr: POINT_VISUAL_CHANGED_EXPR,
    lowzoom_eligible: Some(point_lowzoom_eligible),
    inplace_lowzoom_cols: &[],
};

const POLYGON_SYNC_SPEC: SyncTableSpec = SyncTableSpec {
    table_kind: 'G',
    live_table: "power_polygon",
    history_table: "power_polygon_history",
    has_osm_type: true,
    data_cols: "kind, substation, fuel, construction, disused, geom",
    visual_changed_expr: POLYGON_VISUAL_CHANGED_EXPR,
    lowzoom_eligible: None,
    inplace_lowzoom_cols: &[],
};

async fn run_sync_step(
    tx: &mut Transaction<'_, Postgres>,
    sql: String,
    max_vt: i64,
    min_dur: Option<i64>,
    returning_lowzoom: bool,
    ctx: &str,
) -> Result<(u64, bool)> {
    if returning_lowzoom {
        let mut q = sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(sql)).bind(max_vt);
        if let Some(d) = min_dur {
            q = q.bind(d);
        }
        let rows = q
            .fetch_all(&mut **tx)
            .await
            .with_context(|| ctx.to_owned())?;
        Ok((rows.len() as u64, rows.into_iter().any(|v| v)))
    } else {
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(max_vt);
        if let Some(d) = min_dur {
            q = q.bind(d);
        }
        let n = q
            .execute(&mut **tx)
            .await
            .with_context(|| ctx.to_owned())?
            .rows_affected();
        Ok((n, false))
    }
}

async fn sync_table_batch(
    tx: &mut Transaction<'_, Postgres>,
    spec: &SyncTableSpec,
) -> Result<(u64, bool)> {
    let max_vt = i64::from(MAX_VT_TS);
    let min_dur = i64::from(DEFAULT_MIN_DURATION_SECS);
    let tk = spec.table_kind;
    let live = spec.live_table;
    let hist = spec.history_table;
    let h_d = spec.key_match("h", "d");
    let l_d = spec.key_match("l", "d");
    let any_changed = spec.any_col_changed_expr();
    let vis_changed = spec.visual_changed_expr;
    let set_clause = spec.set_clause();
    let (ins_cols, sel_cols) = spec.insert_cols();

    let ret_lz = spec.lowzoom_eligible.is_some();
    let ret_h = spec
        .lowzoom_eligible
        .map(|f| format!(" RETURNING {}", f("h.")))
        .unwrap_or_default();
    let ret_bare = spec
        .lowzoom_eligible
        .map(|f| format!(" RETURNING {}", f("")))
        .unwrap_or_default();

    let mut touched = 0u64;
    let mut lowzoom_dirty = false;
    let mut acc = |(n, lz)| {
        touched += n;
        lowzoom_dirty |= lz;
    };

    // 1a. Deleted live features whose open history interval lasted < 7 days -> drop blip.
    acc(run_sync_step(
        tx,
        format!(
            "DELETE FROM {hist} h
             USING tmp_dirty_batch d
             WHERE d.table_kind = '{tk}'
               AND {h_d}
               AND h.vt = $1
               AND NOT EXISTS (SELECT 1 FROM {live} l WHERE {l_d})
               AND (d.day_ts - h.vf) < $2{ret_h}"
        ),
        max_vt,
        Some(min_dur),
        ret_lz,
        &format!("deleting short-lived missing {hist} rows"),
    )
    .await?);

    // 1b. Deleted live features whose open history interval lasted >= 7 days -> close at day_ts.
    acc(run_sync_step(
        tx,
        format!(
            "UPDATE {hist} h
             SET vt = d.day_ts
             FROM tmp_dirty_batch d
             WHERE d.table_kind = '{tk}'
               AND {h_d}
               AND h.vt = $1
               AND NOT EXISTS (SELECT 1 FROM {live} l WHERE {l_d})
               AND (d.day_ts - h.vf) >= $2{ret_h}"
        ),
        max_vt,
        Some(min_dur),
        ret_lz,
        &format!("closing deleted {hist} rows"),
    )
    .await?);

    // 2a. Existing live + open history with non-visual edit OR short (<7d / same-day) open interval -> update in-place.
    let inplace_sql = if let Some(lz_fn) = spec.lowzoom_eligible {
        let lz_h = lz_fn("h.");
        let lz_l = lz_fn("l.");
        let prev_d = spec.key_match("prev", "d");
        let prev_extra = if spec.inplace_lowzoom_cols.is_empty() {
            String::new()
        } else {
            format!(
                ", {}",
                spec.inplace_lowzoom_cols
                    .iter()
                    .map(|c| format!("h.{c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let ret_inplace = if spec.inplace_lowzoom_cols.is_empty() {
            format!("(prev.was_lowzoom OR {lz_l})")
        } else {
            let diffs = spec
                .inplace_lowzoom_cols
                .iter()
                .map(|c| format!("prev.{c} IS DISTINCT FROM l.{c}"))
                .collect::<Vec<_>>()
                .join(" OR ");
            format!("((prev.was_lowzoom OR {lz_l}) AND ({diffs}))")
        };
        format!(
            "WITH prev AS (
                 SELECT {}{prev_extra}, {lz_h} AS was_lowzoom
                 FROM {hist} h
                 JOIN tmp_dirty_batch d ON d.table_kind = '{tk}' AND {h_d}
                 WHERE h.vt = $1
             )
             UPDATE {hist} h
             SET {set_clause}
             FROM tmp_dirty_batch d
             JOIN {live} l ON {l_d}
             JOIN prev ON {prev_d}
             WHERE d.table_kind = '{tk}'
               AND {h_d}
               AND h.vt = $1
               AND {any_changed}
               AND (NOT {vis_changed} OR (d.day_ts - h.vf) < $2)
             RETURNING {ret_inplace}",
            spec.key_cols("h.")
        )
    } else {
        format!(
            "UPDATE {hist} h
             SET {set_clause}
             FROM tmp_dirty_batch d
             JOIN {live} l ON {l_d}
             WHERE d.table_kind = '{tk}'
               AND {h_d}
               AND h.vt = $1
               AND {any_changed}
               AND (NOT {vis_changed} OR (d.day_ts - h.vf) < $2)"
        )
    };
    acc(run_sync_step(
        tx,
        inplace_sql,
        max_vt,
        Some(min_dur),
        ret_lz,
        &format!("updating {hist} rows in-place"),
    )
    .await?);

    // 2b. Existing live + open history with visual change AND open interval >= 7d -> close old interval.
    acc(run_sync_step(
        tx,
        format!(
            "UPDATE {hist} h
             SET vt = d.day_ts
             FROM tmp_dirty_batch d
             JOIN {live} l ON {l_d}
             WHERE d.table_kind = '{tk}'
               AND {h_d}
               AND h.vt = $1
               AND {vis_changed}
               AND (d.day_ts - h.vf) >= $2{ret_h}"
        ),
        max_vt,
        Some(min_dur),
        ret_lz,
        &format!("closing visually changed {hist} intervals"),
    )
    .await?);

    // 3. New live features (or just-split features from 2b) with no open row -> insert open interval.
    acc(run_sync_step(
        tx,
        format!(
            "INSERT INTO {hist} ({ins_cols})
             SELECT {sel_cols}
             FROM tmp_dirty_batch d
             JOIN {live} l ON {l_d}
             WHERE d.table_kind = '{tk}'
               AND NOT EXISTS (
                   SELECT 1 FROM {hist} h
                   WHERE {h_d} AND h.vt = $1
               ){ret_bare}"
        ),
        max_vt,
        None,
        ret_lz,
        &format!("inserting new open {hist} rows"),
    )
    .await?);

    Ok((touched, lowzoom_dirty))
}

/// Drain `power_history_dirty` in bounded transactional batches until empty.
pub async fn drain_outbox(pool: &PgPool, batch_size: i64) -> Result<SyncSummary> {
    let t0 = Instant::now();
    if !history_tables_exist(pool).await? {
        return Ok(SyncSummary::default());
    }
    let has_dirty: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_history_dirty') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if !has_dirty {
        return Ok(SyncSummary::default());
    }

    let day_secs = f64::from(DAY_SECS);
    let mut summary = SyncSummary::default();

    loop {
        let mut tx = pool.begin().await.context("starting history sync tx")?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SYNC_ADVISORY_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .context("acquiring history sync advisory lock")?;
        sqlx::raw_sql(
            "CREATE TEMP TABLE tmp_dirty_batch (
                 table_kind char(1) NOT NULL,
                 osm_type   char(1) NOT NULL,
                 osm_id     bigint  NOT NULL,
                 day_ts     bigint  NOT NULL
             ) ON COMMIT DROP",
        )
        .execute(&mut *tx)
        .await
        .context("creating tmp_dirty_batch")?;

        let counts: (i64, i64, i64) = sqlx::query_as(
            "WITH claimed AS (
                 DELETE FROM power_history_dirty
                 WHERE (table_kind, osm_type, osm_id) IN (
                     SELECT table_kind, osm_type, osm_id
                     FROM power_history_dirty
                     ORDER BY dirty_at
                     LIMIT $1
                 )
                 RETURNING table_kind, osm_type, osm_id, dirty_at
             ),
             inserted AS (
                 INSERT INTO tmp_dirty_batch (table_kind, osm_type, osm_id, day_ts)
                 SELECT
                     table_kind,
                     osm_type,
                     osm_id,
                     (floor(EXTRACT(EPOCH FROM dirty_at) / $2)::bigint * $3)
                 FROM claimed
                 RETURNING table_kind
             )
             SELECT
                 count(*) FILTER (WHERE table_kind = 'L'),
                 count(*) FILTER (WHERE table_kind = 'P'),
                 count(*) FILTER (WHERE table_kind = 'G')
             FROM inserted",
        )
        .bind(batch_size.max(1))
        .bind(day_secs)
        .bind(i64::from(DAY_SECS))
        .fetch_one(&mut *tx)
        .await
        .context("claiming power_history_dirty batch")?;

        let batch_total = (counts.0 + counts.1 + counts.2) as u64;
        if batch_total == 0 {
            tx.rollback().await?;
            break;
        }
        summary.dirty_claimed += batch_total;

        if counts.0 > 0 {
            let (n, lz) = sync_table_batch(&mut tx, &LINE_SYNC_SPEC).await?;
            summary.lines_updated += n;
            summary.lowzoom_dirty |= lz;
        }
        if counts.1 > 0 {
            let (n, plz) = sync_table_batch(&mut tx, &POINT_SYNC_SPEC).await?;
            summary.points_updated += n;
            summary.point_lowzoom_dirty |= plz;
        }
        if counts.2 > 0 {
            let (n, _) = sync_table_batch(&mut tx, &POLYGON_SYNC_SPEC).await?;
            summary.polygons_updated += n;
        }

        tx.commit().await.context("committing history sync batch")?;

        if (batch_total as i64) < batch_size {
            break;
        }
    }

    if summary.lowzoom_dirty {
        crate::meta::set_timestamp(pool, META_LOWZOOM_DIRTY_KEY).await?;
    }
    if summary.point_lowzoom_dirty {
        crate::meta::set_timestamp(pool, META_POINT_LOWZOOM_DIRTY_KEY).await?;
    }

    summary.elapsed_ms = t0.elapsed().as_millis() as u64;
    if summary.dirty_claimed > 0 {
        info!(
            dirty_claimed = summary.dirty_claimed,
            lines_updated = summary.lines_updated,
            points_updated = summary.points_updated,
            polygons_updated = summary.polygons_updated,
            lowzoom_dirty = summary.lowzoom_dirty,
            point_lowzoom_dirty = summary.point_lowzoom_dirty,
            elapsed_ms = summary.elapsed_ms,
            "drained power_history_dirty outbox"
        );
    }

    Ok(summary)
}

async fn refresh_single_history_matview(
    pool: &PgPool,
    matview: &str,
    dirty_key: &str,
    refreshed_key: &str,
    force: bool,
) -> Result<bool> {
    let has_mv: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(format!("public.{matview}"))
        .fetch_one(pool)
        .await?;
    if !has_mv {
        return Ok(false);
    }

    if !force {
        let is_dirty: bool = sqlx::query_scalar(
            "SELECT COALESCE(
                 (SELECT value::timestamptz FROM powermap_meta WHERE key = $1)
                 > COALESCE(
                     (SELECT value::timestamptz FROM powermap_meta WHERE key = $2),
                     '-infinity'::timestamptz
                 ),
                 false
             )",
        )
        .bind(dirty_key)
        .bind(refreshed_key)
        .fetch_one(pool)
        .await
        .unwrap_or(false);
        if !is_dirty {
            return Ok(false);
        }
    }

    let t0 = Instant::now();
    let sql = format!("REFRESH MATERIALIZED VIEW CONCURRENTLY {matview};");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .with_context(|| format!("refreshing {matview} concurrently"))?;
    crate::meta::set_timestamp(pool, refreshed_key).await?;
    info!(
        matview,
        elapsed_ms = t0.elapsed().as_millis(),
        "history lowzoom materialized view refreshed"
    );
    Ok(true)
}

/// Refresh `power_line_history_lowzoom` and `power_point_history_lowzoom` concurrently
/// when marked dirty (or `force = true`).
pub async fn refresh_history_lowzoom(pool: &PgPool, force: bool) -> Result<bool> {
    let lines = refresh_single_history_matview(
        pool,
        "power_line_history_lowzoom",
        META_LOWZOOM_DIRTY_KEY,
        META_LOWZOOM_REFRESHED_KEY,
        force,
    )
    .await?;
    let points = refresh_single_history_matview(
        pool,
        "power_point_history_lowzoom",
        META_POINT_LOWZOOM_DIRTY_KEY,
        META_POINT_LOWZOOM_REFRESHED_KEY,
        force,
    )
    .await?;
    Ok(lines || points)
}

async fn cluster_history_tables_inner(
    conn: &mut sqlx::pool::PoolConnection<Postgres>,
    targets: &[(&'static str, &'static str)],
) -> Result<Vec<ClusterTableResult>> {
    let mut results = Vec::with_capacity(targets.len());
    for &(table, index) in targets {
        let exists: bool = sqlx::query_scalar(
            "SELECT to_regclass($1) IS NOT NULL AND to_regclass($2) IS NOT NULL",
        )
        .bind(format!("public.{table}"))
        .bind(format!("public.{index}"))
        .fetch_one(&mut **conn)
        .await?;
        if !exists {
            info!(
                table,
                index, "skipping cluster; history table or index absent"
            );
            continue;
        }

        let t0 = Instant::now();
        info!(table, index, "clustering history table on spatial index");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CLUSTER {table} USING {index}"
        )))
        .execute(&mut **conn)
        .await
        .with_context(|| format!("clustering {table} using {index}"))?;

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("ANALYZE {table}")))
            .execute(&mut **conn)
            .await
            .with_context(|| format!("analyzing {table} after cluster"))?;

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        info!(
            table,
            index, elapsed_ms, "clustered and analyzed history table"
        );
        results.push(ClusterTableResult {
            table,
            index,
            elapsed_ms,
        });
    }
    Ok(results)
}

/// Spatially cluster one or all `power_*_history` tables on their GiST geometry
/// indexes and run `ANALYZE` to eliminate random heap I/O on cold tiles.
///
/// Note: `CLUSTER` acquires an `ACCESS EXCLUSIVE` lock on each target history
/// table while rewriting it (live `power_*` tables remain unaffected).
pub async fn cluster_history_tables(
    pool: &PgPool,
    target: HistoryClusterTarget,
) -> Result<Vec<ClusterTableResult>> {
    let targets: &[(&'static str, &'static str)] = match target {
        HistoryClusterTarget::All => &[
            ("power_line_history", "power_line_history_geom_idx"),
            ("power_point_history", "power_point_history_geom_idx"),
            ("power_polygon_history", "power_polygon_history_geom_idx"),
        ],
        HistoryClusterTarget::Lines => &[("power_line_history", "power_line_history_geom_idx")],
        HistoryClusterTarget::Points => &[("power_point_history", "power_point_history_geom_idx")],
        HistoryClusterTarget::Polygons => {
            &[("power_polygon_history", "power_polygon_history_geom_idx")]
        }
    };

    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for history clustering")?;
    sqlx::raw_sql("SET statement_timeout = 0")
        .execute(&mut *conn)
        .await
        .context("clearing statement_timeout before history clustering")?;

    let res = cluster_history_tables_inner(&mut conn, targets).await;
    if let Err(err) = sqlx::raw_sql("RESET statement_timeout")
        .execute(&mut *conn)
        .await
    {
        warn!(%err, "failed to reset statement_timeout after clustering; closing connection");
        let _ = conn.close().await;
    }
    res
}

async fn enqueue_reconcile_table(pool: &PgPool, spec: &SyncTableSpec, max_vt: i64) -> Result<u64> {
    let osm_type_expr = if spec.has_osm_type {
        "COALESCE(l.osm_type, h.osm_type)"
    } else {
        "'W'"
    };
    let join_cond = spec.key_match("h", "l");
    let any_changed = spec.any_col_changed_expr();
    let sql = format!(
        "INSERT INTO power_history_dirty (table_kind, osm_type, osm_id, dirty_at)
         SELECT DISTINCT '{}', {osm_type_expr}, COALESCE(l.osm_id, h.osm_id), now()
         FROM {} l
         FULL OUTER JOIN (
             SELECT * FROM {} WHERE vt = $1
         ) h ON {join_cond}
         WHERE l.osm_id IS NULL
            OR h.osm_id IS NULL
            OR {any_changed}
         ON CONFLICT (table_kind, osm_type, osm_id)
         DO UPDATE SET dirty_at = EXCLUDED.dirty_at",
        spec.table_kind, spec.live_table, spec.history_table
    );
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(max_vt)
        .execute(pool)
        .await
        .with_context(|| format!("reconciling {} vs {}", spec.live_table, spec.history_table))?
        .rows_affected())
}

/// One-time reconciliation diff between live `power_*` tables and open `power_*_history` rows.
/// Enqueues all diverged/added/deleted keys into `power_history_dirty` and drains them.
pub async fn reconcile_from_live(pool: &PgPool, batch_size: i64) -> Result<ReconcileSummary> {
    if !history_tables_exist(pool).await? {
        return Ok(ReconcileSummary::default());
    }

    let max_vt = i64::from(MAX_VT_TS);
    let t0 = Instant::now();
    let lines_enqueued = enqueue_reconcile_table(pool, &LINE_SYNC_SPEC, max_vt).await?;
    let polygons_enqueued = enqueue_reconcile_table(pool, &POLYGON_SYNC_SPEC, max_vt).await?;
    let points_enqueued = enqueue_reconcile_table(pool, &POINT_SYNC_SPEC, max_vt).await?;

    info!(
        lines_enqueued,
        polygons_enqueued,
        points_enqueued,
        elapsed_ms = t0.elapsed().as_millis(),
        "reconcile diff enqueued into power_history_dirty"
    );

    let sync = drain_outbox(pool, batch_size).await?;
    Ok(ReconcileSummary {
        lines_enqueued,
        points_enqueued,
        polygons_enqueued,
        sync,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowzoom_predicates_coalesce_null_to_false() {
        let line_expr = line_lowzoom_eligible("h.");
        assert!(line_expr.starts_with("COALESCE("));
        assert!(line_expr.ends_with(", false)"));
        assert!(line_expr.contains("h.max_voltage >= 40000"));

        let point_expr = point_lowzoom_eligible("l.");
        assert!(point_expr.starts_with("COALESCE("));
        assert!(point_expr.ends_with(", false)"));
        assert!(point_expr.contains("l.capacity > 30000000"));
    }

    #[test]
    fn sync_specs_cover_all_metadata_columns_in_reconcile_expr() {
        let line_expr = LINE_SYNC_SPEC.any_col_changed_expr();
        for col in [
            "normally_open",
            "refs",
            "wikidata",
            "wikipedia",
            "website",
            "voltages",
            "geom",
        ] {
            assert!(line_expr.contains(&format!("h.{col} IS DISTINCT FROM l.{col}")));
        }
        let point_expr = POINT_SYNC_SPEC.any_col_changed_expr();
        for col in [
            "compensator",
            "switch",
            "transformer",
            "rating",
            "normally_open",
            "jumper",
            "line_management",
            "voltages",
            "refs",
            "website",
            "geom",
        ] {
            assert!(point_expr.contains(&format!("h.{col} IS DISTINCT FROM l.{col}")));
        }
    }
}
