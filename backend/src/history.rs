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

    /// Query the newest `limit` points for one subsystem+metric since a
    /// timestamp, returned oldest-first.
    pub async fn query(
        &self,
        subsystem: &str,
        metric: &str,
        since: &str,
        limit: i64,
    ) -> Vec<HistoryPoint> {
        let res = sqlx::query(
            "SELECT ts, value FROM telemetry_history
             WHERE subsystem = ? AND metric = ? AND ts >= ?
             ORDER BY ts DESC, id DESC LIMIT ?",
        )
        .bind(subsystem)
        .bind(metric)
        .bind(since)
        .bind(limit)
        .fetch_all(&self.pool)
        .await;

        match res {
            // Newest-first so LIMIT keeps the latest points; flip to time order.
            Ok(rows) => rows
                .iter()
                .rev()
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
    use chrono::{DateTime, Duration, Utc};

    const EPOCH: &str = "1970-01-01T00:00:00Z";

    /// A fresh database in its own temp directory. Keep the `TempDir` alive for
    /// the length of the test; dropping it deletes the database.
    async fn test_history() -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let history = History::connect(path.to_str().unwrap()).await.unwrap();
        (dir, history)
    }

    /// Timestamp of the `i`th sample, 10s apart and formatted like the sampler's.
    fn ts(i: i64) -> String {
        let start: DateTime<Utc> = "2026-06-18T20:00:00Z".parse().unwrap();
        (start + Duration::seconds(i * 10)).to_rfc3339()
    }

    /// A state-of-charge sample whose value is its own index.
    fn soc(i: i64) -> HistoryRow {
        HistoryRow {
            ts: ts(i),
            node_id: "battery-node".to_string(),
            subsystem: "battery".to_string(),
            metric: "soc_percent".to_string(),
            value: i as f64,
        }
    }

    fn values(points: &[HistoryPoint]) -> Vec<f64> {
        points.iter().map(|p| p.value).collect()
    }

    fn range(r: std::ops::Range<i64>) -> Vec<f64> {
        r.map(|i| i as f64).collect()
    }

    #[tokio::test]
    async fn returns_everything_oldest_first_when_under_the_limit() {
        let (_dir, h) = test_history().await;
        h.insert(&(0..5).map(soc).collect::<Vec<_>>()).await;

        let points = h.query("battery", "soc_percent", EPOCH, 60).await;

        assert_eq!(values(&points), range(0..5));
        assert_eq!(points[0].ts, ts(0));
    }

    /// Regression: the dashboard asks for 60 points, and used to get the oldest
    /// 60 forever, so the charts froze after 10 minutes of samples.
    #[tokio::test]
    async fn window_keeps_moving_once_history_exceeds_the_limit() {
        let (_dir, h) = test_history().await;
        h.insert(&(0..75).map(soc).collect::<Vec<_>>()).await;

        let points = h.query("battery", "soc_percent", EPOCH, 60).await;
        assert_eq!(values(&points), range(15..75));

        h.insert(&[soc(75)]).await;

        let points = h.query("battery", "soc_percent", EPOCH, 60).await;
        assert_eq!(values(&points), range(16..76));
    }

    #[tokio::test]
    async fn since_is_an_inclusive_lower_bound() {
        let (_dir, h) = test_history().await;
        h.insert(&(0..10).map(soc).collect::<Vec<_>>()).await;

        let all = h.query("battery", "soc_percent", &ts(4), 60).await;
        assert_eq!(values(&all), range(4..10));

        let limited = h.query("battery", "soc_percent", &ts(4), 3).await;
        assert_eq!(values(&limited), range(7..10));
    }

    #[tokio::test]
    async fn other_metrics_do_not_use_up_the_limit() {
        let (_dir, h) = test_history().await;
        h.insert(&(0..3).map(soc).collect::<Vec<_>>()).await;
        let newer = |subsystem: &str, metric: &str| HistoryRow {
            subsystem: subsystem.to_string(),
            metric: metric.to_string(),
            ..soc(9)
        };
        h.insert(&[
            newer("battery", "voltage_v"),
            newer("tanks", "level_percent:fresh"),
        ])
        .await;

        let points = h.query("battery", "soc_percent", EPOCH, 3).await;

        assert_eq!(values(&points), range(0..3));
    }
}
