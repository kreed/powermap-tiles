//! Continuous history synchronization from live `osm2pgsql` tables (`power_line`,
//! `power_point`, `power_polygon`) via the `power_history_dirty` statement-trigger outbox.
//!
//! Mirrors the visual-change deduplication, 7-day blip filtering, and UTC-day quantization
//! semantics of `super::dedup` while executing set-based SQL batches directly inside PostGIS.

use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{PgPool, Postgres, Transaction};
use tracing::info;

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
    let exists: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.power_line_history') IS NOT NULL
            AND to_regclass('public.power_point_history') IS NOT NULL
            AND to_regclass('public.power_polygon_history') IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .context("checking whether power_*_history tables exist")?;
    Ok(exists)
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

/// Idempotently ensure the non-blocking partial open-row indexes on `power_*_history`
/// and the unique `id` index on `power_line_history_lowzoom` exist before draining.
pub async fn ensure_sync_indexes(pool: &PgPool) -> Result<()> {
    if !history_tables_exist(pool).await? {
        return Ok(());
    }

    let statements = [
        (
            "power_line_history_open_idx",
            format!(
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS power_line_history_open_idx \
                 ON power_line_history (osm_id) WHERE vt = {MAX_VT_TS}"
            ),
        ),
        (
            "power_point_history_open_idx",
            format!(
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_history_open_idx \
                 ON power_point_history (osm_type, osm_id) WHERE vt = {MAX_VT_TS}"
            ),
        ),
        (
            "power_polygon_history_open_idx",
            format!(
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS power_polygon_history_open_idx \
                 ON power_polygon_history (osm_type, osm_id) WHERE vt = {MAX_VT_TS}"
            ),
        ),
        (
            "power_point_history_area_join_idx",
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_history_area_join_idx \
             ON power_point_history (osm_type, osm_id, vf, vt) \
             WHERE kind IN ('substation', 'plant', 'generator', 'switchgear')"
                .to_owned(),
        ),
    ];

    for (name, sql) in statements {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(format!("public.{name}"))
            .fetch_one(pool)
            .await?;
        if !exists {
            info!(index = name, "creating history open-row index concurrently");
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(pool)
                .await
                .with_context(|| format!("creating {name}"))?;
        }
    }

    let has_lowzoom: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_line_history_lowzoom') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if has_lowzoom {
        let has_uidx: bool = sqlx::query_scalar(
            "SELECT to_regclass('public.power_line_history_lowzoom_uidx') IS NOT NULL",
        )
        .fetch_one(pool)
        .await?;
        if !has_uidx {
            info!(
                index = "power_line_history_lowzoom_uidx",
                "creating unique index on power_line_history_lowzoom concurrently"
            );
            sqlx::raw_sql(
                "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS power_line_history_lowzoom_uidx \
                 ON power_line_history_lowzoom (id)",
            )
            .execute(pool)
            .await
            .context("creating power_line_history_lowzoom_uidx")?;
        }
    }

    Ok(())
}

/// Visual-change predicate for `power_line` vs open `power_line_history` row
/// (matches `dedup.rs`: kind, voltages, is_dc, construction, disused, circuits, cables,
/// plus ~120 m simplified Hausdorff geometry threshold).
const LINE_VISUAL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.voltages IS DISTINCT FROM l.voltages
    OR h.is_dc IS DISTINCT FROM l.is_dc
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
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

/// Visual-change predicate for `power_point` vs open `power_point_history` row
/// (matches `dedup.rs`: kind/construction/disused, voltage/dc for non-equipment,
/// substation subtype, fuel/capacity for plants/generators, name for plants/substations,
/// and 25 m equipment / 120 m site geometry threshold).
const POINT_VISUAL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
    OR (
        l.kind NOT IN ('tower', 'pole', 'portal', 'switch', 'insulator', 'transformer', 'compensator', 'converter')
        AND (
            h.max_voltage IS DISTINCT FROM l.max_voltage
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
            WHEN l.kind IN ('tower', 'pole', 'portal', 'switch', 'insulator', 'transformer', 'compensator', 'converter')
            THEN 25
            ELSE 120
        END
    )
)";

