//! REST API. Every handler reads the latest state and returns a typed view
//! (no loosely-typed JSON blobs). Each subsystem view carries `node_id`,
//! `source`, `timestamp`, and a computed `stale` flag.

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
use crate::node_registry::{Liveness, NodeEntry, Now};
use crate::state::AppState;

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
    let nodes = store.registry.nodes(Now::real());
    let online_nodes = nodes
        .iter()
        .filter(|n| n.liveness == Liveness::Online)
        .count();

    let mut subsystems_present = Vec::new();
    if store.battery.is_some() {
        subsystems_present.push("battery".to_string());
    }
    if store.tanks.is_some() {
        subsystems_present.push("tanks".to_string());
    }
    if store.tpms.is_some() {
        subsystems_present.push("tpms".to_string());
    }
    subsystems_present.extend(store.unknown.keys().cloned());

    Json(SystemHealth {
        status: "ok",
        node_count: nodes.len(),
        online_nodes,
        alert_count: store.alerts.len(),
        subsystems_present,
    })
}

#[derive(Serialize)]
struct BatteryView {
    #[serde(flatten)]
    data: Battery,
    node_id: String,
    source: Source,
    timestamp: Timestamp,
    stale: bool,
}

#[derive(Serialize)]
struct BatteryResponse {
    battery: Option<BatteryView>,
}

async fn battery(State(state): State<Arc<AppState>>) -> Json<BatteryResponse> {
    let store = state.inner.read().await;
    let now = Now::real();
    let battery = store.battery.as_ref().map(|s| BatteryView {
        data: s.data.clone(),
        node_id: s.node_id.clone(),
        source: s.source,
        timestamp: s.timestamp,
        stale: store.registry.is_reading_stale(&s.node_id, "battery", now),
    });
    Json(BatteryResponse { battery })
}

#[derive(Serialize)]
struct TanksResponse {
    tanks: Vec<Tank>,
    node_id: Option<String>,
    timestamp: Option<Timestamp>,
    stale: bool,
}

async fn tanks(State(state): State<Arc<AppState>>) -> Json<TanksResponse> {
    let store = state.inner.read().await;
    let now = Now::real();
    match store.tanks.as_ref() {
        Some(s) => Json(TanksResponse {
            tanks: s.data.clone(),
            node_id: Some(s.node_id.clone()),
            timestamp: Some(s.timestamp),
            stale: store.registry.is_reading_stale(&s.node_id, "tanks", now),
        }),
        None => Json(TanksResponse {
            tanks: Vec::new(),
            node_id: None,
            timestamp: None,
            stale: false,
        }),
    }
}

#[derive(Serialize)]
struct TpmsResponse {
    sensors: Vec<TpmsSensor>,
    node_id: Option<String>,
    timestamp: Option<Timestamp>,
    stale: bool,
}

async fn tpms(State(state): State<Arc<AppState>>) -> Json<TpmsResponse> {
    let store = state.inner.read().await;
    let now = Now::real();
    match store.tpms.as_ref() {
        Some(s) => Json(TpmsResponse {
            sensors: s.data.clone(),
            node_id: Some(s.node_id.clone()),
            timestamp: Some(s.timestamp),
            stale: store.registry.is_reading_stale(&s.node_id, "tpms", now),
        }),
        None => Json(TpmsResponse {
            sensors: Vec::new(),
            node_id: None,
            timestamp: None,
            stale: false,
        }),
    }
}

/// The node registry with liveness (`docs/API.md`, `SCHEMAS.md` §6).
async fn nodes(State(state): State<Arc<AppState>>) -> Json<Vec<NodeEntry>> {
    let store = state.inner.read().await;
    Json(store.registry.nodes(Now::real()))
}

async fn alerts(State(state): State<Arc<AppState>>) -> Json<Vec<Alert>> {
    let store = state.inner.read().await;
    Json(store.alerts.clone())
}

#[derive(Deserialize)]
struct HistoryQuery {
    subsystem: Option<String>,
    metric: Option<String>,
    since: Option<String>,
    limit: Option<i64>,
}

