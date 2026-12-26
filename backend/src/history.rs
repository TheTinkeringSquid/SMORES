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
    /// Battery id, tank id or wheel position: which of the node's devices.
    pub device_id: Option<String>,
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
                value REAL NOT NULL,
                device_id TEXT
            )",
        )
        .execute(&pool)
        .await?;
        // Databases created before devices were tracked separately lack this
        // column. Their rows keep a NULL device_id, which `query` allows for.
        let has_device_id = sqlx::query("PRAGMA table_info(telemetry_history)")
            .fetch_all(&pool)
            .await?
            .iter()
            .any(|r| r.get::<String, _>("name") == "device_id");
        if !has_device_id {
            sqlx::query("ALTER TABLE telemetry_history ADD COLUMN device_id TEXT")
                .execute(&pool)
                .await?;
        }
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
                "INSERT INTO telemetry_history (ts, node_id, device_id, subsystem, metric, value)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(r.ts.as_str())
            .bind(r.node_id.as_str())
            .bind(r.device_id.as_deref())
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

    /// Query points for one subsystem+metric since a timestamp, oldest-first.
    /// `node_id` and `device_id` narrow the result to one device; without them,
    /// points from every matching device are returned together. Rows recorded
    /// before device ids were stored match any `device_id`.
    pub async fn query(
        &self,
        subsystem: &str,
        metric: &str,
        node_id: Option<&str>,
        device_id: Option<&str>,
        since: &str,
        limit: i64,
    ) -> Vec<HistoryPoint> {
        let res = sqlx::query(
            "SELECT ts, value FROM telemetry_history
             WHERE subsystem = ?1 AND metric = ?2 AND ts >= ?3
               AND (?4 IS NULL OR node_id = ?4)
               AND (?5 IS NULL OR device_id = ?5 OR device_id IS NULL)
             ORDER BY ts ASC LIMIT ?6",
        )
        .bind(subsystem)
        .bind(metric)
        .bind(since)
        .bind(node_id)
        .bind(device_id)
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

    /// A database from before `device_id` existed is upgraded in place, and its
    /// rows still show up in a single device's trend.
    #[tokio::test]
    async fn older_database_is_upgraded_and_keeps_its_history() {
        let db = std::env::temp_dir().join(format!("smores-old-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let path = db.to_str().unwrap();
        let old = SqlitePool::connect(&format!("sqlite:{path}?mode=rwc")).await.unwrap();
        sqlx::query(
            "CREATE TABLE telemetry_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT NOT NULL, node_id TEXT NOT NULL,
                subsystem TEXT NOT NULL, metric TEXT NOT NULL, value REAL NOT NULL)",
        )
        .execute(&old)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO telemetry_history (ts, node_id, subsystem, metric, value)
             VALUES ('2026-01-01T00:00:00Z', 'n1', 'battery', 'soc_percent', 50.0)",
        )
        .execute(&old)
        .await
        .unwrap();
        old.close().await;

        let history = History::connect(path).await.unwrap();
        let row = |device: &str, value: f64| HistoryRow {
            ts: "2026-01-02T00:00:00Z".into(),
            node_id: "n1".into(),
            device_id: Some(device.into()),
            subsystem: "battery".into(),
            metric: "soc_percent".into(),
            value,
        };
        history.insert(&[row("house", 60.0), row("chassis", 90.0)]).await;
        let points = history
            .query("battery", "soc_percent", Some("n1"), Some("house"), "", 10)
            .await;
        history.pool.close().await;
        let _ = std::fs::remove_file(&db);

        let values: Vec<f64> = points.iter().map(|p| p.value).collect();
        assert_eq!(values, [50.0, 60.0]);
    }
}
