// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Home Assistant MQTT discovery + state publishing. Topic layout matches
// the established layout so existing HA setups keep
// working: <prefix>/<field...> for state, <discovery>/<comp>/<id>/<obj>/config
// for discovery.

use crate::mqtt::Client;
use crate::telemetry::State;

/// The externally meaningful mode: distinguishes the two Cost-optimizer
/// planners ("quick" = greedy, "optimal" = DP) from the plain modes, so a
/// controller can tell when the box plans for itself and keep its hands off.
/// `auto` and the manual modes pass through unchanged.
pub fn mode_label(st: &State) -> String {
    match st.policy.mode.as_str() {
        "optimize" => match st.policy.planner.as_str() {
            "dp" => "optimal".to_string(),
            _ => "quick".to_string(),
        },
        other => other.to_string(),
    }
}

/// Last retained `policy/mode` published per base topic, so the retained
/// update is sent only on change (not on every telemetry tick).
static LAST_MODE: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn publish_mode_retained(c: &Client, base: &str, st: &State) {
    if st.policy.mode.is_empty() {
        return;
    }
    let label = mode_label(st);
    let changed = {
        let mut g = LAST_MODE.lock().unwrap();
        match g.iter_mut().find(|(b, _)| b == base) {
            Some(entry) if entry.1 == label => false,
            Some(entry) => {
                entry.1 = label.clone();
                true
            }
            None => {
                g.push((base.to_string(), label.clone()));
                true
            }
        }
    };
    if changed {
        c.publish_retained(&format!("{base}/policy/mode"), label.as_bytes());
    }
}

