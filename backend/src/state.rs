//! In-memory latest-state store plus the alert-threshold engine. Holds the most
//! recent reading per subsystem, the node registry (liveness and staleness,
//! see `node_registry.rs`), and the active alert list.

use std::collections::HashMap;

use chrono::Utc;
use serde_json::Value;
use tokio::sync::{broadcast, RwLock};

use crate::config::{NodeConfig, Thresholds};
use crate::history::{History, HistoryRow};
use crate::models::*;
use crate::node_registry::{Change, Liveness, NodeRegistry, Now};

/// A stored reading plus where it came from. Staleness is the node registry's
/// job, keyed by `node_id` and subsystem.
#[derive(Debug, Clone)]
pub struct Stamped<T> {
    pub data: T,
    pub node_id: String,
    pub source: Source,
    /// The node's reported time (display only, never used for staleness).
    pub timestamp: Timestamp,
}

impl<T> Stamped<T> {
    fn new(data: T, node_id: String, source: Source, timestamp: Timestamp) -> Self {
        Self {
            data,
            node_id,
            source,
            timestamp,
        }
    }
}

/// The latest known state of the whole rig.
#[derive(Debug)]
pub struct Store {
    pub battery: Option<Stamped<Battery>>,
    pub tanks: Option<Stamped<Vec<Tank>>>,
    pub tpms: Option<Stamped<Vec<TpmsSensor>>>,
    pub registry: NodeRegistry,
    pub alerts: Vec<Alert>,
    /// Telemetry for subsystems we don't model yet — never dropped (schema §1).
    pub unknown: HashMap<String, Stamped<Value>>,
}

impl Store {
    fn new(registry: NodeRegistry) -> Self {
        Self {
            battery: None,
            tanks: None,
            tpms: None,
            registry,
            alerts: Vec::new(),
            unknown: HashMap::new(),
        }
    }
}

#[derive(Debug)]
pub struct AppState {
    pub inner: RwLock<Store>,
    /// Alert-engine thresholds.
    pub thresholds: Thresholds,
    /// Optional SQLite history (None if the DB failed to open).
    pub history: Option<History>,
    /// Broadcasts the key of whatever just changed (`battery`/`tanks`/`tpms`/
    /// `nodes`/`alerts`) to SSE subscribers, so the dashboard can refetch on
    /// change instead of only on a timer.
    pub events: broadcast::Sender<String>,
    /// System display name (from config).
    pub system_name: String,
    /// The declared node registry (surfaced by the settings page).
    pub nodes: Vec<NodeConfig>,
}

const MAX_ALERTS: usize = 200;

impl AppState {
    /// `stale_after_secs` is the default window for undeclared nodes; each
    /// declared node in `nodes` has its own.
    pub fn new(
        stale_after_secs: i64,
        thresholds: Thresholds,
        history: Option<History>,
        system_name: String,
        nodes: Vec<NodeConfig>,
    ) -> Self {
        let (events, _) = broadcast::channel(128);
        let registry = NodeRegistry::new(&nodes, stale_after_secs, Now::real());
        Self {
            inner: RwLock::new(Store::new(registry)),
            thresholds,
            history,
            events,
            system_name,
            nodes,
        }
    }

    /// Notify SSE subscribers that `key` changed. Errors (no subscribers) are
    /// ignored — events are best-effort and the dashboard has a polling fallback.
    fn notify(&self, key: &str) {
        let _ = self.events.send(key.to_string());
    }

