use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sqlx::{PgPool, Row};

use crate::worker::grids::CORE_MIN_VOLTAGE;

/// Default quiet debounce window (seconds) after the last high-signal dirty
/// event before triggering an accelerated grid solve.
pub const DEFAULT_FAST_DEBOUNCE_SECS: u64 = 120;

/// Default maximum wait (seconds) from the oldest pending high-signal dirty
/// event before triggering an accelerated grid solve even during continuous editing.
pub const DEFAULT_FAST_MAX_WAIT_SECS: u64 = 600;

/// Default minimum cooldown (seconds) between accelerated grid solves.
pub const DEFAULT_FAST_COOLDOWN_SECS: u64 = 900;

/// Polling interval (seconds) for checking debounce/cooldown readiness in the
/// worker loop (lightweight aggregate query on `power_grid_dirty`).
pub const FAST_CHECK_INTERVAL_SECS: u64 = 30;

/// Endpoint proximity radius (EPSG:3857 meters) used to match transmission line
/// terminals against substation polygons — matches `solve_grids` in `grids.rs`.
const SUB_ENDPOINT_RADIUS_METERS: f64 = 15.0;

/// Fallback endpoint proximity radius (EPSG:3857 meters) used when a dirty
/// `power_line` has no `planet_osm_ways` row (e.g. after `DELETE` or on
/// non-slim databases).
const LINE_ENDPOINT_FALLBACK_METERS: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridFastConfig {
    pub debounce: Duration,
    pub max_wait: Duration,
    pub cooldown: Duration,
}

impl Default for GridFastConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_secs(DEFAULT_FAST_DEBOUNCE_SECS),
            max_wait: Duration::from_secs(DEFAULT_FAST_MAX_WAIT_SECS),
            cooldown: Duration::from_secs(DEFAULT_FAST_COOLDOWN_SECS),
        }
    }
}