pub fn publish_state(
    c: &Client,
    base: &str,
    st: &State,
    policy: &crate::config::PolicyConfig,
    ev_cfg: &crate::config::EvConfig,
) {
    let base = base.trim_end_matches('/');
    publish_mode_retained(c, base, st);
    let base = base.trim_end_matches('/');
    let p = |t: &str, v: serde_json::Value| {
        if let Ok(b) = serde_json::to_vec(&v) {
            c.publish(&format!("{base}/{t}"), &b, 0);
        }
    };
    // The settings and override table, so an external controller can read
    // back what it wrote (the number/select entities' stat_t topics live
    // here too).
    p("policy/reserve_percent", policy.reserve_percent.into());
    p("policy/charge_limit_w", policy.charge_limit_w.into());
    p("policy/discharge_limit_w", policy.discharge_limit_w.into());
    p("policy/grid_limit_w", policy.grid_limit_w.into());
    p("policy/fuse_limit_a", policy.fuse_limit_a.into());
    p("policy/override_default", policy.override_default.into());
    p(
        "policy/override",
        serde_json::json!({
            "slots": policy.override_slots,
            "repeat": policy.override_repeat,
            "until": policy.override_until,
            "high": policy.override_high,
            "low": policy.override_low,
        }),
    );
    if let Some(v) = optimizer_values(st) {
        for (t, val) in v {
            if t == "sleep/sleeping" {
                let raw = if st.sleep.sleeping {
                    b"ON".as_slice()
                } else {
                    b"OFF".as_slice()
                };
                c.publish(&format!("{base}/{t}"), raw, 0);
            } else {
                p(t.as_str(), val);
            }
        }
    }
    let (grid_net, grid_imp, grid_exp) = if st.meter.available && st.grid.source != "meter" {
        (st.meter.net_w, st.meter.import_w, st.meter.export_w)
    } else {
        (st.grid.net_w, st.grid.import_w, st.grid.export_w)
    };
    p("grid/net_w", grid_net.into());
    p("grid/import_w", grid_imp.into());
    p("grid/export_w", grid_exp.into());
    p("battery/soc_percent", st.battery.soc_percent.into());
    p("battery/power_w", st.battery.power_w.into());
    p("battery/voltage_v", st.battery.voltage_v.into());
    p("battery/current_a", st.battery.current_a.into());
    p("battery/temp_c", st.battery.temp_c.into());
    p("battery/soh_percent", st.battery.soh_percent.into());
    p("battery/remaining_wh", st.battery.remaining_wh.into());
    p("battery/charge_blocked", st.battery.charge_blocked.into());
    p("pv/power_w", st.pv.power_w.into());
    p("load/net_w", st.load.net_w.into());
    if st.prices.enabled || !st.prices.today.is_empty() {
        p("prices/area", st.prices.area.clone().into());
        p("prices/currency", st.prices.currency.clone().into());
        p("prices/today", st.prices.today.clone().into());
        if let Some(v) = st.prices.today_mean_eur_mwh {
            p("prices/today_mean_eur_kwh", (v / 1000.0).into());
        }
        if let Some(v) = st.prices.tomorrow_mean_eur_mwh {
            p("prices/tomorrow_mean_eur_kwh", (v / 1000.0).into());
        }
        if let Some(next) = st.prices.next_slots.first() {
            p("prices/next_eur_kwh", next.eur_kwh.into());
            p("prices/next_at", next.local_hhmm.clone().into());
        }
    }
    if st.policy.mode == "optimize" {
        p("plan/now_intent", format!("{:?}", st.policy.plan.now_intent).to_lowercase().into());
        p("plan/now_power_w", st.policy.plan.now_power_w.into());
        p("plan/est_saving_eur", st.policy.plan.est_saving_eur.into());
        p("plan/reason", st.policy.reason.clone().into());
    }
    if st.meter.available {
        p("grid/import_today_kwh", st.meter.import_kwh.into());
        p("grid/export_today_kwh", st.meter.export_kwh.into());
        p("meter/current_l1_a", st.meter.current_a[0].into());
        p("meter/current_l2_a", st.meter.current_a[1].into());
        p("meter/current_l3_a", st.meter.current_a[2].into());
        p("meter/day", st.meter.day.clone().into());
    }
    if st.solar.enabled {
        p("solar/current_w", st.solar.current_w.into());
        p("solar/peak_w", st.solar.peak_w.into());
        p("solar/today_kwh", st.solar.today_kwh.into());
        p("solar/kwp", st.solar.kwp.into());
    }
    for inv in &st.inverters {
        p(&format!("inverter/{}/power_w", inv.index), inv.power_w.into());
        p(
            &format!("inverter/{}/frequency_hz", inv.index),
            inv.frequency_hz.into(),
        );
        p(&format!("inverter/{}/running", inv.index), inv.running.into());
    }
    for pack in &st.can.batteries {
        if pack.temp_min_c.is_finite() && pack.temp_max_c.is_finite() && pack.temp_max_c > 0.0 {
            let temp_c = ((pack.temp_min_c + pack.temp_max_c) / 2.0 * 10.0).round() / 10.0;
            p(
                &format!("pack/{}_{}/temp_c", pack.cabinet, pack.position),
                temp_c.into(),
            );
        }
    }
    // Built-in EV charger telemetry & settings (Fas 3–5).
    c.publish(
        &format!("{base}/ev/enabled"),
        if ev_cfg.enabled { b"ON" } else { b"OFF" },
        0,
    );
    let ev_mode = if ev_cfg.mode.is_empty() { "off" } else { ev_cfg.mode.as_str() };
    c.publish(&format!("{base}/ev/mode"), ev_mode.as_bytes(), 0);
    p("ev/max_current_a", ev_cfg.max_current_a.into());
    p("ev/power_w", st.ev.power_w.into());
    let ev_status = if st.ev.status.is_empty() { "offline" } else { st.ev.status.as_str() };
    c.publish(&format!("{base}/ev/status"), ev_status.as_bytes(), 0);
    let ev_max_i = st
        .ev
        .current_a
        .iter()
        .copied()
        .fold(0.0f64, f64::max);
    p("ev/current_a", ((ev_max_i * 100.0).round() / 100.0).into());
    p("ev/relay_temp_c", st.ev.relay_temp_c.into());
    p("ev/target_ampere", st.ev.target_ampere.into());
    p("ev/cp_status", st.ev.cp_status.into());
    // MCU sysfs snapshot (raw; encoding still being validated).
    if st.mcu.present {
        for (i, v) in st.mcu.inverter.iter().enumerate() {
            p(&format!("mcu/inverter_{i}"), v.clone().into());
        }
        p("mcu/mcu_status", st.mcu.mcu_status.clone().into());
        p("mcu/con_power", st.mcu.con_power.clone().into());
        for (k, v) in &st.mcu.extra {
            p(&format!("mcu/{k}"), v.clone().into());
        }
    }
}