/// Visual-change predicate for `power_polygon` vs open `power_polygon_history` row
/// (matches `dedup.rs`: kind, substation, fuel, construction, disused, and ~25 m geometry threshold).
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
fn line_lowzoom_eligible(prefix: &str) -> String {
    format!(
        "({prefix}kind IN ('line', 'cable') \
         AND ({prefix}max_voltage >= 40000 OR {prefix}is_dc) \
         AND NOT {prefix}disused)"
    )
}

/// Point low-zoom eligibility predicate matching `sql/history/02_postload.sql`.
fn point_lowzoom_eligible(prefix: &str) -> String {
    format!(
        "(({prefix}kind = 'substation' AND ({prefix}max_voltage >= 40000 OR {prefix}is_dc)) \
         OR ({prefix}kind = 'plant' AND NOT {prefix}disused AND {prefix}capacity > 30000000))"
    )
}

/// True when any column stored in `power_line_history` differs from live `power_line`.
const LINE_ANY_COL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.line_subtype IS DISTINCT FROM l.line_subtype
    OR h.location IS DISTINCT FROM l.location
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
    OR h.voltages IS DISTINCT FROM l.voltages
    OR h.max_voltage IS DISTINCT FROM l.max_voltage
    OR h.voltage_pretty IS DISTINCT FROM l.voltage_pretty
    OR h.frequency IS DISTINCT FROM l.frequency
    OR h.is_dc IS DISTINCT FROM l.is_dc
    OR h.cables IS DISTINCT FROM l.cables
    OR h.circuits IS DISTINCT FROM l.circuits
    OR h.name IS DISTINCT FROM l.name
    OR h.ref IS DISTINCT FROM l.ref
    OR h.refs IS DISTINCT FROM l.refs
    OR h.operator IS DISTINCT FROM l.operator
    OR h.operator_wikidata IS DISTINCT FROM l.operator_wikidata
    OR h.start_date IS DISTINCT FROM l.start_date
    OR h.wikidata IS DISTINCT FROM l.wikidata
    OR h.wikipedia IS DISTINCT FROM l.wikipedia
    OR h.website IS DISTINCT FROM l.website
    OR h.geom IS DISTINCT FROM l.geom
)";

/// True when any column stored in `power_point_history` differs from live `power_point`.
const POINT_ANY_COL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.substation IS DISTINCT FROM l.substation
    OR h.compensator IS DISTINCT FROM l.compensator
    OR h.switch IS DISTINCT FROM l.switch
    OR h.transformer IS DISTINCT FROM l.transformer
    OR h.rating IS DISTINCT FROM l.rating
    OR h.location IS DISTINCT FROM l.location
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
    OR h.max_voltage IS DISTINCT FROM l.max_voltage
    OR h.voltage_pretty IS DISTINCT FROM l.voltage_pretty
    OR h.frequency IS DISTINCT FROM l.frequency
    OR h.is_dc IS DISTINCT FROM l.is_dc
    OR h.fuel IS DISTINCT FROM l.fuel
    OR h.capacity IS DISTINCT FROM l.capacity
    OR h.capacity_pretty IS DISTINCT FROM l.capacity_pretty
    OR h.name IS DISTINCT FROM l.name
    OR h.ref IS DISTINCT FROM l.ref
    OR h.refs IS DISTINCT FROM l.refs
    OR h.operator IS DISTINCT FROM l.operator
    OR h.operator_wikidata IS DISTINCT FROM l.operator_wikidata
    OR h.start_date IS DISTINCT FROM l.start_date
    OR h.wikidata IS DISTINCT FROM l.wikidata
    OR h.wikipedia IS DISTINCT FROM l.wikipedia
    OR h.website IS DISTINCT FROM l.website
    OR h.geom IS DISTINCT FROM l.geom
)";

/// True when any column stored in `power_polygon_history` differs from live `power_polygon`.
const POLYGON_ANY_COL_CHANGED_EXPR: &str = "(
    h.kind IS DISTINCT FROM l.kind
    OR h.substation IS DISTINCT FROM l.substation
    OR h.fuel IS DISTINCT FROM l.fuel
    OR h.construction IS DISTINCT FROM l.construction
    OR h.disused IS DISTINCT FROM l.disused
    OR h.geom IS DISTINCT FROM l.geom
)";

