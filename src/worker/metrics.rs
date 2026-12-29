use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use tokio::net::TcpListener;
use tracing::info;

#[derive(Default)]
pub struct Metrics {
    pub ready: AtomicBool,
    pub replication_runs_total: AtomicU64,
    pub replication_errors_total: AtomicU64,
    pub last_diff_duration_ms: AtomicU64,
    pub replication_lag_seconds: AtomicI64,
    pub lowzoom_refresh_total: AtomicU64,
    pub lowzoom_refresh_duration_ms: AtomicU64,
    pub grid_refresh_total: AtomicU64,
    pub grid_accelerated_refresh_total: AtomicU64,
    pub grid_refresh_duration_ms: AtomicU64,
    pub grid_seed_collisions: AtomicU64,
    pub grid_dirty_count: AtomicU64,
    pub circuit_delta_runs_total: AtomicU64,
    pub circuit_delta_duration_ms: AtomicU64,
    pub grid_fast_stage2_runs_total: AtomicU64,
    pub grid_fast_stage2_duration_ms: AtomicU64,
    pub history_sync_runs_total: AtomicU64,
    pub history_sync_errors_total: AtomicU64,
    pub history_sync_rows_total: AtomicU64,
    pub history_dirty_count: AtomicU64,
    pub history_lowzoom_refresh_total: AtomicU64,
    pub history_lowzoom_refresh_duration_ms: AtomicU64,
}

