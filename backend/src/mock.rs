//! Built-in mock publisher. Publishes battery/tanks/tpms/solar telemetry, periodic
//! node health, and the occasional alert — using the *exact same* envelopes and
//! topics a real node would. This is what keeps the whole stack demonstrable
//! with no hardware (Milestone 1). Disable with `SMORES_MOCK=0`.

use std::time::Duration;

use chrono::Utc;
use rumqttc::{AsyncClient, MqttOptions, QoS};
use serde_json::{json, Value};

use crate::config::Config;

/// Ticks in one simulated solar day (5 minutes at the 3s publish interval).
const SOLAR_DAY_TICKS: u64 = 100;
/// Leading part of that day with sunlight; the rest is night.
const SOLAR_DAYLIGHT_TICKS: u64 = 60;
/// Start mid-morning, so the reading is non-zero as soon as the stack is up.
const SOLAR_START_TICK: u64 = 15;
const SOLAR_PEAK_W: f64 = 320.0;

/// Simulated `solar` payload: a 24-hour day squeezed into `SOLAR_DAY_TICKS`.
/// Power follows a half-sine from sunrise to sunset, and the day's yield is the
/// integral of that curve, so the numbers agree with each other.
fn solar_data(tick: u64, battery_voltage_v: f64) -> Value {
    let round = |v: f64, places: i32| {
        let k = 10f64.powi(places);
        (v * k).round() / k
    };
    let tick_of_day = (tick + SOLAR_START_TICK) % SOLAR_DAY_TICKS;
    let daylight = tick_of_day.min(SOLAR_DAYLIGHT_TICKS) as f64 / SOLAR_DAYLIGHT_TICKS as f64;
    let angle = daylight * std::f64::consts::PI;
    let daylight_hours = 24.0 * SOLAR_DAYLIGHT_TICKS as f64 / SOLAR_DAY_TICKS as f64;

    let power = round((SOLAR_PEAK_W * angle.sin()).max(0.0), 1);
    let producing = power > 0.0;
    let pv_voltage = if producing { 36.0 } else { 0.0 };
    let pv_current = if producing { power / pv_voltage } else { 0.0 };
    // A few percent is lost in the controller.
    let charge_current = power * 0.97 / battery_voltage_v;
    let yield_wh = SOLAR_PEAK_W * daylight_hours / std::f64::consts::PI * (1.0 - angle.cos());

    json!({
        "id": "solar-1",
        "name": "Roof Solar",
        "pv_power_w": power,
        "pv_voltage_v": pv_voltage,
        "pv_current_a": round(pv_current, 2),
        "battery_voltage_v": battery_voltage_v,
        "charge_current_a": round(charge_current, 1),
        "yield_today_wh": round(yield_wh, 0),
        "charge_state": if producing { "bulk" } else { "off" }
    })
}

