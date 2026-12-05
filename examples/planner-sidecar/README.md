# Example planner sidecar

A minimal, dependency-free reference for the **sidecar** integration tier of
the planner contract (see [`docs/PLANNER_PLUGINS.md`](../../docs/PLANNER_PLUGINS.md)).

It is an HTTP server that turns `PlannerInput` JSON into a `Plan` JSON, so a
model written in any language can plug into `local-control-for-emaldo` without
being compiled into the ARM binary.

## Protocol

```
POST /plan
  body:  PlannerInput  (JSON)   # see bridge/crates/planner-api/src/lib.rs
  200 :  Plan          (JSON)
```

The host posts one `PlannerInput` per replan (every 15 min and on new data),
validates the returned `Plan` (non-empty, time-ordered, within power limits),
and **falls back to its own greedy planner** on error, timeout, or invalid
output — so a broken sidecar can never drive the battery badly.

## Run

```sh
python3 examples/planner-sidecar/sidecar.py            # http://127.0.0.1:8099
```

Then set the planner id to the sidecar URL:

```toml
[policy.optimizer]
planner = "http://127.0.0.1:8099"
```

The Plan page's model selector will list it as “External (sidecar)” and the
48-hour preview works the same way as the built-in models.

## Try it by hand

```sh
curl -s http://127.0.0.1:8099/plan -H 'content-type: application/json' -d '{
  "prices": [[1000000,0.10,0.10],[1000900,0.10,0.10],[1001800,0.40,0.40],[1002700,0.40,0.40]],
  "pv": [], "load": [], "load_now_w": 400,
  "soc": 50, "capacity_wh": 15000,
  "reserve_percent": 20, "reserve_margin_percent": 3, "max_soc_percent": 95,
  "charge_limit_w": 3000, "discharge_limit_w": 3000,
  "round_trip_eff": 0.9, "min_spread": 0.03, "wear_eur_per_kwh": 0,
  "self_consumption_w": 0, "sell_from_battery": false,
  "forced_idle": [], "ev_slots": [], "now": 1000000, "slot_secs": 900,
  "sleep_min_slots": 0, "history": [],
  "estimated_from": null, "pv_raw": [], "site": null, "state_dir": null
}' | python3 -m json.tool
```

## Writing your own

1. Implement the same `POST /plan` (any language), or — for a Rust crate —
   `impl lce_planner_api::Planner for YourModel` and register it in
   `app/src/planners.rs` behind a cargo feature.
2. Keep the model **pure**: `PlannerInput -> Plan`, no hardware writes.
3. Respect the reserve floor and power limits (the host also checks these).
4. Keep any learned state in `state_dir` (private to your planner id, created
   by the host); never touch the host's `history.jsonl` or config. `history`
   carries what `history.jsonl` keeps, `pv_raw` the PV forecast before the
   host's calibration, `site` the location and PV strings, and
   `estimated_from` the first slot with an estimated price.
