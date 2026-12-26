import { useApi, useNodeName } from "../api";
import type { Alert, NodeView } from "../types";
import { relativeTime } from "../format";
import { StatusCard } from "./StatusCard";

export function AlertsCard() {
  const q = useApi<Alert[]>("alerts", "/alerts");
  const nodes = useApi<NodeView[]>("nodes", "/nodes").data ?? [];
  const nodeName = useNodeName();
  const alerts = q.data ?? [];

  // Name the node only when several report that subsystem, since the message
  // alone ("rear left tire...") would not say which one is meant.
  const origin = (a: Alert): string | null => {
    const { node_id, subsystem } = a;
    if (!node_id || !subsystem) return null;
    const peers = nodes.filter((n) => n.subsystems.includes(subsystem));
    return peers.length > 1 ? nodeName(node_id) : null;
  };
  return (
    <StatusCard
      title="Alerts"
      loading={q.isLoading}
      error={q.isError}
      empty={alerts.length === 0}
      emptyText="No active alerts"
    >
      <ul className="alerts">
        {alerts.map((a, i) => (
          <li className={`alert alert--${a.severity}`} key={a.id ?? `${a.code}-${i}`}>
            <span className="alert__code">{a.code}</span>
            <span className="alert__msg">
              {a.message}
              {origin(a) && <div className="muted small">{origin(a)}</div>}
            </span>
            <span className="alert__time">{relativeTime(a.timestamp)}</span>
          </li>
        ))}
      </ul>
    </StatusCard>
  );
}