async fn sync_lines_batch(tx: &mut Transaction<'_, Postgres>) -> Result<(u64, bool)> {
    let max_vt = i64::from(MAX_VT_TS);
    let min_dur = i64::from(DEFAULT_MIN_DURATION_SECS);
    let lz_h = line_lowzoom_eligible("h.");
    let lz_l = line_lowzoom_eligible("l.");
    let lz_bare = line_lowzoom_eligible("");
    let mut touched = 0u64;
    let mut lowzoom_dirty = false;

    // 1a. Deleted live lines whose open history interval lasted < 7 days -> drop blip.
    let del_sql = format!(
        "DELETE FROM power_line_history h
         USING tmp_dirty_batch d
         WHERE d.table_kind = 'L'
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND NOT EXISTS (SELECT 1 FROM power_line l WHERE l.osm_id = d.osm_id)
           AND (d.day_ts - h.vf) < $2
         RETURNING {lz_h}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(del_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("deleting short-lived missing power_line_history rows")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    // 1b. Deleted live lines whose open history interval lasted >= 7 days -> close at day_ts.
    let close_sql = format!(
        "UPDATE power_line_history h
         SET vt = d.day_ts
         FROM tmp_dirty_batch d
         WHERE d.table_kind = 'L'
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND NOT EXISTS (SELECT 1 FROM power_line l WHERE l.osm_id = d.osm_id)
           AND (d.day_ts - h.vf) >= $2
         RETURNING {lz_h}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(close_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("closing deleted power_line_history rows")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    // 2a. Existing live + open history with non-visual edit OR short (<7d / same-day) open interval -> update in-place.
    let inplace_sql = format!(
        "WITH prev AS (
             SELECT
                 h.osm_id,
                 h.kind,
                 h.max_voltage,
                 h.is_dc,
                 h.construction,
                 h.disused,
                 h.geom,
                 {lz_h} AS was_lowzoom
             FROM power_line_history h
             JOIN tmp_dirty_batch d ON d.table_kind = 'L' AND h.osm_id = d.osm_id
             WHERE h.vt = $1
         )
         UPDATE power_line_history h
         SET kind = l.kind,
             line_subtype = l.line_subtype,
             location = l.location,
             construction = l.construction,
             disused = l.disused,
             voltages = l.voltages,
             max_voltage = l.max_voltage,
             voltage_pretty = l.voltage_pretty,
             frequency = l.frequency,
             is_dc = l.is_dc,
             cables = l.cables,
             circuits = l.circuits,
             name = l.name,
             ref = l.ref,
             refs = l.refs,
             operator = l.operator,
             operator_wikidata = l.operator_wikidata,
             start_date = l.start_date,
             wikidata = l.wikidata,
             wikipedia = l.wikipedia,
             website = l.website,
             geom = l.geom
         FROM tmp_dirty_batch d
         JOIN power_line l ON l.osm_id = d.osm_id
         JOIN prev ON prev.osm_id = d.osm_id
         WHERE d.table_kind = 'L'
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND {LINE_ANY_COL_CHANGED_EXPR}
           AND (NOT {LINE_VISUAL_CHANGED_EXPR} OR (d.day_ts - h.vf) < $2)
         RETURNING (
             (prev.was_lowzoom OR {lz_l})
             AND (
                 prev.kind IS DISTINCT FROM l.kind
                 OR prev.max_voltage IS DISTINCT FROM l.max_voltage
                 OR prev.is_dc IS DISTINCT FROM l.is_dc
                 OR prev.construction IS DISTINCT FROM l.construction
                 OR prev.disused IS DISTINCT FROM l.disused
                 OR prev.geom IS DISTINCT FROM l.geom
             )
         )"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(inplace_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("updating power_line_history rows in-place")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    // 2b. Existing live + open history with visual change AND open interval >= 7d -> close old interval.
    let split_close_sql = format!(
        "UPDATE power_line_history h
         SET vt = d.day_ts
         FROM tmp_dirty_batch d
         JOIN power_line l ON l.osm_id = d.osm_id
         WHERE d.table_kind = 'L'
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND {LINE_VISUAL_CHANGED_EXPR}
           AND (d.day_ts - h.vf) >= $2
         RETURNING {lz_h}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(split_close_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("closing visually changed power_line_history intervals")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    // 3. New live lines (or just-split lines from 2b) with no open row -> insert open interval.
    let insert_sql = format!(
        "INSERT INTO power_line_history (
             osm_id, kind, line_subtype, location, construction, disused,
             voltages, max_voltage, voltage_pretty, frequency, is_dc,
             cables, circuits, name, ref, refs, operator, operator_wikidata,
             start_date, wikidata, wikipedia, website, vf, vt, geom
         )
         SELECT
             l.osm_id, l.kind, l.line_subtype, l.location, l.construction, l.disused,
             l.voltages, l.max_voltage, l.voltage_pretty, l.frequency, l.is_dc,
             l.cables, l.circuits, l.name, l.ref, l.refs, l.operator, l.operator_wikidata,
             l.start_date, l.wikidata, l.wikipedia, l.website, d.day_ts, $1, l.geom
         FROM tmp_dirty_batch d
         JOIN power_line l ON l.osm_id = d.osm_id
         WHERE d.table_kind = 'L'
           AND NOT EXISTS (
               SELECT 1 FROM power_line_history h
               WHERE h.osm_id = d.osm_id AND h.vt = $1
           )
         RETURNING {lz_bare}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(insert_sql))
        .bind(max_vt)
        .fetch_all(&mut **tx)
        .await
        .context("inserting new open power_line_history rows")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    Ok((touched, lowzoom_dirty))
}

async fn sync_points_batch(tx: &mut Transaction<'_, Postgres>) -> Result<(u64, bool)> {
    let max_vt = i64::from(MAX_VT_TS);
    let min_dur = i64::from(DEFAULT_MIN_DURATION_SECS);
    let lz_h = point_lowzoom_eligible("h.");
    let lz_l = point_lowzoom_eligible("l.");
    let lz_bare = point_lowzoom_eligible("");
    let mut touched = 0u64;
    let mut lowzoom_dirty = false;

    let del_sql = format!(
        "DELETE FROM power_point_history h
         USING tmp_dirty_batch d
         WHERE d.table_kind = 'P'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND NOT EXISTS (
               SELECT 1 FROM power_point l
               WHERE l.osm_type = d.osm_type AND l.osm_id = d.osm_id
           )
           AND (d.day_ts - h.vf) < $2
         RETURNING {lz_h}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(del_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("deleting short-lived missing power_point_history rows")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    let close_sql = format!(
        "UPDATE power_point_history h
         SET vt = d.day_ts
         FROM tmp_dirty_batch d
         WHERE d.table_kind = 'P'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND NOT EXISTS (
               SELECT 1 FROM power_point l
               WHERE l.osm_type = d.osm_type AND l.osm_id = d.osm_id
           )
           AND (d.day_ts - h.vf) >= $2
         RETURNING {lz_h}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(close_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("closing deleted power_point_history rows")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    let inplace_sql = format!(
        "WITH prev AS (
             SELECT
                 h.osm_type,
                 h.osm_id,
                 {lz_h} AS was_lowzoom
             FROM power_point_history h
             JOIN tmp_dirty_batch d
               ON d.table_kind = 'P' AND h.osm_type = d.osm_type AND h.osm_id = d.osm_id
             WHERE h.vt = $1
         )
         UPDATE power_point_history h
         SET kind = l.kind,
             substation = l.substation,
             compensator = l.compensator,
             switch = l.switch,
             transformer = l.transformer,
             rating = l.rating,
             location = l.location,
             construction = l.construction,
             disused = l.disused,
             max_voltage = l.max_voltage,
             voltage_pretty = l.voltage_pretty,
             frequency = l.frequency,
             is_dc = l.is_dc,
             fuel = l.fuel,
             capacity = l.capacity,
             capacity_pretty = l.capacity_pretty,
             name = l.name,
             ref = l.ref,
             refs = l.refs,
             operator = l.operator,
             operator_wikidata = l.operator_wikidata,
             start_date = l.start_date,
             wikidata = l.wikidata,
             wikipedia = l.wikipedia,
             website = l.website,
             geom = l.geom
         FROM tmp_dirty_batch d
         JOIN power_point l ON l.osm_type = d.osm_type AND l.osm_id = d.osm_id
         JOIN prev ON prev.osm_type = d.osm_type AND prev.osm_id = d.osm_id
         WHERE d.table_kind = 'P'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND {POINT_ANY_COL_CHANGED_EXPR}
           AND (NOT {POINT_VISUAL_CHANGED_EXPR} OR (d.day_ts - h.vf) < $2)
         RETURNING (prev.was_lowzoom OR {lz_l})"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(inplace_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("updating power_point_history rows in-place")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    let split_close_sql = format!(
        "UPDATE power_point_history h
         SET vt = d.day_ts
         FROM tmp_dirty_batch d
         JOIN power_point l ON l.osm_type = d.osm_type AND l.osm_id = d.osm_id
         WHERE d.table_kind = 'P'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND {POINT_VISUAL_CHANGED_EXPR}
           AND (d.day_ts - h.vf) >= $2
         RETURNING {lz_h}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(split_close_sql))
        .bind(max_vt)
        .bind(min_dur)
        .fetch_all(&mut **tx)
        .await
        .context("closing visually changed power_point_history intervals")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    let insert_sql = format!(
        "INSERT INTO power_point_history (
             osm_type, osm_id, kind, substation, compensator, switch, transformer, rating,
             location, construction, disused,
             max_voltage, voltage_pretty, frequency, is_dc, fuel, capacity, capacity_pretty,
             name, ref, refs, operator, operator_wikidata, start_date,
             wikidata, wikipedia, website, vf, vt, geom
         )
         SELECT
             l.osm_type, l.osm_id, l.kind, l.substation, l.compensator, l.switch, l.transformer, l.rating,
             l.location, l.construction, l.disused,
             l.max_voltage, l.voltage_pretty, l.frequency, l.is_dc, l.fuel, l.capacity, l.capacity_pretty,
             l.name, l.ref, l.refs, l.operator, l.operator_wikidata, l.start_date,
             l.wikidata, l.wikipedia, l.website, d.day_ts, $1, l.geom
         FROM tmp_dirty_batch d
         JOIN power_point l ON l.osm_type = d.osm_type AND l.osm_id = d.osm_id
         WHERE d.table_kind = 'P'
           AND NOT EXISTS (
               SELECT 1 FROM power_point_history h
               WHERE h.osm_type = d.osm_type AND h.osm_id = d.osm_id AND h.vt = $1
           )
         RETURNING {lz_bare}"
    );
    let rows: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(insert_sql))
        .bind(max_vt)
        .fetch_all(&mut **tx)
        .await
        .context("inserting new open power_point_history rows")?;
    touched += rows.len() as u64;
    lowzoom_dirty |= rows.into_iter().any(|v| v);

    Ok((touched, lowzoom_dirty))
}

async fn sync_polygons_batch(tx: &mut Transaction<'_, Postgres>) -> Result<u64> {
    let max_vt = i64::from(MAX_VT_TS);
    let min_dur = i64::from(DEFAULT_MIN_DURATION_SECS);
    let mut touched = 0u64;

    touched += sqlx::query(
        "DELETE FROM power_polygon_history h
         USING tmp_dirty_batch d
         WHERE d.table_kind = 'G'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND NOT EXISTS (
               SELECT 1 FROM power_polygon l
               WHERE l.osm_type = d.osm_type AND l.osm_id = d.osm_id
           )
           AND (d.day_ts - h.vf) < $2",
    )
    .bind(max_vt)
    .bind(min_dur)
    .execute(&mut **tx)
    .await
    .context("deleting short-lived missing power_polygon_history rows")?
    .rows_affected();

    touched += sqlx::query(
        "UPDATE power_polygon_history h
         SET vt = d.day_ts
         FROM tmp_dirty_batch d
         WHERE d.table_kind = 'G'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND NOT EXISTS (
               SELECT 1 FROM power_polygon l
               WHERE l.osm_type = d.osm_type AND l.osm_id = d.osm_id
           )
           AND (d.day_ts - h.vf) >= $2",
    )
    .bind(max_vt)
    .bind(min_dur)
    .execute(&mut **tx)
    .await
    .context("closing deleted power_polygon_history rows")?
    .rows_affected();

    let inplace_sql = format!(
        "UPDATE power_polygon_history h
         SET kind = l.kind,
             substation = l.substation,
             fuel = l.fuel,
             construction = l.construction,
             disused = l.disused,
             geom = l.geom
         FROM tmp_dirty_batch d
         JOIN power_polygon l ON l.osm_type = d.osm_type AND l.osm_id = d.osm_id
         WHERE d.table_kind = 'G'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND {POLYGON_ANY_COL_CHANGED_EXPR}
           AND (NOT {POLYGON_VISUAL_CHANGED_EXPR} OR (d.day_ts - h.vf) < $2)"
    );
    touched += sqlx::query(sqlx::AssertSqlSafe(inplace_sql))
        .bind(max_vt)
        .bind(min_dur)
        .execute(&mut **tx)
        .await
        .context("updating power_polygon_history rows in-place")?
        .rows_affected();

    let split_close_sql = format!(
        "UPDATE power_polygon_history h
         SET vt = d.day_ts
         FROM tmp_dirty_batch d
         JOIN power_polygon l ON l.osm_type = d.osm_type AND l.osm_id = d.osm_id
         WHERE d.table_kind = 'G'
           AND h.osm_type = d.osm_type
           AND h.osm_id = d.osm_id
           AND h.vt = $1
           AND {POLYGON_VISUAL_CHANGED_EXPR}
           AND (d.day_ts - h.vf) >= $2"
    );
    touched += sqlx::query(sqlx::AssertSqlSafe(split_close_sql))
        .bind(max_vt)
        .bind(min_dur)
        .execute(&mut **tx)
        .await
        .context("closing visually changed power_polygon_history intervals")?
        .rows_affected();

    touched += sqlx::query(
        "INSERT INTO power_polygon_history (
             osm_type, osm_id, kind, substation, fuel, construction, disused, vf, vt, geom
         )
         SELECT
             l.osm_type, l.osm_id, l.kind, l.substation, l.fuel, l.construction, l.disused,
             d.day_ts, $1, l.geom
         FROM tmp_dirty_batch d
         JOIN power_polygon l ON l.osm_type = d.osm_type AND l.osm_id = d.osm_id
         WHERE d.table_kind = 'G'
           AND NOT EXISTS (
               SELECT 1 FROM power_polygon_history h
               WHERE h.osm_type = d.osm_type AND h.osm_id = d.osm_id AND h.vt = $1
           )",
    )
    .bind(max_vt)
    .execute(&mut **tx)
    .await
    .context("inserting new open power_polygon_history rows")?
    .rows_affected();

    Ok(touched)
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
            let (n, lz) = sync_lines_batch(&mut tx).await?;
            summary.lines_updated += n;
            summary.lowzoom_dirty |= lz;
        }
        if counts.1 > 0 {
            let (n, plz) = sync_points_batch(&mut tx).await?;
            summary.points_updated += n;
            summary.point_lowzoom_dirty |= plz;
        }
        if counts.2 > 0 {
            summary.polygons_updated += sync_polygons_batch(&mut tx).await?;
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

    let mut results = Vec::with_capacity(targets.len());
    for &(table, index) in targets {
        let exists: bool = sqlx::query_scalar(
            "SELECT to_regclass($1) IS NOT NULL AND to_regclass($2) IS NOT NULL",
        )
        .bind(format!("public.{table}"))
        .bind(format!("public.{index}"))
        .fetch_one(&mut *conn)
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
        let cluster_sql = format!("CLUSTER {table} USING {index}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(cluster_sql))
            .execute(&mut *conn)
            .await
            .with_context(|| format!("clustering {table} using {index}"))?;

        let analyze_sql = format!("ANALYZE {table}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(analyze_sql))
            .execute(&mut *conn)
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

/// One-time reconciliation diff between live `power_*` tables and open `power_*_history` rows.
/// Enqueues all diverged/added/deleted keys into `power_history_dirty` and drains them.
pub async fn reconcile_from_live(pool: &PgPool, batch_size: i64) -> Result<ReconcileSummary> {
    if !history_tables_exist(pool).await? {
        return Ok(ReconcileSummary::default());
    }
    ensure_sync_indexes(pool).await?;

    let max_vt = i64::from(MAX_VT_TS);
    let t0 = Instant::now();

    let lines_sql = format!(
        "INSERT INTO power_history_dirty (table_kind, osm_type, osm_id, dirty_at)
         SELECT DISTINCT 'L', 'W', COALESCE(l.osm_id, h.osm_id), now()
         FROM power_line l
         FULL OUTER JOIN (
             SELECT * FROM power_line_history WHERE vt = $1
         ) h ON h.osm_id = l.osm_id
         WHERE l.osm_id IS NULL
            OR h.osm_id IS NULL
            OR l.line_subtype IS DISTINCT FROM h.line_subtype
            OR l.location IS DISTINCT FROM h.location
            OR l.max_voltage IS DISTINCT FROM h.max_voltage
            OR l.name IS DISTINCT FROM h.name
            OR l.ref IS DISTINCT FROM h.ref
            OR l.operator IS DISTINCT FROM h.operator
            OR l.operator_wikidata IS DISTINCT FROM h.operator_wikidata
            OR l.start_date IS DISTINCT FROM h.start_date
            OR {LINE_VISUAL_CHANGED_EXPR}
         ON CONFLICT (table_kind, osm_type, osm_id)
         DO UPDATE SET dirty_at = EXCLUDED.dirty_at"
    );
    let lines_enqueued = sqlx::query(sqlx::AssertSqlSafe(lines_sql))
        .bind(max_vt)
        .execute(pool)
        .await
        .context("reconciling power_line vs power_line_history")?
        .rows_affected();

    let polygons_sql = format!(
        "INSERT INTO power_history_dirty (table_kind, osm_type, osm_id, dirty_at)
         SELECT DISTINCT 'G', COALESCE(l.osm_type, h.osm_type), COALESCE(l.osm_id, h.osm_id), now()
         FROM power_polygon l
         FULL OUTER JOIN (
             SELECT * FROM power_polygon_history WHERE vt = $1
         ) h ON h.osm_type = l.osm_type AND h.osm_id = l.osm_id
         WHERE l.osm_id IS NULL
            OR h.osm_id IS NULL
            OR {POLYGON_VISUAL_CHANGED_EXPR}
         ON CONFLICT (table_kind, osm_type, osm_id)
         DO UPDATE SET dirty_at = EXCLUDED.dirty_at"
    );
    let polygons_enqueued = sqlx::query(sqlx::AssertSqlSafe(polygons_sql))
        .bind(max_vt)
        .execute(pool)
        .await
        .context("reconciling power_polygon vs power_polygon_history")?
        .rows_affected();

    let points_sql = format!(
        "INSERT INTO power_history_dirty (table_kind, osm_type, osm_id, dirty_at)
         SELECT DISTINCT 'P', COALESCE(l.osm_type, h.osm_type), COALESCE(l.osm_id, h.osm_id), now()
         FROM power_point l
         FULL OUTER JOIN (
             SELECT * FROM power_point_history WHERE vt = $1
         ) h ON h.osm_type = l.osm_type AND h.osm_id = l.osm_id
         WHERE l.osm_id IS NULL
            OR h.osm_id IS NULL
            OR l.substation IS DISTINCT FROM h.substation
            OR l.location IS DISTINCT FROM h.location
            OR l.max_voltage IS DISTINCT FROM h.max_voltage
            OR l.is_dc IS DISTINCT FROM h.is_dc
            OR l.fuel IS DISTINCT FROM h.fuel
            OR l.capacity IS DISTINCT FROM h.capacity
            OR l.name IS DISTINCT FROM h.name
            OR l.ref IS DISTINCT FROM h.ref
            OR l.operator IS DISTINCT FROM h.operator
            OR l.operator_wikidata IS DISTINCT FROM h.operator_wikidata
            OR l.start_date IS DISTINCT FROM h.start_date
            OR {POINT_VISUAL_CHANGED_EXPR}
         ON CONFLICT (table_kind, osm_type, osm_id)
         DO UPDATE SET dirty_at = EXCLUDED.dirty_at"
    );
    let points_enqueued = sqlx::query(sqlx::AssertSqlSafe(points_sql))
        .bind(max_vt)
        .execute(pool)
        .await
        .context("reconciling power_point vs power_point_history")?
        .rows_affected();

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
