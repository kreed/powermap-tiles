use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::{Context, Result};
use sqlx::{PgPool, Row};

use super::db::{self, ReplicationState};
use super::grid_outbox::{self, PendingOutboxCounts};
use crate::history::sync as history_sync;

const STATUS_TABLES: &[&str] = &[
    "power_line",
    "power_point",
    "power_polygon",
    "power_circuit",
    "power_solved_circuit",
    "power_solved_circuit_member",
    "power_solved_circuit_edge",
    "power_circuit_summary",
    "power_line_lowzoom",
    "power_grid_membership",
    "power_grid_line_split",
    "power_grid_seams",
    "power_line_history",
    "power_point_history",
    "power_polygon_history",
    "power_line_history_lowzoom",
    "power_point_history_lowzoom",
];

#[derive(Debug, Clone)]
pub struct GridStatus {
    pub grids: u64,
    pub total_ways: u64,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TableStatus {
    pub name: String,
    pub est_rows: Option<u64>,
    pub total_size: String,
}

#[derive(Debug, Clone)]
pub struct WorkerStatus {
    pub replication: Option<ReplicationState>,
    pub history_tables_present: bool,
    pub history_dirty: u64,
    pub grid_dirty: PendingOutboxCounts,
    pub grids: Option<GridStatus>,
    pub meta: Vec<(String, String)>,
    pub tables: Vec<TableStatus>,
}

pub async fn collect_status(pool: &PgPool) -> Result<WorkerStatus> {
    let replication = db::replication_state(pool).await?;
    let history_tables_present = history_sync::history_tables_exist(pool).await?;
    let history_dirty = history_sync::dirty_count(pool).await?;
    let grid_dirty = grid_outbox::pending_counts(pool).await?;

    let has_grid_stats: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_grid_stats') IS NOT NULL")
            .fetch_one(pool)
            .await
            .context("checking power_grid_stats existence")?;
    let grids = if has_grid_stats {
        let row = sqlx::query(
            "SELECT count(*)::bigint AS grids, \
                    COALESCE(sum(way_count), 0)::bigint AS total_ways, \
                    max(updated_at)::text AS updated_at \
             FROM power_grid_stats",
        )
        .fetch_one(pool)
        .await
        .context("reading power_grid_stats summary")?;
        Some(GridStatus {
            grids: row.get::<i64, _>("grids").max(0) as u64,
            total_ways: row.get::<i64, _>("total_ways").max(0) as u64,
            updated_at: row.get("updated_at"),
        })
    } else {
        None
    };

    let has_meta: bool =
        sqlx::query_scalar("SELECT to_regclass('public.powermap_meta') IS NOT NULL")
            .fetch_one(pool)
            .await
            .context("checking powermap_meta existence")?;
    let meta = if has_meta {
        sqlx::query("SELECT key, value FROM powermap_meta ORDER BY key")
            .fetch_all(pool)
            .await
            .context("reading powermap_meta")?
            .into_iter()
            .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
            .collect()
    } else {
        Vec::new()
    };

    let table_names: Vec<String> = STATUS_TABLES.iter().map(|s| (*s).to_owned()).collect();
    let rows = sqlx::query(
        "SELECT c.relname::text AS name, \
                c.reltuples::bigint AS est_rows, \
                pg_size_pretty(pg_total_relation_size(c.oid)) AS total_size \
         FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' \
           AND c.relname = ANY($1)",
    )
    .bind(&table_names)
    .fetch_all(pool)
    .await
    .context("reading table stats from pg_class")?;

    let mut by_name: HashMap<String, TableStatus> = rows
        .into_iter()
        .map(|r| {
            let name: String = r.get("name");
            let est_rows: i64 = r.get("est_rows");
            let total_size: String = r.get("total_size");
            (
                name.clone(),
                TableStatus {
                    name,
                    est_rows: (est_rows >= 0).then_some(est_rows as u64),
                    total_size,
                },
            )
        })
        .collect();

    let tables = STATUS_TABLES
        .iter()
        .filter_map(|name| by_name.remove(*name))
        .collect();

    Ok(WorkerStatus {
        replication,
        history_tables_present,
        history_dirty,
        grid_dirty,
        grids,
        meta,
        tables,
    })
}

pub fn format_duration(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    let rem = secs % 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m {rem}s")
    } else if mins > 0 {
        format!("{mins}m {rem}s")
    } else {
        format!("{rem}s")
    }
}

