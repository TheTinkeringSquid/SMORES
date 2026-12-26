//! REST API. Every handler reads the latest state and returns a typed view
//! (no loosely-typed JSON blobs). Each subsystem view carries `node_id`,
//! `source`, `timestamp`, and a computed `stale` flag.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    response::sse::{Event as SseEvent, KeepAlive, Sse},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use tokio_stream::{wrappers::BroadcastStream, Stream, StreamExt};
use tower_http::cors::{Any, CorsLayer};

use crate::config::{NodeConfig, Thresholds};
use crate::history::HistoryPoint;
use crate::models::*;
use crate::state::{AppState, Stamped};

pub fn router(state: Arc<AppState>) -> Router {
    // Permissive CORS: this is a local, offline device on the rig's own network.
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/battery", get(battery))
        .route("/api/v1/tanks", get(tanks))
        .route("/api/v1/tpms", get(tpms))
        .route("/api/v1/nodes", get(nodes))
        .route("/api/v1/alerts", get(alerts))
        .route("/api/v1/history", get(history))
        .route("/api/v1/stream", get(stream))
        .route("/api/v1/config", get(config))
        .with_state(state)
        .layer(cors)
}

#[derive(Serialize)]
struct SystemHealth {
    status: &'static str,
    node_count: usize,
    online_nodes: usize,
    alert_count: usize,
    subsystems_present: Vec<String>,
}

async fn health(State(state): State<Arc<AppState>>) -> Json<SystemHealth> {
    let store = state.inner.read().await;
    let online_nodes = store
        .nodes
        .values()
        .filter(|n| !state.is_node_stale(&n.node_id, n.last_seen))
        .count();

    let mut subsystems_present = Vec::new();
    if !store.batteries.is_empty() {
        subsystems_present.push("battery".to_string());
    }
    if !store.tanks.is_empty() {
        subsystems_present.push("tanks".to_string());
    }
    if !store.tpms.is_empty() {
        subsystems_present.push("tpms".to_string());
    }
    let unknown: BTreeSet<&String> = store.unknown.keys().map(|(sub, _)| sub).collect();
    subsystems_present.extend(unknown.into_iter().cloned());

    Json(SystemHealth {
        status: "ok",
        node_count: store.nodes.len(),
        online_nodes,
        alert_count: store.alerts.len(),
        subsystems_present,
    })
}

/// One device's reading plus where it came from and whether it is current.
#[derive(Clone, Serialize)]
struct DeviceView<T> {
    #[serde(flatten)]
    data: T,
    node_id: String,
    source: Source,
    timestamp: Timestamp,
    stale: bool,
}

impl<T> DeviceView<T> {
    fn new<R>(data: T, reading: &Stamped<R>, state: &AppState) -> Self {
        Self {
            data,
            node_id: reading.node_id.clone(),
            source: reading.source,
            timestamp: reading.timestamp,
            stale: state.is_stale(reading.received_at),
        }
    }
}

/// Response-level metadata for subsystems where each node reports a list. With
/// one node reporting, this describes that node. With several, there is no
/// single `node_id`, and `timestamp`/`stale` describe the least current report.
#[derive(Serialize)]
struct ReportSummary {
    node_id: Option<String>,
    timestamp: Option<Timestamp>,
    stale: bool,
}

/// Flatten every node's list into one, tagging each entry with its own node.
fn flatten_reports<T: Clone>(
    reports: &BTreeMap<String, Stamped<Vec<T>>>,
    state: &AppState,
) -> (Vec<DeviceView<T>>, ReportSummary) {
    let devices = reports
        .values()
        .flat_map(|r| r.data.iter().map(|d| DeviceView::new(d.clone(), r, state)))
        .collect();
    let summary = ReportSummary {
        node_id: match reports.len() {
            1 => reports.keys().next().cloned(),
            _ => None,
        },
        timestamp: reports.values().map(|r| r.timestamp).min(),
        stale: reports.values().any(|r| state.is_stale(r.received_at)),
    };
    (devices, summary)
}

#[derive(Serialize)]
struct BatteryResponse {
    /// The first entry of `batteries`, kept for clients that predate it.
    battery: Option<DeviceView<Battery>>,
    /// Every known battery, ordered by node id then battery id.
    batteries: Vec<DeviceView<Battery>>,
}

async fn battery(State(state): State<Arc<AppState>>) -> Json<BatteryResponse> {
    let store = state.inner.read().await;
    let batteries: Vec<_> = store
        .batteries
        .values()
        .map(|s| DeviceView::new(s.data.clone(), s, &state))
        .collect();
    Json(BatteryResponse {
        battery: batteries.first().cloned(),
        batteries,
    })
}

#[derive(Serialize)]
struct TanksResponse {
    tanks: Vec<DeviceView<Tank>>,
    #[serde(flatten)]
    summary: ReportSummary,
}