    /// Snapshot current numeric readings into the history DB. Called on a timer;
    /// builds rows under a read lock, then writes outside the lock (no I/O while
    /// the store is locked).
    pub async fn sample(&self) {
        let Some(history) = &self.history else {
            return;
        };
        let rows = {
            let store = self.inner.read().await;
            let now = Utc::now().to_rfc3339();
            let mut rows: Vec<HistoryRow> = Vec::new();

            if let Some(b) = &store.battery {
                let push = |rows: &mut Vec<HistoryRow>, metric: &str, value: f64| {
                    rows.push(HistoryRow {
                        ts: now.clone(),
                        node_id: b.node_id.clone(),
                        subsystem: "battery".to_string(),
                        metric: metric.to_string(),
                        value,
                    });
                };
                if let Some(v) = b.data.soc_percent {
                    push(&mut rows, "soc_percent", v);
                }
                push(&mut rows, "voltage_v", b.data.voltage_v);
                if let Some(v) = b.data.current_a {
                    push(&mut rows, "current_a", v);
                }
            }

            if let Some(t) = &store.tanks {
                for tank in &t.data {
                    rows.push(HistoryRow {
                        ts: now.clone(),
                        node_id: t.node_id.clone(),
                        subsystem: "tanks".to_string(),
                        metric: format!("level_percent:{}", tank.id),
                        value: tank.level_percent,
                    });
                }
            }

            if let Some(tp) = &store.tpms {
                for s in &tp.data {
                    rows.push(HistoryRow {
                        ts: now.clone(),
                        node_id: tp.node_id.clone(),
                        subsystem: "tpms".to_string(),
                        metric: format!("pressure_kpa:{}", s.position),
                        value: s.pressure_kpa,
                    });
                }
            }
            rows
        };
        history.insert(&rows).await;
    }

    /// Push `nodes` if any liveness changed, and `alerts` if a change went to
    /// or from offline (NODE_OFFLINE is the only liveness-driven alert).
    fn notify_changes(&self, changes: &[Change]) {
        if !changes.is_empty() {
            self.notify("nodes");
        }
        if changes.iter().any(Change::touches_offline) {
            self.notify("alerts");
        }
    }

    /// Parse and apply a telemetry envelope, then re-run the alert engine.
    /// Unrecognized subsystems are stored raw rather than dropped (schema §1).
    pub async fn apply_envelope(&self, env: TelemetryEnvelope) {
        self.apply_envelope_at(env, Now::real()).await
    }

    pub async fn apply_envelope_at(&self, env: TelemetryEnvelope, now: Now) {
        let mut store = self.inner.write().await;
        let changes = store.registry.telemetry(&env.node_id, &env.subsystem, now);

        let TelemetryEnvelope {
            node_id,
            subsystem,
            source,
            timestamp,
            data,
            ..
        } = env;

        let event_key = subsystem.clone();
        match subsystem.as_str() {
            "battery" => match serde_json::from_value::<Battery>(data) {
                Ok(b) => store.battery = Some(Stamped::new(b, node_id, source, timestamp)),
                Err(e) => tracing::warn!("bad battery payload from {node_id}: {e}"),
            },
            "tanks" => match serde_json::from_value::<TanksPayload>(data) {
                Ok(p) => store.tanks = Some(Stamped::new(p.tanks, node_id, source, timestamp)),
                Err(e) => tracing::warn!("bad tanks payload from {node_id}: {e}"),
            },
            "tpms" => match serde_json::from_value::<TpmsPayload>(data) {
                Ok(p) => store.tpms = Some(Stamped::new(p.sensors, node_id, source, timestamp)),
                Err(e) => tracing::warn!("bad tpms payload from {node_id}: {e}"),
            },
            other => {
                store
                    .unknown
                    .insert(other.to_string(), Stamped::new(data, node_id, source, timestamp));
            }
        }

        Self::evaluate(&mut store, &self.thresholds, now);
        drop(store);
        self.notify(&event_key);
        self.notify("alerts");
        if !changes.is_empty() {
            self.notify("nodes");
        }
    }

    pub async fn apply_health(&self, health: Health) {
        self.apply_health_at(health, Now::real()).await
    }

    /// Apply a node health message. An `offline` status (e.g. an MQTT Last
    /// Will) takes the node offline at once, so the alert engine runs here too.
    pub async fn apply_health_at(&self, health: Health, now: Now) {
        let mut store = self.inner.write().await;
        let changes = store.registry.health(health, now);
        Self::evaluate(&mut store, &self.thresholds, now);
        drop(store);
        self.notify("nodes");
        if changes.iter().any(Change::touches_offline) {
            self.notify("alerts");
        }
    }

    /// Apply an externally-published alert (from a node or `system/alerts`).
    pub async fn apply_alert(&self, alert: Alert) {
        let mut store = self.inner.write().await;
        Self::upsert(&mut store, alert);
        drop(store);
        self.notify("alerts");
    }

    /// Periodic re-evaluation so node-offline alerts fire even when no telemetry
    /// is arriving.
    pub async fn tick(&self) {
        self.tick_at(Now::real()).await
    }