impl Metrics {
    pub fn render_prometheus(&self) -> String {
        let ready = u8::from(self.ready.load(Ordering::Relaxed));
        let repl_runs = self.replication_runs_total.load(Ordering::Relaxed);
        let repl_errors = self.replication_errors_total.load(Ordering::Relaxed);
        let diff_secs = self.last_diff_duration_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        let lag_secs = self.replication_lag_seconds.load(Ordering::Relaxed);
        let lowzoom_runs = self.lowzoom_refresh_total.load(Ordering::Relaxed);
        let lowzoom_secs = self.lowzoom_refresh_duration_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        let grid_runs = self.grid_refresh_total.load(Ordering::Relaxed);
        let grid_accelerated_runs = self.grid_accelerated_refresh_total.load(Ordering::Relaxed);
        let grid_secs = self.grid_refresh_duration_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        let grid_collisions = self.grid_seed_collisions.load(Ordering::Relaxed);
        let grid_dirty = self.grid_dirty_count.load(Ordering::Relaxed);
        let circuit_delta_runs = self.circuit_delta_runs_total.load(Ordering::Relaxed);
        let circuit_delta_secs =
            self.circuit_delta_duration_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        let fast_stage2_runs = self.grid_fast_stage2_runs_total.load(Ordering::Relaxed);
        let fast_stage2_secs =
            self.grid_fast_stage2_duration_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        let history_sync_runs = self.history_sync_runs_total.load(Ordering::Relaxed);
        let history_sync_errors = self.history_sync_errors_total.load(Ordering::Relaxed);
        let history_sync_rows = self.history_sync_rows_total.load(Ordering::Relaxed);
        let history_dirty = self.history_dirty_count.load(Ordering::Relaxed);
        let history_lowzoom_runs = self.history_lowzoom_refresh_total.load(Ordering::Relaxed);
        let history_lowzoom_secs = self
            .history_lowzoom_refresh_duration_ms
            .load(Ordering::Relaxed) as f64
            / 1000.0;

        format!(
            concat!(
                "# HELP powermap_worker_ready Whether initial bootstrap and schema setup are complete (1 = ready).\n",
                "# TYPE powermap_worker_ready gauge\n",
                "powermap_worker_ready {ready}\n",
                "# HELP powermap_replication_runs_total Total minutely replication cycles attempted.\n",
                "# TYPE powermap_replication_runs_total counter\n",
                "powermap_replication_runs_total {repl_runs}\n",
                "# HELP powermap_replication_errors_total Total failed replication cycles.\n",
                "# TYPE powermap_replication_errors_total counter\n",
                "powermap_replication_errors_total {repl_errors}\n",
                "# HELP powermap_last_diff_duration_seconds Duration of the most recent replication cycle.\n",
                "# TYPE powermap_last_diff_duration_seconds gauge\n",
                "powermap_last_diff_duration_seconds {diff_secs:.3}\n",
                "# HELP powermap_replication_lag_seconds Seconds behind the OSM replication timestamp.\n",
                "# TYPE powermap_replication_lag_seconds gauge\n",
                "powermap_replication_lag_seconds {lag_secs}\n",
                "# HELP powermap_lowzoom_refresh_total Total low-zoom materialized view refreshes.\n",
                "# TYPE powermap_lowzoom_refresh_total counter\n",
                "powermap_lowzoom_refresh_total {lowzoom_runs}\n",
                "# HELP powermap_lowzoom_refresh_duration_seconds Duration of the most recent low-zoom refresh.\n",
                "# TYPE powermap_lowzoom_refresh_duration_seconds gauge\n",
                "powermap_lowzoom_refresh_duration_seconds {lowzoom_secs:.3}\n",
                "# HELP powermap_grid_refresh_total Total synchronous grid membership refreshes.\n",
                "# TYPE powermap_grid_refresh_total counter\n",
                "powermap_grid_refresh_total {grid_runs}\n",
                "# HELP powermap_grid_accelerated_refresh_total Synchronous grid refreshes triggered by high-signal dirty outbox events.\n",
                "# TYPE powermap_grid_accelerated_refresh_total counter\n",
                "powermap_grid_accelerated_refresh_total {grid_accelerated_runs}\n",
                "# HELP powermap_grid_refresh_duration_seconds Duration of the most recent synchronous grid pass.\n",
                "# TYPE powermap_grid_refresh_duration_seconds gauge\n",
                "powermap_grid_refresh_duration_seconds {grid_secs:.3}\n",
                "# HELP powermap_grid_seed_collisions Number of curated grid seed collisions detected in the latest pass.\n",
                "# TYPE powermap_grid_seed_collisions gauge\n",
                "powermap_grid_seed_collisions {grid_collisions}\n",
                "# HELP powermap_grid_dirty_count Pending high-signal dirty features in power_grid_dirty.\n",
                "# TYPE powermap_grid_dirty_count gauge\n",
                "powermap_grid_dirty_count {grid_dirty}\n",
                "# HELP powermap_circuit_delta_runs_total Total real-time Stage 1 circuit delta passes completed.\n",
                "# TYPE powermap_circuit_delta_runs_total counter\n",
                "powermap_circuit_delta_runs_total {circuit_delta_runs}\n",
                "# HELP powermap_circuit_delta_duration_seconds Duration of the most recent Stage 1 circuit delta pass.\n",
                "# TYPE powermap_circuit_delta_duration_seconds gauge\n",
                "powermap_circuit_delta_duration_seconds {circuit_delta_secs:.3}\n",
                "# HELP powermap_grid_fast_stage2_runs_total Total fast non-spatial Stage 2 circuit-graph solves completed.\n",
                "# TYPE powermap_grid_fast_stage2_runs_total counter\n",
                "powermap_grid_fast_stage2_runs_total {fast_stage2_runs}\n",
                "# HELP powermap_grid_fast_stage2_duration_seconds Duration of the most recent fast Stage 2 circuit-graph solve.\n",
                "# TYPE powermap_grid_fast_stage2_duration_seconds gauge\n",
                "powermap_grid_fast_stage2_duration_seconds {fast_stage2_secs:.3}\n",
                "# HELP powermap_history_sync_runs_total Total continuous history outbox sync passes completed.\n",
                "# TYPE powermap_history_sync_runs_total counter\n",
                "powermap_history_sync_runs_total {history_sync_runs}\n",
                "# HELP powermap_history_sync_errors_total Total failed continuous history sync passes.\n",
                "# TYPE powermap_history_sync_errors_total counter\n",
                "powermap_history_sync_errors_total {history_sync_errors}\n",
                "# HELP powermap_history_sync_rows_total Total historical archive rows mutated by continuous sync.\n",
                "# TYPE powermap_history_sync_rows_total counter\n",
                "powermap_history_sync_rows_total {history_sync_rows}\n",
                "# HELP powermap_history_dirty_count Pending dirty feature keys in power_history_dirty.\n",
                "# TYPE powermap_history_dirty_count gauge\n",
                "powermap_history_dirty_count {history_dirty}\n",
                "# HELP powermap_history_lowzoom_refresh_total Total power_line_history_lowzoom refreshes.\n",
                "# TYPE powermap_history_lowzoom_refresh_total counter\n",
                "powermap_history_lowzoom_refresh_total {history_lowzoom_runs}\n",
                "# HELP powermap_history_lowzoom_refresh_duration_seconds Duration of the most recent power_line_history_lowzoom refresh.\n",
                "# TYPE powermap_history_lowzoom_refresh_duration_seconds gauge\n",
                "powermap_history_lowzoom_refresh_duration_seconds {history_lowzoom_secs:.3}\n",
            ),
            ready = ready,
            repl_runs = repl_runs,
            repl_errors = repl_errors,
            diff_secs = diff_secs,
            lag_secs = lag_secs,
            lowzoom_runs = lowzoom_runs,
            lowzoom_secs = lowzoom_secs,
            grid_runs = grid_runs,
            grid_accelerated_runs = grid_accelerated_runs,
            grid_secs = grid_secs,
            grid_collisions = grid_collisions,
            grid_dirty = grid_dirty,
            circuit_delta_runs = circuit_delta_runs,
            circuit_delta_secs = circuit_delta_secs,
            fast_stage2_runs = fast_stage2_runs,
            fast_stage2_secs = fast_stage2_secs,
            history_sync_runs = history_sync_runs,
            history_sync_errors = history_sync_errors,
            history_sync_rows = history_sync_rows,
            history_dirty = history_dirty,
            history_lowzoom_runs = history_lowzoom_runs,
            history_lowzoom_secs = history_lowzoom_secs,
        )
    }
}

