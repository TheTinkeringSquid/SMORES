//! SQLite telemetry history for trend charts. Numeric metrics are sampled
//! periodically into one table; the `/history` endpoint queries them back.
//!
//! Uses sqlx's runtime query API (not the compile-time `query!` macro) so the
//! crate builds with no database present.

use sqlx::{Row, SqlitePool};

#[derive(Clone, Debug)]
pub struct History {
    pool: SqlitePool,
}

/// One numeric sample to persist.
pub struct HistoryRow {
    pub ts: String,
    pub node_id: String,
    pub subsystem: String,
    pub metric: String,
    pub value: f64,
}

/// One point returned to the dashboard.
#[derive(serde::Serialize)]
pub struct HistoryPoint {
    pub ts: String,
    pub value: f64,
}

impl History {
    /// Open (creating if needed) the SQLite database and ensure the schema.
    pub async fn connect(path: &str) -> anyhow::Result<Self> {
        let url = format!("sqlite:{path}?mode=rwc");
        let pool = SqlitePool::connect(&url).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS telemetry_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                node_id TEXT NOT NULL,
                subsystem TEXT NOT NULL,
                metric TEXT NOT NULL,
                value REAL NOT NULL
            )",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_hist ON telemetry_history (subsystem, metric, ts)",
        )
        .execute(&pool)
        .await?;
        // Serves `query`, which reads the newest rows by insert id.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_hist_id ON telemetry_history (subsystem, metric, id)",
        )
        .execute(&pool)
        .await?;
        Ok(Self { pool })
    }

    /// Insert a batch of samples. Failures are logged, not propagated — losing a
    /// history sample must never disrupt live telemetry.
    pub async fn insert(&self, rows: &[HistoryRow]) {
        for r in rows {
            let res = sqlx::query(
                "INSERT INTO telemetry_history (ts, node_id, subsystem, metric, value)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(r.ts.as_str())
            .bind(r.node_id.as_str())
            .bind(r.subsystem.as_str())
            .bind(r.metric.as_str())
            .bind(r.value)
            .execute(&self.pool)
            .await;
            if let Err(e) = res {
                tracing::warn!("history insert failed: {e}");
            }
        }
    }

    /// The newest `limit` points for one subsystem+metric with `ts >= since`,
    /// oldest-first in sampling order.
    ///
    /// Ordered by insert id, not `ts`: `ts` is the hub's wall clock, which can
    /// jump backwards when a hub with no RTC finally syncs, while the
    /// AUTOINCREMENT id always grows in the order samples were taken.
    pub async fn query(
        &self,
        subsystem: &str,
        metric: &str,
        since: &str,
        limit: i64,
    ) -> Vec<HistoryPoint> {
        let res = sqlx::query(
            "SELECT ts, value FROM (
                 SELECT id, ts, value FROM telemetry_history
                 WHERE subsystem = ? AND metric = ? AND ts >= ?
                 ORDER BY id DESC LIMIT ?
             ) ORDER BY id ASC",
        )
        .bind(subsystem)
        .bind(metric)
        .bind(since)
        .bind(limit)
        .fetch_all(&self.pool)
        .await;

        match res {
            Ok(rows) => rows
                .iter()
                .map(|r| HistoryPoint {
                    ts: r.get::<String, _>("ts"),
                    value: r.get::<f64, _>("value"),
                })
                .collect(),
            Err(e) => {
                tracing::warn!("history query failed: {e}");
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh on-disk DB per test (an in-memory DB would differ per pooled
    /// connection). Returns the path so the test can delete it.
    async fn temp_history(name: &str) -> (History, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "smores-test-{}-{name}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let h = History::connect(path.to_str().unwrap()).await.unwrap();
        (h, path)
    }

    fn row(ts: &str, value: f64) -> HistoryRow {
        HistoryRow {
            ts: ts.to_string(),
            node_id: "battery-node-01".to_string(),
            subsystem: "battery".to_string(),
            metric: "soc_percent".to_string(),
            value,
        }
    }

    fn values(points: &[HistoryPoint]) -> Vec<f64> {
        points.iter().map(|p| p.value).collect()
    }

    #[tokio::test]
    async fn backward_clock_jump_keeps_sampling_order() {
        let (h, path) = temp_history("backward-jump").await;
        // Booted with a clock a year ahead, then synced back to the real time.
        h.insert(&[
            row("2027-06-18T20:00:00Z", 1.0),
            row("2027-06-18T20:00:10Z", 2.0),
            row("2026-06-18T20:00:00Z", 3.0),
            row("2026-06-18T20:00:10Z", 4.0),
        ])
        .await;

        let pts = h
            .query("battery", "soc_percent", "1970-01-01T00:00:00Z", 500)
            .await;
        assert_eq!(values(&pts), vec![1.0, 2.0, 3.0, 4.0]);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn limit_returns_newest_points_oldest_first() {
        let (h, path) = temp_history("limit-newest").await;
        let rows: Vec<HistoryRow> = (0..10)
            .map(|i| row(&format!("2026-06-18T20:00:{:02}Z", i), i as f64))
            .collect();
        h.insert(&rows).await;

        let pts = h
            .query("battery", "soc_percent", "1970-01-01T00:00:00Z", 3)
            .await;
        assert_eq!(values(&pts), vec![7.0, 8.0, 9.0]);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn query_filters_by_subsystem_and_metric() {
        let (h, path) = temp_history("filters").await;
        let mut other = row("2026-06-18T20:00:00Z", 99.0);
        other.metric = "voltage_v".to_string();
        h.insert(&[row("2026-06-18T20:00:00Z", 1.0), other]).await;

        let pts = h
            .query("battery", "soc_percent", "1970-01-01T00:00:00Z", 500)
            .await;
        assert_eq!(values(&pts), vec![1.0]);
        let _ = std::fs::remove_file(path);
    }
}