pub async fn run(cfg: Config) {
    loop {
        if let Err(e) = run_once(&cfg).await {
            tracing::warn!("mock publisher error: {e:#}; retrying in 3s");
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

async fn run_once(cfg: &Config) -> anyhow::Result<()> {
    let mut opts = MqttOptions::new("smores-mock", &cfg.mqtt_host, cfg.mqtt_port);
    opts.set_keep_alive(Duration::from_secs(30));
    let (client, mut eventloop) = AsyncClient::new(opts, 32);
    let base = cfg.base_topic.clone();

    // Drive the event loop so queued publishes are actually sent.
    tokio::spawn(async move {
        loop {
            if eventloop.poll().await.is_err() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });

    tracing::info!("mock publisher started (set SMORES_MOCK=0 to disable)");

    let mut ticker = tokio::time::interval(Duration::from_secs(3));
    let mut tick: u64 = 0;

    loop {
        ticker.tick().await;
        tick += 1;
        let t = tick as f64;
        let now = Utc::now().to_rfc3339();

        // ---- battery ----
        let soc = (72.0 + 12.0 * (t / 6.0).sin()).clamp(0.0, 100.0);
        let current = -6.0 + 4.0 * (t / 4.0).cos();
        let voltage = ((12.2 + soc / 100.0 * 1.4) * 100.0).round() / 100.0;
        let battery = json!({
            "schema": "smores.telemetry.v1",
            "node_id": "battery-node-01",
            "subsystem": "battery",
            "source": "mock",
            "timestamp": now.clone(),
            "data": {
                "id": "house-1",
                "name": "House Battery",
                "soc_percent": (soc * 10.0).round() / 10.0,
                "voltage_v": voltage,
                "current_a": (current * 10.0).round() / 10.0,
                "temp_c": 28.0,
                "charging_state": if current >= 0.0 { "charging" } else { "discharging" }
            }
        });
        client
            .publish(
                format!("{base}/battery-node-01/telemetry/battery"),
                QoS::AtLeastOnce,
                false,
                battery.to_string(),
            )
            .await?;

        // ---- tanks ----
        let fresh = (90.0 - t).rem_euclid(100.0);
        let tanks = json!({
            "schema": "smores.telemetry.v1",
            "node_id": "tank-node-01",
            "subsystem": "tanks",
            "source": "mock",
            "timestamp": now.clone(),
            "data": { "tanks": [
                { "id": "fresh-1", "name": "Fresh", "kind": "fresh", "level_percent": (fresh * 10.0).round() / 10.0, "capacity_l": 150 },
                { "id": "gray-1",  "name": "Gray",  "kind": "gray",  "level_percent": (t * 2.0).rem_euclid(100.0), "capacity_l": 120 },
                { "id": "lp-1",    "name": "Propane","kind": "propane","level_percent": 41.0 }
            ]}
        });
        client
            .publish(
                format!("{base}/tank-node-01/telemetry/tanks"),
                QoS::AtLeastOnce,
                false,
                tanks.to_string(),
            )
            .await?;

        // ---- tpms ---- (one wheel periodically alarms)
        let rear_left = 448.0;
        let alarm = tick % 7 == 0;
        let tpms = json!({
            "schema": "smores.telemetry.v1",
            "node_id": "tpms-node-01",
            "subsystem": "tpms",
            "source": "mock",
            "timestamp": now.clone(),
            "data": { "sensors": [
                { "position": "front_left",  "pressure_kpa": 379.0, "temp_c": 34.0, "sensor_battery_percent": 88, "alarm": false },
                { "position": "front_right", "pressure_kpa": 372.0, "temp_c": 35.0, "sensor_battery_percent": 90, "alarm": false },
                { "position": "rear_left",   "pressure_kpa": rear_left, "temp_c": 41.0, "sensor_battery_percent": 76, "alarm": alarm },
                { "position": "rear_right",  "pressure_kpa": 451.0, "temp_c": 40.0, "sensor_battery_percent": 79, "alarm": false }
            ]}
        });
        client
            .publish(
                format!("{base}/tpms-node-01/telemetry/tpms"),
                QoS::AtLeastOnce,
                false,
                tpms.to_string(),
            )
            .await?;

        // ---- solar ----
        let solar = json!({
            "schema": "smores.telemetry.v1",
            "node_id": "solar-node-01",
            "subsystem": "solar",
            "source": "mock",
            "timestamp": now.clone(),
            "data": solar_data(tick, voltage)
        });
        client
            .publish(
                format!("{base}/solar-node-01/telemetry/solar"),
                QoS::AtLeastOnce,
                false,
                solar.to_string(),
            )
            .await?;

        // ---- health (every ~9s) ----
        if tick % 3 == 0 {
            for node in [
                "battery-node-01",
                "tank-node-01",
                "tpms-node-01",
                "solar-node-01",
            ] {
                let health = json!({
                    "schema": "smores.health.v1",
                    "node_id": node,
                    "status": "online",
                    "firmware_version": "0.1.0-mock",
                    "uptime_s": tick * 3,
                    "supply_voltage_v": 12.6,
                    "errors": [],
                    "timestamp": now.clone(),
                });
                client
                    .publish(
                        format!("{base}/{node}/health"),
                        QoS::AtLeastOnce,
                        false,
                        health.to_string(),
                    )
                    .await?;
            }
        }

        // ---- alert: raise/clear a low-SOC warning depending on SOC ----
        let alert = json!({
            "schema": "smores.alert.v1",
            "id": "mock-low-soc",
            "severity": "warning",
            "subsystem": "battery",
            "node_id": "battery-node-01",
            "code": "LOW_SOC",
            "message": "House battery SOC is below configured threshold",
            "active": soc < 64.0,
            "timestamp": now.clone(),
        });
        client
            .publish(
                format!("{base}/system/alerts"),
                QoS::AtLeastOnce,
                false,
                alert.to_string(),
            )
            .await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Solar, SolarChargeState};

    fn day() -> Vec<Solar> {
        // Begin at sunrise so the yield covers one whole day.
        let sunrise = SOLAR_DAY_TICKS - SOLAR_START_TICK;
        (sunrise..sunrise + SOLAR_DAY_TICKS)
            .map(|t| serde_json::from_value(solar_data(t, 13.2)).expect("matches the schema"))
            .collect()
    }

    #[test]
    fn solar_day_has_sun_and_night() {
        let day = day();
        let peak = day.iter().map(|s| s.pv_power_w).fold(0.0, f64::max);
        assert_eq!(peak, SOLAR_PEAK_W);
        assert!(day.iter().all(|s| s.pv_power_w >= 0.0));
        for s in &day {
            let expected = if s.pv_power_w > 0.0 {
                SolarChargeState::Bulk
            } else {
                SolarChargeState::Off
            };
            assert_eq!(s.charge_state, Some(expected));
        }
        assert_eq!(day.last().unwrap().charge_state, Some(SolarChargeState::Off));
    }

    #[test]
    fn solar_yield_matches_power() {
        let day = day();
        let hours_per_tick = 24.0 / SOLAR_DAY_TICKS as f64;
        let summed: f64 = day.iter().map(|s| s.pv_power_w * hours_per_tick).sum();
        let reported = day.last().unwrap().yield_today_wh.unwrap();
        assert!((summed - reported).abs() / reported < 0.01);
        assert_eq!(day[0].yield_today_wh, Some(0.0));
    }
}