async fn tanks(State(state): State<Arc<AppState>>) -> Json<TanksResponse> {
    let store = state.inner.read().await;
    let (tanks, summary) = flatten_reports(&store.tanks, &state);
    Json(TanksResponse { tanks, summary })
}

#[derive(Serialize)]
struct TpmsResponse {
    sensors: Vec<DeviceView<TpmsSensor>>,
    #[serde(flatten)]
    summary: ReportSummary,
}

async fn tpms(State(state): State<Arc<AppState>>) -> Json<TpmsResponse> {
    let store = state.inner.read().await;
    let (sensors, summary) = flatten_reports(&store.tpms, &state);
    Json(TpmsResponse { sensors, summary })
}

#[derive(Serialize)]
struct NodeView {
    node_id: String,
    last_seen: Timestamp,
    online: bool,
    subsystems: Vec<String>,
    firmware_version: Option<String>,
    status: Option<NodeStatus>,
}

async fn nodes(State(state): State<Arc<AppState>>) -> Json<Vec<NodeView>> {
    let store = state.inner.read().await;
    let mut out: Vec<NodeView> = store
        .nodes
        .values()
        .map(|n| NodeView {
            node_id: n.node_id.clone(),
            last_seen: n.last_seen,
            online: !state.is_node_stale(&n.node_id, n.last_seen),
            subsystems: n.subsystems.clone(),
            firmware_version: n.health.as_ref().map(|h| h.firmware_version.clone()),
            status: n.health.as_ref().map(|h| h.status),
        })
        .collect();
    out.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    Json(out)
}

async fn alerts(State(state): State<Arc<AppState>>) -> Json<Vec<Alert>> {
    let store = state.inner.read().await;
    Json(store.alerts.clone())
}

#[derive(Deserialize)]
struct HistoryQuery {
    subsystem: Option<String>,
    metric: Option<String>,
    node_id: Option<String>,
    device_id: Option<String>,
    since: Option<String>,
    limit: Option<i64>,
}

/// Trend history for one subsystem+metric, e.g.
/// `/history?subsystem=battery&metric=soc_percent&limit=200`. Add `node_id` and
/// `device_id` to get one device's trend when several report the same metric.
/// Returns `[]` if history persistence is disabled.
async fn history(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HistoryQuery>,
) -> Json<Vec<HistoryPoint>> {
    let Some(h) = &state.history else {
        return Json(Vec::new());
    };
    let subsystem = q.subsystem.unwrap_or_else(|| "battery".to_string());
    let metric = q.metric.unwrap_or_else(|| "soc_percent".to_string());
    let since = q.since.unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
    let limit = q.limit.unwrap_or(500).clamp(1, 5000);
    let points = h
        .query(
            &subsystem,
            &metric,
            q.node_id.as_deref(),
            q.device_id.as_deref(),
            &since,
            limit,
        )
        .await;
    Json(points)
}

/// Server-sent events. Emits an `update` event whose data is the key of the
/// subsystem that changed (`battery`/`tanks`/`tpms`/`nodes`/`alerts`), whichever
/// of its devices reported; the
/// dashboard refetches that data on receipt. A polling fallback covers any gaps.
async fn stream(
    State(state): State<Arc<AppState>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = state.events.subscribe();
    let events = BroadcastStream::new(rx).filter_map(|msg| {
        msg.ok()
            .map(|key| Ok::<_, Infallible>(SseEvent::default().event("update").data(key)))
    });
    Sse::new(events).keep_alive(KeepAlive::default())
}

#[derive(Serialize)]
struct ConfigView {
    system_name: String,
    thresholds: Thresholds,
    nodes: Vec<NodeConfig>,
}

