# S.M.O.R.E.S.

The onboard hub for an RV or van: **Nodes** report on the rig's **Subsystems**, and the hub tracks their latest state, **Liveness**, and alerts with no cloud service.

## Nodes and subsystems

**Node**:
A device on the rig that reports on one or more **Subsystems**.
_Avoid_: device, sensor, client

**Subsystem**:
A category of rig equipment a **Node** reports on, such as battery, tanks, or TPMS.
_Avoid_: system, module

**Node registry**:
The **Declared nodes** plus every **Undeclared node** heard from since startup, each with its **Liveness**.
_Avoid_: node list, device table

**Declared node**:
A **Node** listed in the hub's configuration, with its own **Stale window**.

**Undeclared node**:
A **Node** that reports without being declared; it gets the default **Stale window**.
_Avoid_: unknown node, rogue node

## Liveness

**Sign of life**:
A telemetry or health message from a **Node**, except a health message whose **Self-reported status** is offline. Alerts are never a **Sign of life**.
_Avoid_: heartbeat, ping

**Received time**:
When the hub received a message. The only time that counts for **Liveness** and **Stale readings**.
_Avoid_: seen time

**Reported time**:
The time a **Node** writes into its message: when it says the reading was taken. Shown to people, never used for **Liveness**.
_Avoid_: node time, timestamp (ambiguous)

**Stale window**:
How long a **Node** may go without a **Sign of life** before it is **Offline**.
_Avoid_: timeout, TTL

**Liveness**:
Whether a **Node** is **Waiting**, **Online**, or **Offline**, as judged by the hub.
_Avoid_: status, health (both collide with **Self-reported status**)

**Waiting**:
The **Liveness** of a **Declared node** that has sent no **Sign of life** since startup and is still inside its **Stale window**.

**Online**:
The **Liveness** of a **Node** whose last **Sign of life** is inside its **Stale window**.

**Offline**:
The **Liveness** of a **Node** with no **Sign of life** inside its **Stale window**, or one that reported itself offline after its last **Sign of life**.

**Self-reported status**:
The status a **Node** puts in its own health message. Only an offline status affects **Liveness**.

**Stale reading**:
A **Subsystem** reading whose **Received time** is older than its **Node's** **Stale window**, even while the **Node** is **Online**.