pub fn format_status(status: &WorkerStatus) -> String {
    let mut out = String::new();

    match &status.replication {
        Some(repl) => {
            let _ = writeln!(out, "Replication:");
            let _ = writeln!(out, "  server:    {}", repl.base_url);
            let _ = writeln!(out, "  timestamp: {}", repl.timestamp);
            let _ = writeln!(
                out,
                "  lag:       {} ({}s)",
                format_duration(repl.lag_seconds.max(0) as u64),
                repl.lag_seconds
            );
        }
        None => {
            let _ = writeln!(out, "Replication: not initialized");
        }
    }

    let _ = writeln!(out, "Outboxes:");
    let _ = writeln!(
        out,
        "  history_dirty: {} (history tables: {})",
        status.history_dirty,
        if status.history_tables_present {
            "present"
        } else {
            "absent"
        }
    );
    let _ = write!(
        out,
        "  grid_dirty:    {} high-signal ({} barriers), {} unclassified",
        status.grid_dirty.high_signal, status.grid_dirty.barriers, status.grid_dirty.unclassified
    );
    if let Some(oldest) = status.grid_dirty.oldest_high_signal_age_secs {
        let _ = write!(out, " [oldest: {}]", format_duration(oldest));
    }
    let _ = writeln!(out);

    match &status.grids {
        Some(g) => {
            let _ = writeln!(
                out,
                "Grids: {} grids, {} member ways (updated: {})",
                g.grids,
                g.total_ways,
                g.updated_at.as_deref().unwrap_or("never")
            );
        }
        None => {
            let _ = writeln!(out, "Grids: not initialized");
        }
    }

    if !status.meta.is_empty() {
        let _ = writeln!(out, "Metadata:");
        for (k, v) in &status.meta {
            let _ = writeln!(out, "  {k}: {v}");
        }
    }

    if !status.tables.is_empty() {
        let _ = writeln!(out, "Tables (estimated rows / total size):");
        for t in &status.tables {
            let rows = t
                .est_rows
                .map(|n| n.to_string())
                .unwrap_or_else(|| "n/a".to_owned());
            let _ = writeln!(out, "  {:<28} {:>12}  {}", t.name, rows, t.total_size);
        }
    }

    out
}

pub async fn print_status(pool: &PgPool) -> Result<()> {
    let status = collect_status(pool).await?;
    print!("{}", format_status(&status));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_readably() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(59), "59s");
        assert_eq!(format_duration(90), "1m 30s");
        assert_eq!(format_duration(3_661), "1h 1m 1s");
        assert_eq!(format_duration(90_060), "1d 1h 1m");
    }

    #[test]
    fn formats_worker_status_snapshot() {
        let status = WorkerStatus {
            replication: Some(ReplicationState {
                base_url: "https://planet.openstreetmap.org/replication/minute".to_owned(),
                timestamp: "2026-04-01T12:00:00Z".to_owned(),
                lag_seconds: 75,
            }),
            history_tables_present: true,
            history_dirty: 12,
            grid_dirty: PendingOutboxCounts {
                unclassified: 3,
                high_signal: 2,
                barriers: 1,
                oldest_high_signal_age_secs: Some(180),
                newest_high_signal_age_secs: Some(45),
            },
            grids: Some(GridStatus {
                grids: 42,
                total_ways: 123_456,
                updated_at: Some("2026-04-01 11:30:00+00".to_owned()),
            }),
            meta: vec![(
                "bootstrap_completed_at".to_owned(),
                "2026-01-01 00:00:00+00".to_owned(),
            )],
            tables: vec![
                TableStatus {
                    name: "power_line".to_owned(),
                    est_rows: Some(500_000),
                    total_size: "420 MB".to_owned(),
                },
                TableStatus {
                    name: "power_circuit".to_owned(),
                    est_rows: None,
                    total_size: "12 MB".to_owned(),
                },
            ],
        };

        let text = format_status(&status);
        assert!(text.contains("lag:       1m 15s (75s)"));
        assert!(text.contains("history_dirty: 12 (history tables: present)"));
        assert!(
            text.contains(
                "grid_dirty:    2 high-signal (1 barriers), 3 unclassified [oldest: 3m 0s]"
            )
        );
        assert!(text.contains("Grids: 42 grids, 123456 member ways"));
        assert!(text.contains("bootstrap_completed_at: 2026-01-01 00:00:00+00"));
        assert!(text.contains("power_line"));
        assert!(text.contains("500000"));
        assert!(text.contains("n/a"));
    }
}