/// Retained availability flag plus the role marker. Kept separate from the
/// configs so they are published even when Home Assistant discovery is off.
/// An external controller can require `<base>/role` before steering (and the
/// discovery device's sw_version); the availability last will takes the
/// retained role offline with the publisher, so a stale role cannot mislead.
pub fn publish_availability(c: &Client, base: &str, role: &str) {
    let base = base.trim_end_matches('/');
    c.publish_retained(&format!("{base}/status"), b"online");
    c.publish_retained(&format!("{base}/role"), role.as_bytes());
}

/// The policy engine's and write controller's own topics: what was decided,
/// and what happened when it was applied. Empty (nothing published) while the
/// engine has never ticked, so an installation without policy keeps its entity
/// set unchanged.
pub fn optimizer_values(st: &State) -> Option<Vec<(String, serde_json::Value)>> {
    if st.policy.mode.is_empty() {
        return None;
    }
    Some(vec![
        ("policy/mode".into(), mode_label(st).into()),
        ("policy/setpoint_w".into(), st.policy.setpoint_w.into()),
        ("policy/reason".into(), st.policy.reason.clone().into()),
        (
            "control/writes_enabled".into(),
            if st.control.writes_enabled {
                serde_json::Value::String("on".into())
            } else {
                serde_json::Value::String("off".into())
            },
        ),
        ("control/write_count".into(), st.control.write_count.into()),
        (
            "control/last_result".into(),
            st.control.last_result.clone().into(),
        ),
        (
            "sleep/sleeping".into(),
            if st.sleep.sleeping {
                serde_json::Value::String("on".into())
            } else {
                serde_json::Value::String("off".into())
            },
        ),
        (
            "policy/status".into(),
            serde_json::json!({
                "mode": mode_label(st),
                "planner": st.policy.planner,
                "setpoint_w": st.policy.setpoint_w,
                "reason": st.policy.reason,
                "plan_slots": st.policy.plan.slots.len(),
                "plan_now_intent": format!("{:?}", st.policy.plan.now_intent),
                "plan_now_w": st.policy.plan.now_power_w,
                "plan_est_saving_eur": st.policy.plan.est_saving_eur,
                "writes_enabled": st.control.writes_enabled,
                "write_count": st.control.write_count,
                "last_result": st.control.last_result,
                "sleeping": st.sleep.sleeping,
            }),
        ),
    ])
}

