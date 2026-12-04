#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Johannes Wilm
#
# Reference "sidecar" planner for local-control-for-emaldo.
#
# This is a tiny, dependency-free HTTP server that speaks the planner contract:
#
#   POST /plan   body = PlannerInput (JSON)   ->   Plan (JSON)
#
# Point the host at it with:  planner = "http://127.0.0.1:8099"
# (see docs/PLANNER_PLUGINS.md). The model below is deliberately naive — it
# charges in the cheapest slots and discharges in the priciest, respecting the
# reserve floor, limits and any forced-idle / EV slots — but it is a complete,
# working example you can copy into your own repo and replace.
#
# Run:
#   python3 examples/planner-sidecar/sidecar.py            # listens on :8099
#   python3 examples/planner-sidecar/sidecar.py --port 9000
#
# NOTE: this is a learning example, not a production controller. Your real
# model can call any APIs it likes here; the host validates the returned Plan
# and falls back to its own greedy planner if it is missing or invalid.

import argparse
import json
from http.server import BaseHTTPRequestHandler, HTTPServer


def plan(inp: dict) -> dict:
    prices = inp.get("prices", [])          # list of [start, import, export]
    pv = {t: w for t, w in inp.get("pv", [])}
    load_series = {t: w for t, w in inp.get("load", [])}
    load_now = float(inp.get("load_now_w", 0.0))

    soc = float(inp.get("soc", 50.0))
    cap = float(inp.get("capacity_wh", 15000.0))
    floor = (float(inp.get("reserve_percent", 20.0))
             + float(inp.get("reserve_margin_percent", 3.0))) / 100.0
    cap_hi = float(inp.get("max_soc_percent", 95.0)) / 100.0
    charge_w = float(inp.get("charge_limit_w", 3000.0))
    discharge_w = float(inp.get("discharge_limit_w", 3000.0))
    eta = max(0.5, min(1.0, float(input_float(inp.get("round_trip_eff", 0.9)))))
    min_spread = float(inp.get("min_spread", 0.0))
    sell = bool(inp.get("sell_from_battery", False))
    forced = set(inp.get("forced_idle", []))
    ev = set(inp.get("ev_slots", []))
    now = int(inp.get("now", 0))
    slot_secs = int(inp.get("slot_secs", 900))
    slot_h = slot_secs / 3600.0

    # Simple bars: charge below (mean - spread), discharge above (mean + spread).
    imps = [p[1] for p in prices] or [0.0]
    mean = sum(imps) / len(imps)
    cheap = mean - max(min_spread, 0.0)
    dear = mean + max(min_spread, 0.0)

    slots = []
    wh = cap * soc / 100.0
    lo = cap * floor
    hi = cap * cap_hi
    for start, imp, exp in prices:
        pv_w = float(pv.get(start, 0.0))
        load_w = float(load_series.get(start, load_now))
        w = 0.0
        intent = "idle"
        if start not in forced:
            if imp <= cheap and wh < hi:
                w = min(charge_w, (hi - wh) / slot_h / eta)
                intent = "self_use" if pv_w > load_w else "charge"
            elif imp >= dear and start not in ev and wh > lo:
                # Discharge: serve the house first; only export if allowed.
                house = max(0.0, load_w - pv_w)
                max_out = min(discharge_w, (wh - lo) / slot_h)
                if not sell:
                    max_out = min(max_out, house)
                if max_out > 0:
                    w = -max_out
                    intent = "discharge"
            if w == 0.0 and pv_w > load_w:
                intent = "self_use"
        # Apply to the pack model.
        if w > 0:
            wh = min(hi, wh + w * slot_h * eta)
        elif w < 0:
            wh = max(lo, wh + w * slot_h)
        slots.append({
            "start": start, "price": imp, "pv_w": pv_w, "intent": intent,
            "power_w": w, "estimated": False,
        })

    cur = next((s for s in slots if s["start"] <= now < s["start"] + slot_secs),
               slots[0] if slots else None)
    return {
        "slots": slots,
        "now_power_w": int(round(cur["power_w"])) if cur else 0,
        "now_intent": cur["intent"] if cur else "idle",
        "reason": "sidecar example: cheat/expensive bars around the day mean",
        "est_saving_eur": 0.0,
    }


def input_float(v):
    try:
        return float(v)
    except (TypeError, ValueError):
        return 0.9


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path.rstrip("/") not in ("/plan", ""):
            self.send_error(404)
            return
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n)
        try:
            inp = json.loads(body)
            out = plan(inp)
            data = json.dumps(out).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except Exception as e:  # noqa: BLE001 - report any failure to the host
            msg = json.dumps({"error": str(e)}).encode()
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(msg)))
            self.end_headers()
            self.wfile.write(msg)

    def log_message(self, fmt, *args):  # quieter default logging
        pass


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=8099)
    args = ap.parse_args()
    srv = HTTPServer((args.host, args.port), Handler)
    print(f"planner sidecar listening on http://{args.host}:{args.port}")
    srv.serve_forever()


if __name__ == "__main__":
    main()
