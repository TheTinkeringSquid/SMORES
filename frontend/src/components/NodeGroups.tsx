import type { ReactNode } from "react";
import { useNodeName } from "../api";
import type { DeviceReading } from "../types";

interface Props<T> {
  devices: T[];
  children: (group: T[]) => ReactNode;
}

/** Renders a card's devices grouped by the node that reported them. Two nodes
 * can use the same tank name or wheel position, so each group is labeled; with
 * a single node the labels are left out and the card looks as it always has. */
export function NodeGroups<T extends DeviceReading>({ devices, children }: Props<T>) {
  const nodeName = useNodeName();
  const nodeIds = [...new Set(devices.map((d) => d.node_id))];
  if (nodeIds.length <= 1) return <>{children(devices)}</>;

  return (
    <>
      {nodeIds.map((id) => {
        const group = devices.filter((d) => d.node_id === id);
        return (
          <div className="node-group" key={id}>
            <div className="node-group__head">
              <span>{nodeName(id)}</span>
              {group[0].stale && <span className="tag tag--warn">stale</span>}
            </div>
            {children(group)}
          </div>
        );
      })}
    </>
  );
}
