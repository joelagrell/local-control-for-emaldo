# Architecture decisions

Why the system is shaped the way it is. One entry per decision: context,
decision, consequences. Implementation detail belongs in the other docs;
this file records only the *why*.

## D1 — One binary, two roles (2026-11-26)

**Context.** The replacement software had two approaches: a *bridge* that
answers the vendor REST/E2E protocol locally so the stock Go app keeps
controlling the hardware without cloud egress, and a *driver* that controls
the hardware itself (Modbus/CAN/MCU/meter). The obvious structure looked
like a shared core crate plus two binaries.

**Decision.** Do **not** split the tree. Ship one static ARMv7 binary,
`emaldo-local`, running in one of two roles chosen by the leading command
word (`run|mode|certs|…` → bridge, `driver`/driver flags → driver):
`mode = "bridge"` or `mode = "driver"`. One config file, one web UI, one
telemetry model (`telemetry::State`), one MQTT publisher, one set of
systemd units.

**Consequences.**

- No cross-crate interface work as capabilities move — bridge-only modules
  (`api`, `relay`, `e2e`, `vendor`, `vpinner`, the `[vendor]` config
  section) retire one by one when the driver reaches parity, without
  touching a public interface.
- The bridge role keeps a self-contained stack (`bridge::config`,
  `bridge::state`) inside `app/src/bridge/`; what it learns over E2E is
  mapped into the shared `telemetry::State` for MQTT/HA and served from the
  shared web document.
- One process owns relay + UI + control writes, so panics stay *unwind*
  (never `abort`) and request handlers/long-lived threads run under
  `catch_unwind`.
- Role switching is one command (`mode set <bridge|driver>`, same code the
  UI button calls): back up vendor state, install/remove the egress pins,
  restart the affected units, print the exact rollback line.

**Status.** Fully landed. The merge plan that drove this (`docs/SINGLE_APP_PLAN.md`)
was removed after all milestones shipped; the bugs it recorded are in
`CHANGES.md`.
