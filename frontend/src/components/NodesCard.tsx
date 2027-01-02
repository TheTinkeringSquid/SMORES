import { ageNow, useNodes, useTicker } from "../api";
import { formatAge, livenessDot } from "../format";
import { StatusCard } from "./StatusCard";

export function NodesCard() {
  const q = useNodes();
  const now = useTicker();
  const nodes = q.data?.nodes ?? [];
  const fetchedAt = q.data?.fetchedAt ?? now;
  return (
    <StatusCard
      title="Nodes"
      loading={q.isLoading}
      error={q.isError}
      empty={nodes.length === 0}
      emptyText="No nodes declared or seen yet"
    >
      <ul className="nodes">
        {nodes.map((n) => (
          <li className="node" key={n.node_id}>
            <span className={`dot ${livenessDot(n.liveness)}`} title={n.liveness} />
            <span className="node__id">{n.node_id}</span>
            <span className="node__subs">{n.subsystems.join(", ")}</span>
            <span className="node__time">
              {n.liveness === "waiting" ? "waiting" : formatAge(ageNow(n, fetchedAt, now))}
            </span>
          </li>
        ))}
      </ul>
    </StatusCard>
  );
}
