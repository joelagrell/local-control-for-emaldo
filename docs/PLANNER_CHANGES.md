# Planner changes in the v0.33 fork (for the v0.11 fork to review)

The planner is `dp` (dynamic programming, `dp.rs`) in both forks; `policy.rs::compute_plan` builds its inputs. What changed in v0.33, and whether the v0.11 fork needs it:

| # | Change | Where | Needed in v0.11? |
|---|---|---|---|
| 1 | **Idle quarters inside a sleep run are 0 W, not a bleed-sized "Charge".** A rest slot that can sleep keeps the pack energy `j`, but the slot's setpoint was computed against `e_base = e_now - bleed`, so the difference (the measured bleed, e.g. 243 W) came out as a charge. Every idle quarter was planned "Charge 243 W" (the Plan tab showed charging on the day's top price), was never relabelled `Sleep`, and the policy wrote +243 W: the inverters stayed awake instead of sleeping. | `dp.rs` rest branch (`best_w = 0` when `can_sleep[k]`) | **No.** The v0.11 `dp.rs` has no `can_sleep`/`idle_cost_w` (added upstream later) and rests with `j_rest == index_of(e_base)`, so it does not show this. Only relevant if v0.11 ever takes upstream's sleep-aware DP. |
| 2 | **A rest slot under a trace of forecast PV is sleepable.** `can_sleep` only needs PV < 50 W, but the relabel pass required `Intent::Idle`; a 5 W forecast made the intent `SelfUse` and the slot never became `Sleep`. | `dp.rs` sleep pass (`eligible`) | No (same reason). |
| 3 | **A "discharge to N %" schedule override drains at the house pace unless selling is on.** The host covers the house in those slots (follower), but the plan simulated the full discharge limit (10.8 kW), emptied the pack on paper within a quarter and planned a recharge for a hole that never opens. Now `min(house load, limit)`; with `sell_from_battery` it stays full power. | `dp.rs` forced-code branch | **Check it.** v0.11's `dp.rs` has no `forced_code` at all (overrides are not simulated); if the plan ignores a daytime "discharge to 4 %" block it will over-plan the energy it can use there. |
| 4 | Host side of the same override: scheduled discharge (129..255) runs through the house follower when selling is off, not at a fixed `-discharge_limit` (earlier, commit `56e6384`). | `policy.rs::current_action` | v0.11 already follows the house in these slots (`discharge_follow_guarded`). |

## Live facts behind it (2026-12-21)
- Config: `planner = dp`, `min_spread_eur_kwh = 0.2`, `round_trip_eff = 0.93`, tariff markup 0.766 + 25 % VAT. Spot today 1.4-1.95 SEK/kWh, i.e. ~0.6 SEK/kWh spread after VAT.
- The DP also charges every awake quarter `idle_cost_w` (= `sleep.doze_pv_w`, 150 W) at the import price, so a 1 kW house discharge barely clears spread + losses. A low `min_spread_eur_kwh` (0.01 was tried) makes it discharge again.
- `policy/self_consumption_w` (the learned bleed EMA) was 243 W at the time; with `optimizer.self_consumption_w = 0` the EMA is used.
- Replay of the live data through the DP: `scratch/plan_snapshot_20261221_1345/` (before/after fix).

## Not planner, but found in the same pass
- **Derate fed back into the follower** (v0.33 only): `clamp_to(derated)` shrank the follower setpoint by the derate factor on every tick (a 2 % low-cell derate gave a +20 W/tick sawtooth). v0.11 has no `derate` module, so it is not affected; but the live config's `derate.cell_derate_high_mv` was 3300 mV, which derates an LFP pack (3.29 V at 70 % SoC) all the time: set to 3150.
- **Overview lost the EV node when the car was idle**: SSE state frames carried no `devices`, so the page took "no EV" from every frame. Check `handle_sse` in the v0.11 `web.rs`.