/// Trend history for one subsystem+metric, e.g.
/// `/history?subsystem=battery&metric=soc_percent&limit=200`.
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
    Json(h.query(&subsystem, &metric, &since, limit).await)
}

/// Server-sent events. Emits an `update` event whose data is the key of the
/// subsystem that changed (`battery`/`tanks`/`tpms`/`nodes`/`alerts`); the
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
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::config::Thresholds;

    fn declared(id: &str) -> NodeConfig {
        NodeConfig {
            id: id.to_string(),
            name: Some(format!("{id} name")),
            subsystems: vec!["battery".to_string()],
            stale_after_seconds: 15,
        }
    }

    /// The `/nodes` JSON matches `docs/API.md`, over the real router, in memory.
    #[tokio::test]
    async fn nodes_endpoint_matches_the_documented_contract() {
        let state = Arc::new(AppState::new(
            20,
            Thresholds::default(),
            None,
            "test".to_string(),
            vec![
                declared("a-online"),
                declared("b-waiting"),
                declared("c-offline"),
            ],
        ));
        // A node whose clock never synced: reported time in 1970.
        let env: TelemetryEnvelope = serde_json::from_value(json!({
            "schema": "smores.telemetry.v1", "node_id": "a-online", "subsystem": "battery",
            "source": "mqtt", "timestamp": "1970-01-01T00:00:12Z",
            "data": { "id": "house-1", "voltage_v": 12.8 }
        }))
        .unwrap();
        state.apply_envelope(env).await;
        let offline: Health = serde_json::from_value(json!({
            "schema": "smores.health.v1", "node_id": "c-offline", "status": "offline",
            "firmware_version": "2.0.0", "timestamp": "1970-01-01T00:00:12Z"
        }))
        .unwrap();
        state.apply_health(offline).await;
        let stray: TelemetryEnvelope = serde_json::from_value(json!({
            "schema": "smores.telemetry.v1", "node_id": "d-undeclared", "subsystem": "tanks",
            "source": "mqtt", "timestamp": "2026-06-18T20:00:00Z",
            "data": { "tanks": [] }
        }))
        .unwrap();
        state.apply_envelope(stray).await;

        let res = router(state)
            .oneshot(Request::get("/api/v1/nodes").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        let nodes = body.as_array().expect("array");

        let ids: Vec<&str> = nodes
            .iter()
            .map(|n| n["node_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["a-online", "b-waiting", "c-offline", "d-undeclared"]);

        let expected_keys = [
            "declared",
            "firmware_version",
            "last_seen",
            "last_seen_age_s",
            "liveness",
            "name",
            "node_id",
            "stale_after_seconds",
            "status",
            "subsystems",
        ];
        for n in nodes {
            let mut keys: Vec<&str> = n.as_object().unwrap().keys().map(|k| k.as_str()).collect();
            keys.sort();
            assert_eq!(keys, expected_keys, "fields of {}", n["node_id"]);
        }

        let (a, b, c, d) = (&nodes[0], &nodes[1], &nodes[2], &nodes[3]);
        assert_eq!(a["liveness"], "online");
        assert_eq!(a["declared"], true);
        assert_eq!(a["name"], "a-online name");
        assert_eq!(a["last_seen_age_s"], 0);
        assert!(
            a["last_seen"].as_str().unwrap().starts_with("20"),
            "wall receive time, not 1970"
        );

        assert_eq!(b["liveness"], "waiting");
        assert_eq!(b["last_seen"], Value::Null);
        assert_eq!(b["last_seen_age_s"], Value::Null);
        assert_eq!(b["subsystems"], json!(["battery"]));

        assert_eq!(c["liveness"], "offline");
        assert_eq!(c["status"], "offline");
        assert_eq!(c["firmware_version"], "2.0.0");

        assert_eq!(d["liveness"], "online");
        assert_eq!(d["declared"], false);
        assert_eq!(d["name"], Value::Null);
        assert_eq!(d["stale_after_seconds"], 20);
        assert_eq!(d["subsystems"], json!(["tanks"]));
    }
}