    pub async fn tick_at(&self, now: Now) {
        let mut store = self.inner.write().await;
        let changes = store.registry.recheck(now);
        Self::evaluate(&mut store, &self.thresholds, now);
        drop(store);
        self.notify_changes(&changes);
    }

    /// Raise or clear an alert. `active: false` clears matching alerts (by `id`,
    /// else `code`+`subsystem`); otherwise it is raised, deduped on the same key.
    fn upsert(store: &mut Store, alert: Alert) {
        // Capture the dedupe key by value so the closure doesn't borrow `alert`,
        // which we move into the list below.
        let id = alert.id.clone();
        let code = alert.code.clone();
        let subsystem = alert.subsystem.clone();
        let key_matches = |a: &Alert| match (&id, &a.id) {
            (Some(x), Some(y)) => x == y,
            _ => a.code == code && a.subsystem == subsystem,
        };

        store.alerts.retain(|a| !key_matches(a));
        if alert.active == Some(false) {
            return;
        }
        store.alerts.push(alert);
        if store.alerts.len() > MAX_ALERTS {
            let overflow = store.alerts.len() - MAX_ALERTS;
            store.alerts.drain(0..overflow);
        }
    }

    fn derived(
        id: &str,
        severity: Severity,
        subsystem: Option<&str>,
        code: &str,
        message: String,
        active: bool,
    ) -> Alert {
        Alert {
            schema: "smores.alert.v1".to_string(),
            id: Some(id.to_string()),
            severity,
            subsystem: subsystem.map(|s| s.to_string()),
            node_id: None,
            code: code.to_string(),
            message,
            active: Some(active),
            timestamp: Utc::now(),
        }
    }

