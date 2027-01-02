//! Node registry: every declared node plus every undeclared node heard from
//! since startup, each with its liveness (`waiting` / `online` / `offline`).
//! The rules are in `docs/SCHEMAS.md` §6 and the terms in `GLOSSARY.md`.
//!
//! Liveness depends only on when the backend *received* a sign of life,
//! measured on the monotonic clock. A node's reported timestamp never reaches
//! this module, so a node with an unsynced clock cannot look dead, and a jump
//! in the backend's own wall clock cannot flip liveness. Callers pass "now" in;
//! this module never reads a clock, so tests can fake both clocks.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::NodeConfig;
use crate::models::{Health, NodeStatus, Timestamp};

/// The current time on both clocks. `mono` decides liveness; `wall` is only
/// recorded for display.
#[derive(Debug, Clone, Copy)]
pub struct Now {
    pub mono: Instant,
    pub wall: Timestamp,
}

impl Now {
    pub fn real() -> Self {
        Self {
            mono: Instant::now(),
            wall: chrono::Utc::now(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Liveness {
    Waiting,
    Online,
    Offline,
}

/// A node's liveness changed. `from` is `None` when the node was not in the
/// registry before (an undeclared node heard from for the first time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub node_id: String,
    pub from: Option<Liveness>,
    pub to: Liveness,
}

impl Change {
    /// True if this change goes to or from `offline`, the only liveness state
    /// an alert depends on.
    pub fn touches_offline(&self) -> bool {
        self.from == Some(Liveness::Offline) || self.to == Liveness::Offline
    }
}

/// One node as `/nodes` shows it (`docs/API.md`).
#[derive(Debug, Clone, Serialize)]
pub struct NodeEntry {
    pub node_id: String,
    pub name: Option<String>,
    pub declared: bool,
    pub liveness: Liveness,
    pub stale_after_seconds: u64,
    pub last_seen: Option<Timestamp>,
    pub last_seen_age_s: Option<u64>,
    pub subsystems: Vec<String>,
    pub firmware_version: Option<String>,
    pub status: Option<NodeStatus>,
}

#[derive(Debug, Clone, Copy)]
struct Seen {
    mono: Instant,
    wall: Timestamp,
}

#[derive(Debug)]
struct Node {
    name: Option<String>,
    declared: bool,
    window: Duration,
    last_seen: Option<Seen>,
    /// Set by a self-reported `offline` health message; cleared by the next
    /// sign of life.
    reported_offline: bool,
    subsystems: Vec<String>,
    /// When telemetry for each subsystem was last received.
    readings: BTreeMap<String, Instant>,
    health: Option<Health>,
    /// Liveness as last handed to callers, so each change is reported once.
    announced: Option<Liveness>,
}

impl Node {
    fn new(
        name: Option<String>,
        declared: bool,
        window: Duration,
        subsystems: Vec<String>,
    ) -> Self {
        Self {
            name,
            declared,
            window,
            last_seen: None,
            reported_offline: false,
            subsystems,
            readings: BTreeMap::new(),
            health: None,
            announced: None,
        }
    }

    fn sign_of_life(&mut self, now: Now) {
        self.last_seen = Some(Seen {
            mono: now.mono,
            wall: now.wall,
        });
        self.reported_offline = false;
    }

    fn liveness(&self, started: Instant, now: Now) -> Liveness {
        if self.reported_offline {
            return Liveness::Offline;
        }
        match self.last_seen {
            Some(seen) if now.mono.saturating_duration_since(seen.mono) <= self.window => {
                Liveness::Online
            }
            Some(_) => Liveness::Offline,
            None if self.declared && now.mono.saturating_duration_since(started) <= self.window => {
                Liveness::Waiting
            }
            None => Liveness::Offline,
        }
    }
}

fn window(secs: i64) -> Duration {
    Duration::from_secs(secs.max(0) as u64)
}

#[derive(Debug)]
pub struct NodeRegistry {
    started: Instant,
    default_window: Duration,
    nodes: BTreeMap<String, Node>,
}

impl NodeRegistry {
    /// Start the registry with the declared nodes from `smores.toml`. Each one
    /// begins `waiting`; `default_stale_secs` applies to undeclared nodes.
    pub fn new(declared: &[NodeConfig], default_stale_secs: i64, now: Now) -> Self {
        let mut reg = Self {
            started: now.mono,
            default_window: window(default_stale_secs),
            nodes: BTreeMap::new(),
        };
        for n in declared {
            reg.nodes.insert(
                n.id.clone(),
                Node::new(
                    n.name.clone(),
                    true,
                    window(n.stale_after_seconds),
                    n.subsystems.clone(),
                ),
            );
        }
        // Record the starting state so only real changes are reported later.
        reg.changes(now);
        reg
    }

    fn node_mut(&mut self, node_id: &str) -> &mut Node {
        let default_window = self.default_window;
        self.nodes
            .entry(node_id.to_string())
            .or_insert_with(|| Node::new(None, false, default_window, Vec::new()))
    }

    /// A telemetry envelope for `subsystem` arrived from `node_id`.
    pub fn telemetry(&mut self, node_id: &str, subsystem: &str, now: Now) -> Vec<Change> {
        let node = self.node_mut(node_id);
        node.sign_of_life(now);
        node.readings.insert(subsystem.to_string(), now.mono);
        if !node.subsystems.iter().any(|s| s == subsystem) {
            node.subsystems.push(subsystem.to_string());
        }
        self.changes(now)
    }

    /// A health message arrived. `online`/`degraded` is a sign of life;
    /// `offline` (e.g. an MQTT Last Will) takes the node offline at once.
    pub fn health(&mut self, health: Health, now: Now) -> Vec<Change> {
        let node = self.node_mut(&health.node_id);
        if health.status == NodeStatus::Offline {
            node.reported_offline = true;
        } else {
            node.sign_of_life(now);
        }
        node.health = Some(health);
        self.changes(now)
    }

    /// Re-check every node against the clock (windows running out).
    pub fn recheck(&mut self, now: Now) -> Vec<Change> {
        self.changes(now)
    }

    fn changes(&mut self, now: Now) -> Vec<Change> {
        let started = self.started;
        let mut out = Vec::new();
        for (id, node) in &mut self.nodes {
            let live = node.liveness(started, now);
            if node.announced != Some(live) {
                out.push(Change {
                    node_id: id.clone(),
                    from: node.announced,
                    to: live,
                });
                node.announced = Some(live);
            }
        }
        out
    }

    /// Every node with its liveness at `now`, sorted by `node_id`.
    pub fn nodes(&self, now: Now) -> Vec<NodeEntry> {
        self.nodes
            .iter()
            .map(|(id, n)| NodeEntry {
                node_id: id.clone(),
                name: n.name.clone(),
                declared: n.declared,
                liveness: n.liveness(self.started, now),
                stale_after_seconds: n.window.as_secs(),
                last_seen: n.last_seen.map(|s| s.wall),
                last_seen_age_s: n
                    .last_seen
                    .map(|s| now.mono.saturating_duration_since(s.mono).as_secs()),
                subsystems: n.subsystems.clone(),
                firmware_version: n.health.as_ref().map(|h| h.firmware_version.clone()),
                status: n.health.as_ref().map(|h| h.status),
            })
            .collect()
    }

    /// True if the last telemetry for (`node_id`, `subsystem`) was received
    /// longer ago than that node's window. Unknown readings count as stale.
    pub fn is_reading_stale(&self, node_id: &str, subsystem: &str, now: Now) -> bool {
        self.nodes
            .get(node_id)
            .and_then(|n| {
                n.readings
                    .get(subsystem)
                    .map(|t| now.mono.saturating_duration_since(*t) > n.window)
            })
            .unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// A test clock: `at(s)` is `s` monotonic seconds after the start, with a
    /// wall clock that advances in step unless a test moves it on its own.
    struct Clock {
        t0: Instant,
        wall0: Timestamp,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                t0: Instant::now(),
                wall0: chrono::Utc.with_ymd_and_hms(2026, 6, 18, 20, 0, 0).unwrap(),
            }
        }
        fn at(&self, secs: u64) -> Now {
            self.at_wall(secs, secs as i64)
        }
        fn at_wall(&self, mono_secs: u64, wall_offset_secs: i64) -> Now {
            Now {
                mono: self.t0 + Duration::from_secs(mono_secs),
                wall: self.wall0 + chrono::Duration::seconds(wall_offset_secs),
            }
        }
    }

    fn declared(id: &str, secs: i64) -> NodeConfig {
        NodeConfig {
            id: id.to_string(),
            name: Some(format!("{id} name")),
            subsystems: vec!["battery".to_string()],
            stale_after_seconds: secs,
        }
    }

    fn health(node_id: &str, status: NodeStatus, reported: Timestamp) -> Health {
        Health {
            schema: "smores.health.v1".to_string(),
            node_id: node_id.to_string(),
            status,
            firmware_version: "1.0.0".to_string(),
            uptime_s: None,
            supply_voltage_v: None,
            rssi_dbm: None,
            errors: Vec::new(),
            timestamp: reported,
        }
    }

    fn epoch() -> Timestamp {
        chrono::Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 12).unwrap()
    }

    fn liveness_of(reg: &NodeRegistry, id: &str, now: Now) -> Liveness {
        reg.nodes(now)
            .into_iter()
            .find(|n| n.node_id == id)
            .map(|n| n.liveness)
            .expect("node in registry")
    }

    fn change(id: &str, from: Option<Liveness>, to: Liveness) -> Change {
        Change {
            node_id: id.to_string(),
            from,
            to,
        }
    }

    // 1. The original bug: a node whose clock never synced stays online while
    //    its messages keep arriving.
    #[test]
    fn node_with_unsynced_clock_stays_online() {
        let c = Clock::new();
        let mut reg = NodeRegistry::new(&[declared("n1", 15)], 15, c.at(0));
        for s in [0, 10, 20, 30, 40] {
            reg.health(health("n1", NodeStatus::Online, epoch()), c.at(s));
            reg.telemetry("n1", "battery", c.at(s));
            assert_eq!(liveness_of(&reg, "n1", c.at(s + 5)), Liveness::Online);
        }
    }

    // 2. The backend's wall clock jumps three days forward, then back.
    //    Liveness and age follow the monotonic clock only.
    #[test]
    fn wall_clock_jump_does_not_change_liveness() {
        let c = Clock::new();
        let three_days = 3 * 24 * 3600;
        let mut reg = NodeRegistry::new(&[declared("n1", 15)], 15, c.at(0));
        reg.telemetry("n1", "battery", c.at(0));

        let forward = c.at_wall(1, three_days);
        assert!(reg.recheck(forward).is_empty());
        assert_eq!(liveness_of(&reg, "n1", forward), Liveness::Online);

        let back = c.at_wall(2, -three_days);
        assert!(reg.recheck(back).is_empty());
        let entry = &reg.nodes(back)[0];
        assert_eq!(entry.liveness, Liveness::Online);
        assert_eq!(entry.last_seen_age_s, Some(2));
        assert!(!reg.is_reading_stale("n1", "battery", back));
    }

    // 3. A declared node waits, goes offline when its window passes since
    //    startup, then comes online on its first sign of life.
    #[test]
    fn declared_node_waits_then_offline_then_online() {
        let c = Clock::new();
        let mut reg = NodeRegistry::new(&[declared("n1", 15)], 15, c.at(0));
        assert_eq!(liveness_of(&reg, "n1", c.at(0)), Liveness::Waiting);
        assert!(reg.recheck(c.at(15)).is_empty(), "still inside the window");

        let entry = &reg.nodes(c.at(10))[0];
        assert_eq!(entry.last_seen, None);
        assert_eq!(entry.last_seen_age_s, None);

        assert_eq!(
            reg.recheck(c.at(16)),
            vec![change("n1", Some(Liveness::Waiting), Liveness::Offline)]
        );
        assert_eq!(
            reg.telemetry("n1", "battery", c.at(20)),
            vec![change("n1", Some(Liveness::Offline), Liveness::Online)]
        );
    }

    // 4. A self-reported offline takes effect at once and does not count as
    //    a sign of life; the next telemetry brings the node back.
    #[test]
    fn self_reported_offline_is_immediate_and_recovers() {
        let c = Clock::new();
        let mut reg = NodeRegistry::new(&[declared("n1", 15)], 15, c.at(0));
        reg.telemetry("n1", "battery", c.at(0));

        assert_eq!(
            reg.health(health("n1", NodeStatus::Offline, epoch()), c.at(1)),
            vec![change("n1", Some(Liveness::Online), Liveness::Offline)]
        );
        let entry = &reg.nodes(c.at(1))[0];
        assert_eq!(entry.status, Some(NodeStatus::Offline));
        assert_eq!(
            entry.last_seen_age_s,
            Some(1),
            "offline health is not a sign of life"
        );

        assert_eq!(
            reg.telemetry("n1", "battery", c.at(2)),
            vec![change("n1", Some(Liveness::Offline), Liveness::Online)]
        );
    }

    #[test]
    fn degraded_health_is_a_sign_of_life() {
        let c = Clock::new();
        let mut reg = NodeRegistry::new(&[declared("n1", 15)], 15, c.at(0));
        reg.health(health("n1", NodeStatus::Degraded, epoch()), c.at(10));
        assert_eq!(liveness_of(&reg, "n1", c.at(24)), Liveness::Online);
    }

    // 5 (alerts are never a sign of life) is structural here: the registry
    // has no alert input. It is tested through the state store in state.rs.

    // 6. An undeclared node gets the default window and is flagged.
    #[test]
    fn undeclared_node_gets_default_window() {
        let c = Clock::new();
        let mut reg = NodeRegistry::new(&[], 20, c.at(0));
        assert_eq!(
            reg.telemetry("stray", "tanks", c.at(0)),
            vec![change("stray", None, Liveness::Online)]
        );
        let entry = &reg.nodes(c.at(0))[0];
        assert!(!entry.declared);
        assert_eq!(entry.name, None);
        assert_eq!(entry.stale_after_seconds, 20);
        assert_eq!(entry.subsystems, vec!["tanks".to_string()]);

        assert!(reg.recheck(c.at(20)).is_empty());
        assert_eq!(
            reg.recheck(c.at(21)),
            vec![change("stray", Some(Liveness::Online), Liveness::Offline)]
        );
    }

    // 7. A reading goes stale on its own node's window, even while health
    //    heartbeats keep the node online.
    #[test]
    fn reading_stale_on_node_window_while_node_online() {
        let c = Clock::new();
        let mut reg = NodeRegistry::new(&[declared("bat", 15), declared("tank", 30)], 15, c.at(0));
        reg.telemetry("bat", "battery", c.at(0));
        reg.telemetry("tank", "tanks", c.at(0));
        for s in [5, 10, 15, 20] {
            reg.health(health("bat", NodeStatus::Online, epoch()), c.at(s));
        }

        assert_eq!(liveness_of(&reg, "bat", c.at(20)), Liveness::Online);
        assert!(!reg.is_reading_stale("bat", "battery", c.at(15)));
        assert!(reg.is_reading_stale("bat", "battery", c.at(20)));
        // Not stale at 16 s: the tank node's window is 30 s, not the global 15 s.
        assert!(!reg.is_reading_stale("tank", "tanks", c.at(16)));
        assert!(reg.is_reading_stale("tank", "tanks", c.at(31)));
        assert!(
            reg.is_reading_stale("bat", "tpms", c.at(0)),
            "never received"
        );
    }

    // 8. Each change is reported exactly once; a re-check with no change
    //    reports nothing.
    #[test]
    fn each_change_reported_exactly_once() {
        let c = Clock::new();
        let mut reg = NodeRegistry::new(&[declared("n1", 15)], 15, c.at(0));
        assert_eq!(
            reg.telemetry("n1", "battery", c.at(0)),
            vec![change("n1", Some(Liveness::Waiting), Liveness::Online)]
        );
        assert!(reg.telemetry("n1", "battery", c.at(1)).is_empty());
        assert!(reg.recheck(c.at(5)).is_empty());
        assert_eq!(reg.recheck(c.at(17)).len(), 1);
        assert!(reg.recheck(c.at(18)).is_empty());
        assert!(reg.recheck(c.at(60)).is_empty());
    }

    #[test]
    fn touches_offline() {
        assert!(change("n", Some(Liveness::Online), Liveness::Offline).touches_offline());
        assert!(change("n", Some(Liveness::Offline), Liveness::Online).touches_offline());
        assert!(!change("n", Some(Liveness::Waiting), Liveness::Online).touches_offline());
        assert!(!change("n", None, Liveness::Online).touches_offline());
    }
}
