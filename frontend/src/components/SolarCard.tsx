import { useApi, useHistory } from "../api";
import type { SolarResponse } from "../types";
import { fmt, whToKwh } from "../format";
import { StatusCard } from "./StatusCard";
import { Metric } from "./Metric";
import { Sparkline } from "./Sparkline";

/** Solar charge controller readings. View only: no controls. */
export function SolarCard() {
  const q = useApi<SolarResponse>("solar", "/solar");
  const power = useHistory("solar", "pv_power_w");
  const s = q.data?.solar ?? null;
  const trend = power.data?.map((p) => p.value) ?? [];
  return (
    <StatusCard
      title="Solar"
      source={s?.source}
      stale={s?.stale}
      loading={q.isLoading}
      error={q.isError}
      empty={!s}
    >
      {s && (
        <>
          <Metric label="Solar power" value={fmt(s.pv_power_w, 0)} unit="W" big />
          {trend.length > 1 && (
            <div className="spark-wrap">
              <Sparkline values={trend} />
              <span className="spark-label">Power trend</span>
            </div>
          )}
          <div className="metric-row">
            <Metric label="Panels" value={fmt(s.pv_voltage_v, 1)} unit="V" />
            <Metric label="Charging" value={fmt(s.charge_current_a, 1)} unit="A" />
            <Metric label="Today" value={fmt(whToKwh(s.yield_today_wh), 2)} unit="kWh" />
          </div>
          <span className="chip">{s.charge_state ?? "unknown"}</span>
        </>
      )}
    </StatusCard>
  );
}