impl GridFastConfig {
    pub fn is_enabled(&self) -> bool {
        !self.cooldown.is_zero()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DirtyOutboxSummary {
    /// Unclassified rows inspected during this classification pass.
    pub evaluated: u64,
    /// Unclassified rows promoted to `high_signal = true` by Rule 1.
    pub promoted: u64,
    /// Non-high-signal rows pruned during this pass.
    pub pruned: u64,
    /// Total pending `high_signal = true` rows currently in `power_grid_dirty`.
    pub pending_high_signal: u64,
    /// Pending `high_signal = true` rows flagged as barrier/split primitives (Rule 2).
    pub pending_barriers: u64,
    /// Age (seconds) of the oldest pending high-signal row (`now() - min(dirty_at)`).
    pub oldest_high_signal_age_secs: Option<u64>,
    /// Age (seconds) of the newest pending high-signal row (`now() - max(dirty_at)`).
    pub newest_high_signal_age_secs: Option<u64>,
}

/// Stateful cooldown tracker for accelerated grid runs.
///
/// Pending dirty timestamps live in PostgreSQL (`power_grid_dirty.dirty_at`) so
/// debounce and max-wait windows survive worker restarts without clock skew.
#[derive(Debug, Default)]
pub struct GridFastScheduler {
    last_run_at: Option<Instant>,
}

impl GridFastScheduler {
    pub fn new() -> Self {
        Self { last_run_at: None }
    }

    pub fn record_run(&mut self, now: Instant) {
        self.last_run_at = Some(now);
    }

    /// Returns `true` when accelerated triggering is enabled, at least one
    /// high-signal dirty event is pending, the post-run cooldown has elapsed,
    /// and either the quiet debounce window or the max-wait cap has been met.
    pub fn should_trigger(
        &self,
        cfg: GridFastConfig,
        summary: &DirtyOutboxSummary,
        now: Instant,
    ) -> bool {
        if !cfg.is_enabled() || summary.pending_high_signal == 0 {
            return false;
        }
        if let Some(last) = self.last_run_at
            && now.duration_since(last) < cfg.cooldown
        {
            return false;
        }
        let oldest = Duration::from_secs(summary.oldest_high_signal_age_secs.unwrap_or(0));
        let newest = Duration::from_secs(summary.newest_high_signal_age_secs.unwrap_or(0));
        newest >= cfg.debounce || oldest >= cfg.max_wait
    }
}

async fn outbox_table_exists(pool: &PgPool) -> Result<bool> {
    sqlx::query_scalar("SELECT to_regclass('public.power_grid_dirty') IS NOT NULL")
        .fetch_one(pool)
        .await
        .context("checking power_grid_dirty existence")
}

async fn fetch_outbox_counts(pool: &PgPool) -> Result<(u64, u64, u64, Option<u64>, Option<u64>)> {
    let row = sqlx::query(
        "SELECT
             count(*) FILTER (WHERE NOT high_signal)::bigint AS unclassified,
             count(*) FILTER (WHERE high_signal)::bigint AS pending_high_signal,
             count(*) FILTER (WHERE high_signal AND is_barrier)::bigint AS pending_barriers,
             GREATEST(
                 0,
                 EXTRACT(EPOCH FROM (now() - min(dirty_at) FILTER (WHERE high_signal)))::bigint
             ) AS oldest_age_secs,
             GREATEST(
                 0,
                 EXTRACT(EPOCH FROM (now() - max(dirty_at) FILTER (WHERE high_signal)))::bigint
             ) AS newest_age_secs
         FROM power_grid_dirty",
    )
    .fetch_one(pool)
    .await
    .context("reading power_grid_dirty summary")?;

    let unclassified: i64 = row.get("unclassified");
    let pending_high_signal: i64 = row.get("pending_high_signal");
    let pending_barriers: i64 = row.get("pending_barriers");
    let oldest_age_secs: Option<i64> = row.get("oldest_age_secs");
    let newest_age_secs: Option<i64> = row.get("newest_age_secs");

    Ok((
        unclassified.max(0) as u64,
        pending_high_signal.max(0) as u64,
        pending_barriers.max(0) as u64,
        oldest_age_secs.map(|v| v.max(0) as u64),
        newest_age_secs.map(|v| v.max(0) as u64),
    ))
}

/// Returns the number of currently pending high-signal rows in `power_grid_dirty`.
pub async fn pending_high_signal_count(pool: &PgPool) -> Result<u64> {
    if !outbox_table_exists(pool).await? {
        return Ok(0);
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM power_grid_dirty WHERE high_signal")
            .fetch_one(pool)
            .await
            .context("counting high-signal rows in power_grid_dirty")?;
    Ok(count.max(0) as u64)
}

async fn has_slim_ways_table(pool: &PgPool) -> Result<bool> {
    sqlx::query_scalar("SELECT to_regclass('public.planet_osm_ways') IS NOT NULL")
        .fetch_one(pool)
        .await
        .context("checking planet_osm_ways existence")
}

/// Classify pending `NOT high_signal` rows in `power_grid_dirty` using stateless
/// Rule 1 (topological multi-grid touch or labeled-grid + unlabeled >=40 kV line
/// touch), promote qualifying rows to `high_signal = true`, prune non-high-signal
/// rows, and return current pending outbox counts and ages.
///
/// Topological adjacency mirrors `solve_grids`:
/// - Dirty lines (`'L'`) match lines sharing an OSM node via `planet_osm_ways`
///   (rejecting mid-span aerial crossings) plus substations/lines within 15 m of
///   their start/end points, with a 5 m endpoint fallback for deleted/non-slim ways.
/// - Dirty substation polygons (`'G'`) match only lines whose start/end points
///   terminate within 15 m of the polygon (ignoring overhead flyovers).
/// - Dirty circuits (`'C'`) inspect the union of old and live `way_ids`.
///
/// Rule 2 (barrier/split primitives: `normally_open`, `jumper=no`, `converter`,
/// `transmission_system=switchable`, `line_management=cross`) rows are marked
/// `is_barrier = true, high_signal = true` directly by SQL triggers.
pub async fn classify_dirty_outbox(pool: &PgPool) -> Result<DirtyOutboxSummary> {
    if !outbox_table_exists(pool).await? {
        return Ok(DirtyOutboxSummary::default());
    }

    let (unclassified, pending_high_signal, pending_barriers, oldest_age, newest_age) =
        fetch_outbox_counts(pool).await?;

    if unclassified == 0 {
        return Ok(DirtyOutboxSummary {
            evaluated: 0,
            promoted: 0,
            pruned: 0,
            pending_high_signal,
            pending_barriers,
            oldest_high_signal_age_secs: oldest_age,
            newest_high_signal_age_secs: newest_age,
        });
    }

    let has_slim_ways = has_slim_ways_table(pool).await?;

    macro_rules! classify_sql {
        ($line_neighbors:literal) => {
            concat!(
                "WITH unclassified AS (
                     SELECT table_kind, osm_type, osm_id, geom, way_ids, dirty_at
                     FROM power_grid_dirty
                     WHERE NOT high_signal
                 ),
                 line_geoms AS (
                     SELECT
                         u.table_kind,
                         u.osm_type,
                         u.osm_id,
                         (ST_Dump(COALESCE(u.geom, cur_l.geom))).geom AS line_geom
                     FROM unclassified u
                     LEFT JOIN power_line cur_l ON cur_l.osm_id = u.osm_id
                     WHERE u.table_kind = 'L'
                 ),
                 line_endpoints AS (
                     SELECT table_kind, osm_type, osm_id, ST_StartPoint(line_geom) AS pt
                     FROM line_geoms
                     WHERE GeometryType(line_geom) = 'LINESTRING'
                     UNION ALL
                     SELECT table_kind, osm_type, osm_id, ST_EndPoint(line_geom) AS pt
                     FROM line_geoms
                     WHERE GeometryType(line_geom) = 'LINESTRING'
                 ),
                 line_endpoint_subs AS (
                     SELECT DISTINCT
                         e.table_kind,
                         e.osm_type,
                         e.osm_id,
                         p.osm_type AS sub_type,
                         p.osm_id   AS sub_id,
                         p.geom     AS sub_geom
                     FROM line_endpoints e
                     JOIN power_polygon p
                       ON p.kind = 'substation'
                      AND NOT p.disused
                      AND NOT p.construction
                      AND ST_DWithin(p.geom, e.pt, $2)
                 ),
                 touched AS (
                     -- Self membership (covers deleted/moved lines, unlabeled self, and dual-grid substations)
                     SELECT
                         table_kind,
                         osm_type,
                         osm_id,
                         osm_type::char(1)    AS ref_type,
                         osm_id               AS ref_id,
                         (table_kind = 'L')   AS is_line
                     FROM unclassified
                     WHERE table_kind IN ('L', 'G')
                     UNION
                     ",
                $line_neighbors,
                "
                     UNION
                     -- Endpoint substations of dirty lines (own membership + lines terminating there)
                     SELECT
                         s.table_kind,
                         s.osm_type,
                         s.osm_id,
                         s.sub_type::char(1),
                         s.sub_id,
                         false
                     FROM line_endpoint_subs s
                     UNION
                     SELECT
                         s.table_kind,
                         s.osm_type,
                         s.osm_id,
                         'W'::char(1),
                         l.osm_id,
                         true
                     FROM line_endpoint_subs s
                     JOIN power_line l
                       ON l.kind IN ('line', 'cable')
                      AND (l.max_voltage >= $1 OR l.is_dc)
                      AND NOT l.disused
                      AND NOT l.construction
                      AND ST_DWithin(l.geom, s.sub_geom, $2)
                      AND (
                          ST_DWithin(ST_StartPoint(l.geom), s.sub_geom, $2)
                          OR ST_DWithin(ST_EndPoint(l.geom), s.sub_geom, $2)
                      )
                     UNION
                     -- Active >=40 kV / DC lines terminating within 15 m of a dirty substation polygon
                     SELECT
                         u.table_kind,
                         u.osm_type,
                         u.osm_id,
                         'W'::char(1),
                         l.osm_id,
                         true
                     FROM unclassified u
                     LEFT JOIN power_polygon cur_p
                       ON u.table_kind = 'G' AND cur_p.osm_type = u.osm_type AND cur_p.osm_id = u.osm_id
                     CROSS JOIN LATERAL ST_Dump(COALESCE(u.geom, cur_p.geom)) AS d
                     JOIN power_line l
                       ON u.table_kind = 'G'
                      AND l.kind IN ('line', 'cable')
                      AND (l.max_voltage >= $1 OR l.is_dc)
                      AND NOT l.disused
                      AND NOT l.construction
                      AND ST_DWithin(l.geom, d.geom, $2)
                      AND (
                          ST_DWithin(ST_StartPoint(l.geom), d.geom, $2)
                          OR ST_DWithin(ST_EndPoint(l.geom), d.geom, $2)
                      )
                     UNION
                     -- Circuit member ways (old + live)
                     SELECT
                         u.table_kind,
                         u.osm_type,
                         u.osm_id,
                         'W'::char(1),
                         wid,
                         true
                     FROM unclassified u
                     LEFT JOIN power_circuit c ON c.osm_id = u.osm_id
                     CROSS JOIN LATERAL unnest(
                         COALESCE(u.way_ids, ARRAY[]::bigint[]) || COALESCE(c.way_ids, ARRAY[]::bigint[])
                     ) AS wid
                     WHERE u.table_kind = 'C'
                 ),
                 evaluated AS (
                     SELECT
                         u.table_kind,
                         u.osm_type,
                         u.osm_id,
                         u.dirty_at,
                         (
                             count(DISTINCT g.gid) >= 2
                             OR (
                                 count(DISTINCT g.gid) >= 1
                                 AND COALESCE(
                                     bool_or(
                                         g.gid IS NULL
                                         AND l.osm_id IS NOT NULL
                                         AND NOT l.normally_open
                                         AND l.max_voltage >= $1
                                         AND lower(trim(COALESCE(l.frequency, ''))) NOT IN ('0', '16.7', '16.67', '25', '50;60', '60;50')
                                         AND (NOT l.is_dc OR (u.table_kind = 'L' AND l.osm_id = u.osm_id))
                                     ),
                                     false
                                 )
                             )
                         ) AS is_high_signal
                     FROM unclassified u
                     LEFT JOIN touched t
                       ON t.table_kind = u.table_kind
                      AND t.osm_type = u.osm_type
                      AND t.osm_id = u.osm_id
                     LEFT JOIN power_line l
                       ON t.is_line
                      AND l.osm_id = t.ref_id
                      AND l.kind IN ('line', 'cable')
                      AND NOT l.disused
                      AND NOT l.construction
                     LEFT JOIN LATERAL (
                         SELECT unnest(COALESCE(m.grid_ids, ARRAY[m.grid_id])) AS gid
                         FROM power_grid_membership m
                         WHERE m.osm_type = t.ref_type AND m.osm_id = t.ref_id
                         UNION
                         SELECT unnest(COALESCE(sp.grid_ids, ARRAY[sp.grid_id])) AS gid
                         FROM power_grid_line_split sp
                         WHERE t.ref_type = 'W' AND sp.osm_id = t.ref_id AND sp.grid_id IS NOT NULL
                     ) g ON true
                     GROUP BY u.table_kind, u.osm_type, u.osm_id, u.dirty_at
                 ),
                 promoted AS (
                     UPDATE power_grid_dirty d
                     SET high_signal = true
                     FROM evaluated e
                     WHERE e.is_high_signal
                       AND d.table_kind = e.table_kind
                       AND d.osm_type = e.osm_type
                       AND d.osm_id = e.osm_id
                     RETURNING 1
                 ),
                 pruned AS (
                     DELETE FROM power_grid_dirty d
                     USING evaluated e
                     WHERE NOT e.is_high_signal
                       AND d.table_kind = e.table_kind
                       AND d.osm_type = e.osm_type
                       AND d.osm_id = e.osm_id
                       AND NOT d.high_signal
                       AND d.dirty_at = e.dirty_at
                     RETURNING 1
                 )
                 SELECT
                     (SELECT count(*)::bigint FROM evaluated) AS evaluated,
                     (SELECT count(*)::bigint FROM promoted)  AS promoted,
                     (SELECT count(*)::bigint FROM pruned)    AS pruned"
            )
        };
    }

    let sql: &'static str = if has_slim_ways {
        classify_sql!(
            "-- Shared OSM node neighbors for live lines in planet_osm_ways (rejects mid-air crossings)
             SELECT lg.table_kind, lg.osm_type, lg.osm_id, 'W'::char(1), l.osm_id, true
             FROM line_geoms lg
             JOIN planet_osm_ways w1 ON w1.id = lg.osm_id
             JOIN power_line l
               ON l.kind IN ('line', 'cable')
              AND (l.max_voltage >= $1 OR l.is_dc)
              AND NOT l.disused
              AND NOT l.construction
              AND ST_Intersects(l.geom, lg.line_geom)
             JOIN planet_osm_ways w2 ON w2.id = l.osm_id AND w2.nodes && w1.nodes
             UNION
             -- Endpoint fallback for deleted lines (absent from planet_osm_ways)
             SELECT e.table_kind, e.osm_type, e.osm_id, 'W'::char(1), l.osm_id, true
             FROM line_endpoints e
             JOIN power_line l
               ON NOT EXISTS (SELECT 1 FROM planet_osm_ways w1 WHERE w1.id = e.osm_id)
              AND l.kind IN ('line', 'cable')
              AND (l.max_voltage >= $1 OR l.is_dc)
              AND NOT l.disused
              AND NOT l.construction
              AND ST_DWithin(l.geom, e.pt, $3)"
        )
    } else {
        classify_sql!(
            "-- Endpoint fallback on non-slim databases without planet_osm_ways
             SELECT e.table_kind, e.osm_type, e.osm_id, 'W'::char(1), l.osm_id, true
             FROM line_endpoints e
             JOIN power_line l
               ON l.kind IN ('line', 'cable')
              AND (l.max_voltage >= $1 OR l.is_dc)
              AND NOT l.disused
              AND NOT l.construction
              AND ST_DWithin(l.geom, e.pt, $3)"
        )
    };

    let row = sqlx::query(sql)
        .bind(CORE_MIN_VOLTAGE)
        .bind(SUB_ENDPOINT_RADIUS_METERS)
        .bind(LINE_ENDPOINT_FALLBACK_METERS)
        .fetch_one(pool)
        .await
        .context("classifying power_grid_dirty outbox")?;

    let evaluated: i64 = row.get("evaluated");
    let promoted: i64 = row.get("promoted");
    let pruned: i64 = row.get("pruned");

    let (_, pending_high_signal, pending_barriers, oldest_age, newest_age) =
        fetch_outbox_counts(pool).await?;

    Ok(DirtyOutboxSummary {
        evaluated: evaluated.max(0) as u64,
        promoted: promoted.max(0) as u64,
        pruned: pruned.max(0) as u64,
        pending_high_signal,
        pending_barriers,
        oldest_high_signal_age_secs: oldest_age,
        newest_high_signal_age_secs: newest_age,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary_with_ages(pending: u64, oldest_secs: u64, newest_secs: u64) -> DirtyOutboxSummary {
        DirtyOutboxSummary {
            pending_high_signal: pending,
            oldest_high_signal_age_secs: (pending > 0).then_some(oldest_secs),
            newest_high_signal_age_secs: (pending > 0).then_some(newest_secs),
            ..Default::default()
        }
    }

    #[test]
    fn debounce_waits_for_quiet_period() {
        let cfg = GridFastConfig::default();
        let sched = GridFastScheduler::new();
        let now = Instant::now();

        assert!(!sched.should_trigger(cfg, &DirtyOutboxSummary::default(), now));
        assert!(!sched.should_trigger(cfg, &summary_with_ages(1, 30, 30), now));
        assert!(!sched.should_trigger(cfg, &summary_with_ages(3, 250, 119), now));
        assert!(sched.should_trigger(cfg, &summary_with_ages(3, 250, 120), now));
    }

    #[test]
    fn max_wait_triggers_even_during_continuous_edits() {
        let cfg = GridFastConfig::default();
        let sched = GridFastScheduler::new();
        let now = Instant::now();

        // Edits arriving every 30s keep newest < debounce (120s), but oldest hits max_wait (600s).
        assert!(!sched.should_trigger(cfg, &summary_with_ages(5, 599, 10), now));
        assert!(sched.should_trigger(cfg, &summary_with_ages(5, 600, 10), now));
    }

    #[test]
    fn cooldown_gates_subsequent_runs() {
        let cfg = GridFastConfig {
            debounce: Duration::from_secs(120),
            max_wait: Duration::from_secs(600),
            cooldown: Duration::from_secs(900),
        };
        let mut sched = GridFastScheduler::new();
        let t0 = Instant::now();
        sched.record_run(t0);

        let ready = summary_with_ages(1, 700, 200);
        assert!(!sched.should_trigger(cfg, &ready, t0 + Duration::from_secs(899)));
        assert!(sched.should_trigger(cfg, &ready, t0 + Duration::from_secs(900)));
    }

    #[test]
    fn zero_cooldown_disables_accelerated_trigger() {
        let cfg = GridFastConfig {
            debounce: Duration::from_secs(120),
            max_wait: Duration::from_secs(600),
            cooldown: Duration::ZERO,
        };
        assert!(!cfg.is_enabled());
        let sched = GridFastScheduler::new();
        let ready = summary_with_ages(10, 1000, 500);
        assert!(!sched.should_trigger(cfg, &ready, Instant::now()));
    }
}
