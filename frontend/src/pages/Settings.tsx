import { ageNow, useApi, useNodes, useTicker } from "../api";
import type { AppConfig } from "../types";
import { fmt, formatAge, kpaToPsi, livenessDot } from "../format";

/** Read-only view of the effective config (system name, alert thresholds) and
 *  the node registry from /nodes: declared nodes plus any undeclared ones. */
export function Settings() {
  const cfg = useApi<AppConfig>("config", "/config");
  const reg = useNodes();
  const now = useTicker();
  const c = cfg.data;
  const nodes = reg.data?.nodes ?? [];
  const fetchedAt = reg.data?.fetchedAt ?? now;

  return (
    <div className="settings">
      {cfg.isError && (
        <div className="banner banner--err">Backend unreachable — config unavailable.</div>
      )}

      <section className="card">
        <header className="card__head">
          <h2>System</h2>
        </header>
        <div className="card__body">
          {c ? (
            <ul className="kvlist">
              <li>
                <span>Name</span>
                <span>{c.system_name}</span>
              </li>
            </ul>
          ) : (
            <p className="muted">Loading…</p>
          )}
        </div>
      </section>

      <section className="card">
        <header className="card__head">
          <h2>Alert thresholds</h2>
        </header>
        <div className="card__body">
          {c ? (
            <ul className="kvlist">
              <li>
                <span>Low battery SOC</span>
                <span>&lt; {fmt(c.thresholds.low_soc_percent, 0)}%</span>
              </li>
              <li>
                <span>High gray/black tank</span>
                <span>&gt; {fmt(c.thresholds.high_tank_percent, 0)}%</span>
              </li>
              <li>
                <span>Low tire pressure</span>
                <span>
                  &lt; {fmt(c.thresholds.low_pressure_kpa, 0)} kPa (
                  {fmt(kpaToPsi(c.thresholds.low_pressure_kpa), 0)} psi)
                </span>
              </li>
            </ul>
          ) : (
            <p className="muted">Loading…</p>
          )}
        </div>
      </section>

      <section className="card settings__nodes">
        <header className="card__head">
          <h2>Node registry</h2>
        </header>
        <div className="card__body">
          {nodes.length > 0 ? (
            <table className="ntable">
              <thead>
                <tr>
                  <th aria-label="liveness" />
                  <th>Node</th>
                  <th>Subsystems</th>
                  <th>Stale after</th>
                  <th>Firmware</th>
                  <th>Last seen</th>
                </tr>
              </thead>
              <tbody>
                {nodes.map((n) => (
                  <tr key={n.node_id}>
                    <td>
                      <span className={`dot ${livenessDot(n.liveness)}`} title={n.liveness} />
                    </td>
                    <td>
                      <div>
                        {n.name ?? n.node_id}
                        {!n.declared && <span className="tag tag--warn"> undeclared</span>}
                      </div>
                      <div className="muted small">{n.node_id}</div>
                    </td>
                    <td>{n.subsystems.join(", ")}</td>
                    <td>{n.stale_after_seconds}s</td>
                    <td>{n.firmware_version ?? "—"}</td>
                    <td>
                      {n.liveness === "waiting" ? "waiting" : formatAge(ageNow(n, fetchedAt, now))}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            <p className="muted">
              {reg.isLoading ? "Loading…" : "No nodes declared or seen yet (add some in smores.toml)."}
            </p>
          )}
        </div>
      </section>
    </div>
  );
}