    /// The alert engine: derive alerts from current readings + node liveness.
    /// Each rule upserts with `active = condition`, so alerts self-clear once the
    /// condition resolves.
    fn evaluate(store: &mut Store, thresholds: &Thresholds, now: Now) {
        // Battery: low state of charge.
        let soc = store.battery.as_ref().and_then(|b| b.data.soc_percent);
        if let Some(soc) = soc {
            Self::upsert(
                store,
                Self::derived(
                    "thr-low-soc",
                    Severity::Warning,
                    Some("battery"),
                    "LOW_SOC",
                    format!(
                        "House battery SOC {soc:.0}% below {:.0}%",
                        thresholds.low_soc_percent
                    ),
                    soc < thresholds.low_soc_percent,
                ),
            );
        }

        // Tanks: gray/black above the high mark.
        let tanks = store.tanks.as_ref().map(|s| s.data.clone());
        if let Some(tanks) = tanks {
            for t in tanks {
                if matches!(t.kind, TankKind::Gray | TankKind::Black) {
                    let label = t.name.clone().unwrap_or_else(|| format!("{:?}", t.kind));
                    Self::upsert(
                        store,
                        Self::derived(
                            &format!("thr-high-tank-{}", t.id),
                            Severity::Warning,
                            Some("tanks"),
                            "HIGH_TANK",
                            format!("{label} tank {:.0}% full", t.level_percent),
                            t.level_percent > thresholds.high_tank_percent,
                        ),
                    );
                }
            }
        }

        // TPMS: low pressure or a node-reported alarm.
        let sensors = store.tpms.as_ref().map(|s| s.data.clone());
        if let Some(sensors) = sensors {
            for s in sensors {
                let active = s.alarm.unwrap_or(false) || s.pressure_kpa < thresholds.low_pressure_kpa;
                let pos = s.position.replace('_', " ");
                Self::upsert(
                    store,
                    Self::derived(
                        &format!("thr-low-pressure-{}", s.position),
                        Severity::Critical,
                        Some("tpms"),
                        "LOW_PRESSURE",
                        format!("{pos} tire pressure {:.0} kPa low", s.pressure_kpa),
                        active,
                    ),
                );
            }
        }

        // Nodes: raise while the node registry says offline (SCHEMAS.md §6).
        let offline: Vec<(String, bool)> = store
            .registry
            .nodes(now)
            .into_iter()
            .map(|n| (n.node_id, n.liveness == Liveness::Offline))
            .collect();
        for (id, off) in offline {
            Self::upsert(
                store,
                Self::derived(
                    &format!("node-offline-{id}"),
                    Severity::Warning,
                    None,
                    "NODE_OFFLINE",
                    format!("Node {id} is offline"),
                    off,
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    fn declared(id: &str, secs: i64) -> NodeConfig {
        NodeConfig {
            id: id.to_string(),
            name: None,
            subsystems: vec!["battery".to_string()],
            stale_after_seconds: secs,
        }
    }

    fn state(nodes: Vec<NodeConfig>) -> AppState {
        AppState::new(15, Thresholds::default(), None, "test".to_string(), nodes)
    }

    /// `secs` monotonic seconds after `base`.
    fn at(base: Now, secs: u64) -> Now {
        Now {
            mono: base.mono + Duration::from_secs(secs),
            wall: base.wall + chrono::Duration::seconds(secs as i64),
        }
    }

    fn envelope(node_id: &str, reported: &str) -> TelemetryEnvelope {
        serde_json::from_value(json!({
            "schema": "smores.telemetry.v1", "node_id": node_id, "subsystem": "battery",
            "source": "mqtt", "timestamp": reported,
            "data": { "id": "house-1", "voltage_v": 12.8, "soc_percent": 90.0 }
        }))
        .unwrap()
    }

    fn health(node_id: &str, status: &str) -> Health {
        serde_json::from_value(json!({
            "schema": "smores.health.v1", "node_id": node_id, "status": status,
            "firmware_version": "1.0.0", "timestamp": "1970-01-01T00:00:12Z"
        }))
        .unwrap()
    }

    async fn node_offline_alert(s: &AppState, id: &str) -> bool {
        let store = s.inner.read().await;
        store.alerts.iter().any(|a| {
            a.code == "NODE_OFFLINE" && a.id.as_deref() == Some(&format!("node-offline-{id}"))
        })
    }

    fn drain(rx: &mut broadcast::Receiver<String>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(k) = rx.try_recv() {
            out.push(k);
        }
        out
    }

    // 5. An alert that names a node is never a sign of life.
    #[tokio::test]
    async fn alert_naming_a_node_does_not_refresh_it() {
        let s = state(vec![declared("n1", 15)]);
        let base = Now::real();
        s.apply_envelope_at(envelope("n1", "1970-01-01T00:00:12Z"), base)
            .await;

        let alert: Alert = serde_json::from_value(json!({
            "schema": "smores.alert.v1", "severity": "warning", "node_id": "n1",
            "code": "LOW_PRESSURE", "message": "about n1", "timestamp": "2026-06-18T20:00:10Z"
        }))
        .unwrap();
        s.apply_alert(alert).await;

        s.tick_at(at(base, 16)).await;
        assert!(node_offline_alert(&s, "n1").await);
    }

    #[tokio::test]
    async fn offline_health_raises_node_offline_at_once_and_clears() {
        let s = state(vec![declared("n1", 15)]);
        let base = Now::real();
        s.apply_envelope_at(envelope("n1", "2026-06-18T20:00:00Z"), base)
            .await;
        assert!(!node_offline_alert(&s, "n1").await);

        s.apply_health_at(health("n1", "offline"), at(base, 1))
            .await;
        assert!(node_offline_alert(&s, "n1").await);

        s.apply_envelope_at(envelope("n1", "2026-06-18T20:00:02Z"), at(base, 2))
            .await;
        assert!(!node_offline_alert(&s, "n1").await);
    }

    #[tokio::test]
    async fn waiting_node_raises_nothing_until_its_window_passes() {
        let s = state(vec![declared("n1", 15)]);
        let base = Now::real();
        s.tick_at(at(base, 10)).await;
        assert!(!node_offline_alert(&s, "n1").await);
        s.tick_at(at(base, 20)).await;
        assert!(node_offline_alert(&s, "n1").await);
    }

    #[tokio::test]
    async fn tick_pushes_only_on_liveness_change() {
        let s = state(vec![declared("n1", 15)]);
        let mut rx = s.events.subscribe();
        let base = Now::real();
        s.apply_envelope_at(envelope("n1", "2026-06-18T20:00:00Z"), base)
            .await;
        drain(&mut rx);

        s.tick_at(at(base, 5)).await;
        assert!(drain(&mut rx).is_empty(), "no change, no push");

        s.tick_at(at(base, 20)).await;
        assert_eq!(
            drain(&mut rx),
            vec!["nodes".to_string(), "alerts".to_string()]
        );

        s.tick_at(at(base, 25)).await;
        assert!(drain(&mut rx).is_empty(), "already offline, no push");
    }
}