/// The effective configuration the settings page renders: system name, alert
/// thresholds, and the declared node registry (read-only).
async fn config(State(state): State<Arc<AppState>>) -> Json<ConfigView> {
    Json(ConfigView {
        system_name: state.system_name.clone(),
        thresholds: state.thresholds.clone(),
        nodes: state.nodes.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use chrono::{Duration, Utc};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::history::History;
    use crate::mock;

    fn app(history: Option<History>) -> Arc<AppState> {
        let thresholds = Thresholds::default();
        Arc::new(AppState::new(15, thresholds, HashMap::new(), history, "test".into(), Vec::new()))
    }

    async fn get_json(state: &Arc<AppState>, path: &str) -> Value {
        let req = Request::get(format!("/api/v1{path}")).body(Body::empty()).unwrap();
        let res = router(state.clone()).oneshot(req).await.unwrap();
        assert!(res.status().is_success(), "{path}: {}", res.status());
        serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    async fn apply(state: &AppState, envelope: Value) {
        state.apply_envelope(serde_json::from_value(envelope).unwrap()).await;
    }

    async fn apply_mock_batteries(state: &AppState) {
        for envelope in mock::batteries(1.0, 70.0, &Utc::now().to_rfc3339()) {
            apply(state, envelope).await;
        }
    }

    fn tanks(node: &str, level: f64) -> Value {
        json!({
            "schema": "smores.telemetry.v1", "node_id": node, "subsystem": "tanks",
            "source": "mqtt", "timestamp": Utc::now(),
            "data": { "tanks": [{ "id": "fresh-1", "kind": "fresh", "level_percent": level }] },
        })
    }

    #[tokio::test]
    async fn both_simulated_batteries_are_returned() {
        let state = app(None);
        apply_mock_batteries(&state).await;

        let body = get_json(&state, "/battery").await;
        let list = body["batteries"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["node_id"], "battery-node-01");
        assert_eq!(list[0]["name"], "House Battery");
        assert_eq!(list[0]["soc_percent"], 70.0);
        assert_eq!(list[1]["node_id"], "battery-node-02");
        assert_eq!(list[1]["name"], "Chassis Battery");
        assert_eq!(list[1]["soc_percent"], 96.1);
        assert_eq!(body["battery"], list[0]);
    }

    #[tokio::test]
    async fn no_battery_and_single_battery_keep_the_original_shape() {
        let state = app(None);
        let empty = get_json(&state, "/battery").await;
        assert_eq!(empty, json!({ "battery": null, "batteries": [] }));

        let [house, _] = mock::batteries(1.0, 70.0, &Utc::now().to_rfc3339());
        apply(&state, house).await;
        let body = get_json(&state, "/battery").await;
        assert_eq!(body["battery"]["id"], "house-1");
        assert_eq!(body["battery"]["source"], "mock");
        assert_eq!(body["battery"]["stale"], false);
        assert_eq!(body["batteries"], json!([body["battery"]]));
    }

    #[tokio::test]
    async fn staleness_is_tracked_per_battery() {
        let state = app(None);
        apply_mock_batteries(&state).await;
        for (key, reading) in state.inner.write().await.batteries.iter_mut() {
            if key.0 == "battery-node-02" {
                reading.received_at -= Duration::seconds(60);
            }
        }
        let body = get_json(&state, "/battery").await;
        assert_eq!(body["batteries"][0]["stale"], false);
        assert_eq!(body["batteries"][1]["stale"], true);
    }

    #[tokio::test]
    async fn tanks_from_two_nodes_are_merged_and_tagged() {
        let state = app(None);
        let none = get_json(&state, "/tanks").await;
        assert_eq!(none, json!({ "tanks": [], "node_id": null, "timestamp": null, "stale": false }));

        apply(&state, tanks("n1", 10.0)).await;
        let one = get_json(&state, "/tanks").await;
        assert_eq!(one["node_id"], "n1");
        assert_eq!(one["timestamp"], one["tanks"][0]["timestamp"]);

        apply(&state, tanks("n2", 20.0)).await;
        let two = get_json(&state, "/tanks").await;
        assert_eq!(two["node_id"], Value::Null);
        assert_eq!(two["timestamp"], one["timestamp"]);
        assert_eq!(two["tanks"][0]["node_id"], "n1");
        assert_eq!(two["tanks"][0]["level_percent"], 10.0);
        assert_eq!(two["tanks"][1]["node_id"], "n2");
        assert_eq!(two["tanks"][1]["level_percent"], 20.0);
    }

    #[tokio::test]
    async fn every_battery_triggers_a_live_update() {
        let state = app(None);
        let mut events = state.events.subscribe();
        apply_mock_batteries(&state).await;
        let mut battery_events = 0;
        while let Ok(key) = events.try_recv() {
            battery_events += usize::from(key == "battery");
        }
        assert_eq!(battery_events, 2);
    }

    #[tokio::test]
    async fn history_can_be_read_per_battery() {
        let db = std::env::temp_dir().join(format!("smores-api-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let state = app(Some(History::connect(db.to_str().unwrap()).await.unwrap()));
        apply_mock_batteries(&state).await;
        state.sample().await;

        let base = "/history?subsystem=battery&metric=soc_percent";
        let all = get_json(&state, base).await;
        let house = get_json(&state, &format!("{base}&node_id=battery-node-01&device_id=house-1")).await;
        let chassis = get_json(&state, &format!("{base}&node_id=battery-node-02")).await;
        let _ = std::fs::remove_file(&db);

        assert_eq!(all.as_array().unwrap().len(), 2);
        assert_eq!(house.as_array().unwrap().len(), 1);
        assert_eq!(house[0]["value"], 70.0);
        assert_eq!(chassis.as_array().unwrap().len(), 1);
        assert_eq!(chassis[0]["value"], 96.1);
    }
}