async fn healthz() -> &'static str {
    "ok\n"
}

async fn readyz(State(metrics): State<Arc<Metrics>>) -> (StatusCode, &'static str) {
    if metrics.ready.load(Ordering::Relaxed) {
        (StatusCode::OK, "ready\n")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "bootstrapping\n")
    }
}

async fn prometheus_metrics(State(metrics): State<Arc<Metrics>>) -> String {
    metrics.render_prometheus()
}

pub async fn serve(addr: SocketAddr, metrics: Arc<Metrics>) -> anyhow::Result<()> {
    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(prometheus_metrics))
        .with_state(metrics);

    let listener = TcpListener::bind(addr).await?;
    info!(%addr, "metrics and health server listening");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_prometheus_text() {
        let m = Metrics::default();
        m.ready.store(true, Ordering::Relaxed);
        m.replication_runs_total.store(42, Ordering::Relaxed);
        m.last_diff_duration_ms.store(1250, Ordering::Relaxed);
        m.replication_lag_seconds.store(65, Ordering::Relaxed);
        m.grid_accelerated_refresh_total.store(3, Ordering::Relaxed);
        m.grid_dirty_count.store(2, Ordering::Relaxed);
        m.circuit_delta_runs_total.store(11, Ordering::Relaxed);
        m.circuit_delta_duration_ms.store(450, Ordering::Relaxed);
        m.grid_fast_stage2_runs_total.store(5, Ordering::Relaxed);
        m.grid_fast_stage2_duration_ms.store(820, Ordering::Relaxed);
        m.history_sync_runs_total.store(7, Ordering::Relaxed);
        m.history_sync_errors_total.store(1, Ordering::Relaxed);
        m.history_sync_rows_total.store(123, Ordering::Relaxed);
        m.history_dirty_count.store(4, Ordering::Relaxed);
        m.history_lowzoom_refresh_total.store(2, Ordering::Relaxed);
        m.history_lowzoom_refresh_duration_ms
            .store(3500, Ordering::Relaxed);

        let body = m.render_prometheus();
        assert!(body.contains("powermap_worker_ready 1\n"));
        assert!(body.contains("powermap_replication_runs_total 42\n"));
        assert!(body.contains("powermap_last_diff_duration_seconds 1.250\n"));
        assert!(body.contains("powermap_replication_lag_seconds 65\n"));
        assert!(body.contains("powermap_grid_accelerated_refresh_total 3\n"));
        assert!(body.contains("powermap_grid_dirty_count 2\n"));
        assert!(body.contains("powermap_circuit_delta_runs_total 11\n"));
        assert!(body.contains("powermap_circuit_delta_duration_seconds 0.450\n"));
        assert!(body.contains("powermap_grid_fast_stage2_runs_total 5\n"));
        assert!(body.contains("powermap_grid_fast_stage2_duration_seconds 0.820\n"));
        assert!(body.contains("powermap_history_sync_runs_total 7\n"));
        assert!(body.contains("powermap_history_sync_errors_total 1\n"));
        assert!(body.contains("powermap_history_sync_rows_total 123\n"));
        assert!(body.contains("powermap_history_dirty_count 4\n"));
        assert!(body.contains("powermap_history_lowzoom_refresh_total 2\n"));
        assert!(body.contains("powermap_history_lowzoom_refresh_duration_seconds 3.500\n"));
    }
}
