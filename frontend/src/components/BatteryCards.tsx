import { useApi, useHistory, useNodeName } from "../api";
import type { Battery, BatteryResponse } from "../types";
import { fmt } from "../format";
import { StatusCard } from "./StatusCard";
import { Metric } from "./Metric";
import { Sparkline } from "./Sparkline";

const DEFAULT_TITLE = "House Battery";

function BatteryCard({ battery: b, title }: { battery: Battery; title: string }) {
  const soc = useHistory("battery", "soc_percent", b.node_id, b.id);
  const trend = soc.data?.map((p) => p.value) ?? [];
  return (
    <StatusCard title={title} source={b.source} stale={b.stale}>
      <Metric label="State of charge" value={fmt(b.soc_percent, 1)} unit="%" big />
      {trend.length > 1 && (
        <div className="spark-wrap">
          <Sparkline values={trend} />
          <span className="spark-label">SOC trend</span>
        </div>
      )}
      <div className="metric-row">
        <Metric label="Voltage" value={fmt(b.voltage_v, 2)} unit="V" />
        <Metric label="Current" value={fmt(b.current_a, 1)} unit="A" />
        <Metric label="Temp" value={fmt(b.temp_c, 0)} unit="°C" />
      </div>
      <span className="chip">{b.charging_state ?? "unknown"}</span>
    </StatusCard>
  );
}

/** One card per battery, or a single placeholder card until one reports. */
export function BatteryCards() {
  const q = useApi<BatteryResponse>("battery", "/battery");
  const nodeName = useNodeName();
  const batteries = q.data?.batteries ?? [];

  if (q.isError || batteries.length === 0) {
    return <StatusCard title={DEFAULT_TITLE} loading={q.isLoading} error={q.isError} empty />;
  }

  const label = (b: Battery) =>
    b.name ?? (batteries.length === 1 ? DEFAULT_TITLE : `Battery ${b.id}`);
  return (
    <>
      {batteries.map((b) => {
        const shared = batteries.filter((other) => label(other) === label(b)).length > 1;
        const title = shared ? `${label(b)} (${nodeName(b.node_id)}, ${b.id})` : label(b);
        return <BatteryCard battery={b} title={title} key={`${b.node_id}/${b.id}`} />;
      })}
    </>
  );
}
