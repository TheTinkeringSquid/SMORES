//! In-memory latest-state store plus the alert-threshold engine. Holds the most
//! recent reading per device (with a `received_at` stamp for staleness), a
//! per-node registry, and the active alert list. Persistence (SQLite) lives in
//! `history.rs`.

use std::collections::{BTreeMap, HashMap};

use chrono::Utc;
use serde_json::Value;
use tokio::sync::{broadcast, RwLock};

use crate::config::{NodeConfig, Thresholds};
use crate::history::{History, HistoryRow};
use crate::models::*;

/// A stored reading plus where/when it came from.
#[derive(Debug, Clone)]
pub struct Stamped<T> {
    pub data: T,
    pub node_id: String,
    pub source: Source,
    pub timestamp: Timestamp,
    /// When the backend received it (used for staleness; not the node's clock).
    pub received_at: Timestamp,
}

impl<T> Stamped<T> {
    fn new(data: T, node_id: String, source: Source, timestamp: Timestamp) -> Self {
        Self {
            data,
            node_id,
            source,
            timestamp,
            received_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeRecord {
    pub node_id: String,
    pub last_seen: Timestamp,
    pub subsystems: Vec<String>,
    pub health: Option<Health>,
}

/// The latest known state of the whole rig. Several devices may report the same
/// subsystem, so each is kept under its own key (schema §5). Ordered maps keep
/// the API's device order stable between requests.
#[derive(Debug, Default)]
pub struct Store {
    /// Keyed by (node_id, battery id).
    pub batteries: BTreeMap<(String, String), Stamped<Battery>>,
    /// Keyed by node_id; each report is that node's full list of tanks.
    pub tanks: BTreeMap<String, Stamped<Vec<Tank>>>,
    /// Keyed by node_id; each report is that receiver's full list of wheels.
    pub tpms: BTreeMap<String, Stamped<Vec<TpmsSensor>>>,
    pub nodes: HashMap<String, NodeRecord>,
    pub alerts: Vec<Alert>,
    /// Telemetry for subsystems we don't model yet — never dropped (schema §1).
    /// Keyed by (subsystem, node_id).
    pub unknown: BTreeMap<(String, String), Stamped<Value>>,
}

#[derive(Debug)]
pub struct AppState {
    pub inner: RwLock<Store>,
    /// Default stale window for readings and for nodes without an override.
    pub stale_after_secs: i64,
    /// Alert-engine thresholds.
    pub thresholds: Thresholds,
    /// Per-node stale overrides from the config registry.
    pub node_stale: HashMap<String, i64>,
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
    pub fn new(
        stale_after_secs: i64,
        thresholds: Thresholds,
        node_stale: HashMap<String, i64>,
        history: Option<History>,
        system_name: String,
        nodes: Vec<NodeConfig>,
    ) -> Self {
        let (events, _) = broadcast::channel(128);
        Self {
            inner: RwLock::default(),
            stale_after_secs,
            thresholds,
            node_stale,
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

            for b in store.batteries.values() {
                let push = |rows: &mut Vec<HistoryRow>, metric: &str, value: f64| {
                    rows.push(HistoryRow {
                        ts: now.clone(),
                        node_id: b.node_id.clone(),
                        device_id: Some(b.data.id.clone()),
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

            for t in store.tanks.values() {
                for tank in &t.data {
                    rows.push(HistoryRow {
                        ts: now.clone(),
                        node_id: t.node_id.clone(),
                        device_id: Some(tank.id.clone()),
                        subsystem: "tanks".to_string(),
                        metric: format!("level_percent:{}", tank.id),
                        value: tank.level_percent,
                    });
                }
            }

            for tp in store.tpms.values() {
                for s in &tp.data {
                    rows.push(HistoryRow {
                        ts: now.clone(),
                        node_id: tp.node_id.clone(),
                        device_id: Some(s.position.clone()),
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

    /// True if a reading's `received_at` is older than the default stale window.
    pub fn is_stale(&self, received_at: Timestamp) -> bool {
        (Utc::now() - received_at).num_seconds() > self.stale_after_secs
    }

    /// True if a node hasn't been heard from within its (possibly per-node) window.
    pub fn is_node_stale(&self, node_id: &str, last_seen: Timestamp) -> bool {
        let limit = self
            .node_stale
            .get(node_id)
            .copied()
            .unwrap_or(self.stale_after_secs);
        (Utc::now() - last_seen).num_seconds() > limit
    }

    fn touch_node(store: &mut Store, node_id: &str, subsystem: Option<&str>, seen: Timestamp) {
        let rec = store
            .nodes
            .entry(node_id.to_string())
            .or_insert_with(|| NodeRecord {
                node_id: node_id.to_string(),
                last_seen: seen,
                subsystems: Vec::new(),
                health: None,
            });
        rec.last_seen = seen;
        if let Some(sub) = subsystem {
            if !rec.subsystems.iter().any(|s| s == sub) {
                rec.subsystems.push(sub.to_string());
            }
        }
    }

    /// Parse and apply a telemetry envelope, then re-run the alert engine.
    /// Unrecognized subsystems are stored raw rather than dropped (schema §1).
    pub async fn apply_envelope(&self, env: TelemetryEnvelope) {
        let mut store = self.inner.write().await;
        Self::touch_node(&mut store, &env.node_id, Some(&env.subsystem), env.timestamp);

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
                Ok(b) => {
                    let key = (node_id.clone(), b.id.clone());
                    let reading = Stamped::new(b, node_id, source, timestamp);
                    store.batteries.insert(key, reading);
                }
                Err(e) => tracing::warn!("bad battery payload from {node_id}: {e}"),
            },
            "tanks" => match serde_json::from_value::<TanksPayload>(data) {
                Ok(p) => {
                    let key = node_id.clone();
                    let reading = Stamped::new(p.tanks, node_id, source, timestamp);
                    store.tanks.insert(key, reading);
                }
                Err(e) => tracing::warn!("bad tanks payload from {node_id}: {e}"),
            },
            "tpms" => match serde_json::from_value::<TpmsPayload>(data) {
                Ok(p) => {
                    let key = node_id.clone();
                    let reading = Stamped::new(p.sensors, node_id, source, timestamp);
                    store.tpms.insert(key, reading);
                }
                Err(e) => tracing::warn!("bad tpms payload from {node_id}: {e}"),
            },
            other => {
                let key = (other.to_string(), node_id.clone());
                let reading = Stamped::new(data, node_id, source, timestamp);
                store.unknown.insert(key, reading);
            }
        }

        Self::evaluate(&mut store, &self.thresholds, &self.node_stale, self.stale_after_secs);
        drop(store);
        self.notify(&event_key);
        self.notify("alerts");
    }

    pub async fn apply_health(&self, health: Health) {
        let mut store = self.inner.write().await;
        let node_id = health.node_id.clone();
        let seen = health.timestamp;
        Self::touch_node(&mut store, &node_id, None, seen);
        if let Some(rec) = store.nodes.get_mut(&node_id) {
            rec.health = Some(health);
        }
        drop(store);
        self.notify("nodes");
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
        let mut store = self.inner.write().await;
        Self::evaluate(&mut store, &self.thresholds, &self.node_stale, self.stale_after_secs);
    }

    /// Raise or clear an alert. `active: false` clears matching alerts (by `id`,
    /// else `code`+`subsystem`+`node_id`); otherwise it is raised, deduped on the
    /// same key. `node_id` is part of the key so that one device's alert never
    /// replaces or clears another's.
    fn upsert(store: &mut Store, alert: Alert) {
        // Capture the dedupe key by value so the closure doesn't borrow `alert`,
        // which we move into the list below.
        let id = alert.id.clone();
        let code = alert.code.clone();
        let subsystem = alert.subsystem.clone();
        let node_id = alert.node_id.clone();
        let key_matches = |a: &Alert| match (&id, &a.id) {
            (Some(x), Some(y)) => x == y,
            _ => a.code == code && a.subsystem == subsystem && a.node_id == node_id,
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
        node_id: &str,
        code: &str,
        message: String,
        active: bool,
    ) -> Alert {
        Alert {
            schema: "smores.alert.v1".to_string(),
            id: Some(id.to_string()),
            severity,
            subsystem: subsystem.map(|s| s.to_string()),
            node_id: Some(node_id.to_string()),
            code: code.to_string(),
            message,
            active: Some(active),
            timestamp: Utc::now(),
        }
    }

    /// The alert engine: derive alerts from current readings + node liveness.
    /// Each rule upserts with `active = condition`, so alerts self-clear once the
    /// condition resolves.
    fn evaluate(
        store: &mut Store,
        thresholds: &Thresholds,
        node_stale: &HashMap<String, i64>,
        default_stale: i64,
    ) {
        // Alert ids carry the node and device, so each device raises and clears
        // its own alert.
        let mut derived: Vec<Alert> = Vec::new();

        // Batteries: low state of charge.
        for b in store.batteries.values() {
            let Some(soc) = b.data.soc_percent else {
                continue;
            };
            let label = match &b.data.name {
                Some(name) => name.clone(),
                None => format!("Battery {}", b.data.id),
            };
            derived.push(Self::derived(
                &format!("thr-low-soc:{}:{}", b.node_id, b.data.id),
                Severity::Warning,
                Some("battery"),
                &b.node_id,
                "LOW_SOC",
                format!("{label} SOC {soc:.0}% below {:.0}%", thresholds.low_soc_percent),
                soc < thresholds.low_soc_percent,
            ));
        }

        // Tanks: gray/black above the high mark.
        for node in store.tanks.values() {
            for t in &node.data {
                if matches!(t.kind, TankKind::Gray | TankKind::Black) {
                    let label = t.name.clone().unwrap_or_else(|| format!("{:?}", t.kind));
                    derived.push(Self::derived(
                        &format!("thr-high-tank:{}:{}", node.node_id, t.id),
                        Severity::Warning,
                        Some("tanks"),
                        &node.node_id,
                        "HIGH_TANK",
                        format!("{label} tank {:.0}% full", t.level_percent),
                        t.level_percent > thresholds.high_tank_percent,
                    ));
                }
            }
        }

        // TPMS: low pressure or a node-reported alarm.
        for node in store.tpms.values() {
            for s in &node.data {
                let active = s.alarm.unwrap_or(false) || s.pressure_kpa < thresholds.low_pressure_kpa;
                let pos = s.position.replace('_', " ");
                derived.push(Self::derived(
                    &format!("thr-low-pressure:{}:{}", node.node_id, s.position),
                    Severity::Critical,
                    Some("tpms"),
                    &node.node_id,
                    "LOW_PRESSURE",
                    format!("{pos} tire pressure {:.0} kPa low", s.pressure_kpa),
                    active,
                ));
            }
        }

        // Nodes: offline past their (possibly per-node) stale window.
        let now = Utc::now();
        for n in store.nodes.values() {
            let limit = node_stale.get(&n.node_id).copied().unwrap_or(default_stale);
            derived.push(Self::derived(
                &format!("node-offline-{}", n.node_id),
                Severity::Warning,
                None,
                &n.node_id,
                "NODE_OFFLINE",
                format!("Node {} is offline", n.node_id),
                (now - n.last_seen).num_seconds() > limit,
            ));
        }

        for alert in derived {
            Self::upsert(store, alert);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn app() -> AppState {
        let thresholds = Thresholds::default();
        AppState::new(15, thresholds, HashMap::new(), None, "test".into(), Vec::new())
    }

    fn envelope(node: &str, subsystem: &str, data: Value) -> TelemetryEnvelope {
        serde_json::from_value(json!({
            "schema": "smores.telemetry.v1", "node_id": node, "subsystem": subsystem,
            "source": "mock", "timestamp": Utc::now(), "data": data,
        }))
        .unwrap()
    }

    fn battery(node: &str, id: &str, soc: f64) -> TelemetryEnvelope {
        let data = json!({ "id": id, "voltage_v": 12.5, "soc_percent": soc });
        envelope(node, "battery", data)
    }

    async fn alerts(state: &AppState, code: &str) -> Vec<(Option<String>, String)> {
        let store = state.inner.read().await;
        let matching = store.alerts.iter().filter(|a| a.code == code);
        matching.map(|a| (a.node_id.clone(), a.id.clone().unwrap_or_default())).collect()
    }

    #[tokio::test]
    async fn batteries_are_kept_apart_and_updated_in_place() {
        let state = app();
        state.apply_envelope(battery("n1", "house", 80.0)).await;
        state.apply_envelope(battery("n2", "house", 90.0)).await;
        state.apply_envelope(battery("n2", "chassis", 95.0)).await;
        state.apply_envelope(battery("n1", "house", 79.0)).await;

        let store = state.inner.read().await;
        let soc: Vec<_> = store
            .batteries
            .iter()
            .map(|((node, id), b)| (node.as_str(), id.as_str(), b.data.soc_percent.unwrap()))
            .collect();
        assert_eq!(
            soc,
            [("n1", "house", 79.0), ("n2", "chassis", 95.0), ("n2", "house", 90.0)]
        );
    }

    #[tokio::test]
    async fn unmodelled_subsystems_are_kept_per_node() {
        let state = app();
        state.apply_envelope(envelope("n1", "solar", json!({ "power_w": 1 }))).await;
        state.apply_envelope(envelope("n2", "solar", json!({ "power_w": 2 }))).await;
        assert_eq!(state.inner.read().await.unknown.len(), 2);
    }

    #[tokio::test]
    async fn each_battery_raises_and_clears_its_own_alert() {
        let state = app();
        state.apply_envelope(battery("n1", "house", 20.0)).await;
        state.apply_envelope(battery("n2", "house", 30.0)).await;
        assert_eq!(alerts(&state, "LOW_SOC").await.len(), 2);

        // A healthy reading from one battery must not clear the other's alert.
        state.apply_envelope(battery("n1", "house", 90.0)).await;
        assert_eq!(
            alerts(&state, "LOW_SOC").await,
            [(Some("n2".to_string()), "thr-low-soc:n2:house".to_string())]
        );
    }

    #[tokio::test]
    async fn same_tank_id_and_wheel_position_on_two_nodes_alert_separately() {
        let state = app();
        for node in ["n1", "n2"] {
            let tanks = json!({ "tanks": [{ "id": "gray-1", "kind": "gray", "level_percent": 99.0 }] });
            state.apply_envelope(envelope(node, "tanks", tanks)).await;
            let wheels = json!({ "sensors": [{ "position": "rear_left", "pressure_kpa": 100.0 }] });
            state.apply_envelope(envelope(node, "tpms", wheels)).await;
        }
        assert_eq!(alerts(&state, "HIGH_TANK").await.len(), 2);
        assert_eq!(alerts(&state, "LOW_PRESSURE").await.len(), 2);
    }

    #[tokio::test]
    async fn published_alerts_without_an_id_are_matched_per_node() {
        let state = app();
        let alert = |node: &str, active: bool| -> Alert {
            serde_json::from_value(json!({
                "schema": "smores.alert.v1", "severity": "warning", "subsystem": "battery",
                "node_id": node, "code": "OVER_TEMP", "message": "hot", "active": active,
                "timestamp": Utc::now(),
            }))
            .unwrap()
        };
        state.apply_alert(alert("n1", true)).await;
        state.apply_alert(alert("n2", true)).await;
        state.apply_alert(alert("n1", false)).await;
        assert_eq!(
            alerts(&state, "OVER_TEMP").await,
            [(Some("n2".to_string()), String::new())]
        );
    }
}