pub fn publish_discovery(
    c: &Client,
    prefix: &str,
    device_id: &str,
    device_name: &str,
    st: &State,
    base: &str,
    uniq_prefix: &str,
) -> usize {
    let base = base.trim_end_matches('/');
    let dev = serde_json::json!({
        "ids": [device_id],
        "name": device_name,
        "mf": "Emaldo (community Rust driver)",
        "sw_version": env!("CARGO_PKG_VERSION"),
    });
    let mut ents: Vec<(String, serde_json::Value)> = Vec::new();
    let mut add = |comp: &str, object_id: &str, name: &str, extra: serde_json::Value| {
        let mut obj = serde_json::json!({
            "name": name,
            "uniq_id": uniq_id(uniq_prefix, device_id, object_id),
            "avty_t": format!("{base}/status"),
            "dev": dev,
        });
        if let (Some(o), Some(e)) = (obj.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        ents.push((
            format!("{prefix}/{comp}/{device_id}/{object_id}/config"),
            obj,
        ));
    };
    add("sensor", "grid_net_power", "Grid net power", serde_json::json!({
        "stat_t": format!("{base}/grid/net_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}));
    if !st.policy.mode.is_empty() {
        add("sensor", "optimizer", "Optimizer", serde_json::json!({
            "stat_t": format!("{base}/policy/mode"),
            "json_attributes_topic": format!("{base}/policy/status"),
            "json_attributes": [
                "mode",
                "setpoint_w",
                "reason",
                "plan_slots",
                "plan_now_intent",
                "plan_now_w",
                "plan_est_saving_eur",
                "writes_enabled",
                "write_count",
                "last_result",
                "sleeping"
            ],
        }));
        add("binary_sensor", "inverter_sleep", "Inverter sleep", serde_json::json!({
            "stat_t": format!("{base}/sleep/sleeping"),
            "pl_on": "ON",
            "pl_off": "OFF",
            "icon": "mdi:sleep"}));
    }
    // ---- Controls (HA writes to cmd_t, the bridge dispatches) -------------
    // Each takes the JSON object the command wants, e.g. {"percent": 20} or
    // {"mode": "auto"}; HA sends the templated payload from the dashboard.
    add("number", "reserve_percent", "Reserve SOC", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_reserve"),
        "stat_t": format!("{base}/policy/reserve_percent"),
        "unit_of_meas": "%", "min": 0, "max": 100, "step": 1,
        "mode": "box", "entity_category": "config"}));
    add("number", "charge_limit", "Max charge power", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_charge_limit"),
        "stat_t": format!("{base}/policy/charge_limit_w"),
        "unit_of_meas": "W", "min": 0, "max": 10800, "step": 50,
        "mode": "box", "entity_category": "config"}));
    add("number", "discharge_limit", "Max discharge power", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_discharge_limit"),
        "stat_t": format!("{base}/policy/discharge_limit_w"),
        "unit_of_meas": "W", "min": 0, "max": 10800, "step": 50,
        "mode": "box", "entity_category": "config"}));
    add("number", "grid_limit", "Grid limit", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_grid_limit"),
        "stat_t": format!("{base}/policy/grid_limit_w"),
        "unit_of_meas": "W", "min": 0, "max": 20000, "step": 100,
        "mode": "box", "entity_category": "config"}));
    add("number", "fuse_limit", "Main fuse limit", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_fuse_limit"),
        "stat_t": format!("{base}/policy/fuse_limit_a"),
        "unit_of_meas": "A", "min": 0, "max": 63, "step": 0.5,
        "mode": "box", "entity_category": "config", "icon": "mdi:fuse"}));
    add("select", "work_mode", "Work mode", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_mode"),
        "stat_t": format!("{base}/policy/mode"),
        "options": ["auto", "quick", "optimal", "idle", "charge", "discharge"],
        "entity_category": "config"}));
    // ---- Built-in EV charger (Fas 5) --------------------------------------
    add("switch", "ev_enabled", "EV charger enabled", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_ev_enabled"),
        "stat_t": format!("{base}/ev/enabled"),
        "pl_on": "ON",
        "pl_off": "OFF",
        "icon": "mdi:ev-station"}));
    add("select", "ev_mode", "EV mode", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_ev_mode"),
        "stat_t": format!("{base}/ev/mode"),
        "options": ["off", "now", "schedule", "solar"],
        "icon": "mdi:car-electric"}));
    add("number", "ev_max_current", "EV max current", serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_ev_max_current"),
        "stat_t": format!("{base}/ev/max_current_a"),
        "unit_of_meas": "A", "min": 6, "max": 16, "step": 1,
        "mode": "box", "icon": "mdi:current-ac"}));
    add("sensor", "ev_power", "EV power", serde_json::json!({
        "stat_t": format!("{base}/ev/power_w"),
        "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement",
        "icon": "mdi:ev-station"}));
    add("sensor", "ev_state", "EV state", serde_json::json!({
        "stat_t": format!("{base}/ev/status"),
        "icon": "mdi:ev-plug-type2"}));
    add("sensor", "ev_current", "EV current", serde_json::json!({
        "stat_t": format!("{base}/ev/current_a"),
        "unit_of_meas": "A", "dev_cla": "current", "stat_cla": "measurement"}));
    add("sensor", "ev_relay_temp", "EV relay temperature", serde_json::json!({
        "stat_t": format!("{base}/ev/relay_temp_c"),
        "unit_of_meas": "°C", "dev_cla": "temperature", "stat_cla": "measurement"}));
    add("sensor", "battery_soc", "Battery SOC", serde_json::json!({
        "stat_t": format!("{base}/battery/soc_percent"), "unit_of_meas": "%", "dev_cla": "battery"}));
    add("sensor", "battery_power", "Battery power", serde_json::json!({
        "stat_t": format!("{base}/battery/power_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}));
    add("sensor", "battery_temp", "Battery temperature", serde_json::json!({
        "stat_t": format!("{base}/battery/temp_c"), "unit_of_meas": "°C", "dev_cla": "temperature", "stat_cla": "measurement"}));
    add("sensor", "pv_power", "PV power", serde_json::json!({
        "stat_t": format!("{base}/pv/power_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}));
    add("sensor", "load_net_power", "Load net power", serde_json::json!({
        "stat_t": format!("{base}/load/net_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}));
    if st.prices.enabled || !st.prices.today.is_empty() {
        let cur = if st.prices.currency.is_empty() {
            "EUR"
        } else {
            st.prices.currency.as_str()
        };
        let unit = format!("{cur}/kWh");
        add("sensor", "price_today_mean", "Price today (mean)", serde_json::json!({
            "stat_t": format!("{base}/prices/today_mean_eur_kwh"),
            "unit_of_meas": unit, "dev_cla": "monetary", "stat_cla": "measurement",
            "icon": "mdi:currency-eur"}));
        add("sensor", "price_tomorrow_mean", "Price tomorrow (mean)", serde_json::json!({
            "stat_t": format!("{base}/prices/tomorrow_mean_eur_kwh"),
            "unit_of_meas": unit, "dev_cla": "monetary", "stat_cla": "measurement",
            "icon": "mdi:currency-eur"}));
        add("sensor", "price_next", "Spot price (current slot)", serde_json::json!({
            "stat_t": format!("{base}/prices/next_eur_kwh"),
            "unit_of_meas": unit, "dev_cla": "monetary", "stat_cla": "measurement",
            "icon": "mdi:flash"}));
    }
    if st.policy.mode == "optimize" {
        let cur = if st.prices.currency.is_empty() {
            "EUR"
        } else {
            st.prices.currency.as_str()
        };
        add("sensor", "plan_power", "Optimizer setpoint", serde_json::json!({
            "stat_t": format!("{base}/plan/now_power_w"), "unit_of_meas": "W",
            "dev_cla": "power", "stat_cla": "measurement", "icon": "mdi:battery-sync"}));
        add("sensor", "plan_intent", "Optimizer intent", serde_json::json!({
            "stat_t": format!("{base}/plan/now_intent"), "icon": "mdi:state-machine"}));
        add("sensor", "plan_est_saving", "Optimizer est. saving", serde_json::json!({
            "stat_t": format!("{base}/plan/est_saving_eur"), "unit_of_meas": cur,
            "dev_cla": "monetary", "stat_cla": "measurement", "icon": "mdi:cash-plus"}));
    }
    if st.meter.available {
        add("sensor", "grid_import_today", "Grid import today", serde_json::json!({
            "stat_t": format!("{base}/grid/import_today_kwh"), "unit_of_meas": "kWh",
            "dev_cla": "energy", "stat_cla": "total_increasing", "icon": "mdi:transmission-tower-import"}));
        add("sensor", "grid_export_today", "Grid export today", serde_json::json!({
            "stat_t": format!("{base}/grid/export_today_kwh"), "unit_of_meas": "kWh",
            "dev_cla": "energy", "stat_cla": "total_increasing", "icon": "mdi:transmission-tower-export"}));
        for (idx, phase) in [(1, "l1"), (2, "l2"), (3, "l3")] {
            add("sensor", &format!("grid_current_{phase}"), &format!("Grid current L{idx}"), serde_json::json!({
                "stat_t": format!("{base}/meter/current_{phase}_a"), "unit_of_meas": "A",
                "dev_cla": "current", "stat_cla": "measurement", "icon": "mdi:current-ac"}));
        }
    }
    if st.solar.enabled {
        add("sensor", "solar_forecast_now", "PV forecast (next hour)", serde_json::json!({
            "stat_t": format!("{base}/solar/current_w"), "unit_of_meas": "W",
            "dev_cla": "power", "stat_cla": "measurement", "icon": "mdi:solar-power"}));
        add("sensor", "solar_forecast_peak", "PV forecast peak", serde_json::json!({
            "stat_t": format!("{base}/solar/peak_w"), "unit_of_meas": "W",
            "dev_cla": "power", "stat_cla": "measurement", "icon": "mdi:solar-power"}));
        add("sensor", "solar_forecast_today", "PV forecast today", serde_json::json!({
            "stat_t": format!("{base}/solar/today_kwh"), "unit_of_meas": "kWh",
            "dev_cla": "energy", "stat_cla": "total_increasing", "icon": "mdi:solar-power"}));
    }
    for inv in &st.inverters {
        add(
            "sensor",
            &format!("inverter_{}_power", inv.index),
            &format!("Inverter {} power", inv.index),
            serde_json::json!({
                "stat_t": format!("{base}/inverter/{}/power_w", inv.index),
                "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}),
        );
    }
    for pack in &st.can.batteries {
        add(
            "sensor",
            &format!("battery_pack_{}_{}_temp", pack.cabinet, pack.position),
            &format!("Battery pack {}.{} temperature", pack.cabinet, pack.position),
            serde_json::json!({
                "stat_t": format!("{base}/pack/{}_{}/temp_c", pack.cabinet, pack.position),
                "unit_of_meas": "°C",
                "dev_cla": "temperature",
                "stat_cla": "measurement",
                "icon": "mdi:thermometer",
            }),
        );
    }
    let mut n = 0usize;
    for (topic, obj) in ents {
        if let Ok(b) = serde_json::to_vec(&obj) {
            c.publish_retained(&topic, &b);
            n += 1;
        }
    }
    n
}

/// Home Assistant unique id for one entity. The prefix is configurable
/// ([`crate::config::MqttConfig::unique_prefix`]) because Home Assistant keeps
/// the unique ids of entities deleted in its UI and then ignores their discovery
/// configs; bumping the prefix is how an operator re-registers the device.
fn uniq_id(prefix: &str, device_id: &str, object_id: &str) -> String {
    format!("{prefix}:{device_id}:{object_id}")
}

#[cfg(test)]
mod tests {
    use super::{mode_label, optimizer_values, uniq_id};
    use crate::telemetry::State;

    #[test]
    fn mode_label_distinguishes_planners() {
        let mut st = State::default();
        st.policy.mode = "auto".into();
        assert_eq!(mode_label(&st), "auto");
        st.policy.mode = "optimize".into();
        st.policy.planner = "greedy".into();
        assert_eq!(mode_label(&st), "quick");
        st.policy.planner = "dp".into();
        assert_eq!(mode_label(&st), "optimal");
        st.policy.mode = "idle".into();
        assert_eq!(mode_label(&st), "idle");
    }

    #[test]
    fn unique_id_honours_the_configured_namespace() {
        assert_eq!(
            uniq_id("emaldo-local", "HMvTESTDEVICE1", "battery_soc"),
            "emaldo-local:HMvTESTDEVICE1:battery_soc"
        );
        assert_eq!(
            uniq_id("emaldo-local2", "HMvTESTDEVICE1", "battery_soc"),
            "emaldo-local2:HMvTESTDEVICE1:battery_soc"
        );
    }
    fn state_with_policy() -> State {
        let mut st = State::default();
        st.policy.mode = "optimize".into();
        st.policy.setpoint_w = -1200;
        st.policy.reason = "mode=optimize; soc=24.0%".into();
        st.policy.plan.slots = vec![crate::optimizer::PlanSlot::default(); 96];
        st.policy.plan.est_saving_eur = 1.75;
        st.control.writes_enabled = false;
        st.control.write_count = 0;
        st.control.last_result = "WOULD-WRITE override (96 slots): mode=optimize".into();
        st
    }

    /// An installation that never runs the policy engine must not gain entities.
    #[test]
    fn no_policy_means_no_optimizer_topics() {
        assert!(optimizer_values(&State::default()).is_none(), "engine never ticked");
    }

    #[test]
    fn the_optimizer_topics_carry_the_decision_and_the_write_result() {
        let mut stp = state_with_policy();
        stp.policy.planner = "dp".into();
        let vals = optimizer_values(&stp).expect("policy is on");
        let get = |t: &str| {
            vals.iter()
                .find(|(k, _)| k == t)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        // optimize + dp → "optimal" (quick = greedy). This is the mode a
        // controller reads to know the box is planning for itself.
        assert_eq!(get("policy/mode"), serde_json::json!("optimal"));
        assert_eq!(get("policy/setpoint_w"), serde_json::json!(-1200));
        assert_eq!(
            get("control/writes_enabled"),
            serde_json::json!("off"),
            "dry-run has to be visible as such"
        );
        let attrs = get("policy/status");
        assert_eq!(attrs["plan_slots"], serde_json::json!(96));
        assert_eq!(attrs["plan_est_saving_eur"], serde_json::json!(1.75));
        assert!(
            attrs["last_result"]
                .as_str()
                .unwrap_or_default()
                .starts_with("WOULD-WRITE"),
            "the dry-run note is the operator's evidence: {attrs}"
        );
    }
}
