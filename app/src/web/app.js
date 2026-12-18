// local-control-for-emaldo operator UI. One page for both roles: the backend says what it
// is (`api/role`) and the panes marked data-pane=bridge|driver appear only for
// the role that can actually serve them. No external assets.
"use strict";

const H = { "content-type": "application/json", "x-emaldo-local": "1" };
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));

let ROLE = "";
let snap = null;
let es = null;
let timer = null;
let HIST = [];
const app = {};
let CFG = null;

// ---------------------------------------------------------------- plumbing

/// Raw fetch for both APIs: bridge answers `{ok}`, driver answers the object
/// itself, so the shape is decided by the caller.
async function get(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: H, body: JSON.stringify(body) };
  return fetch(path, opt);
}

/// JSON call with the status kept; never throws on auth so both roles can
/// send the user to the sign-in card.
async function call(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: H, body: JSON.stringify(body) };
  const r = await fetch(path, opt);
  let j = null;
  try { j = await r.json(); } catch (e) { j = null; }
  return { status: r.status, ok: r.ok, j };
}

function msg(id, text, cls) {
  const e = $(id);
  if (!e) return;
  e.textContent = text;
  e.className = "small " + (cls || "muted");
}

function kv(pairs) {
  return pairs.filter((p) => p[1] !== undefined && p[1] !== null)
    .map(([k, v]) => `<div class="kv"><span>${esc(k)}</span><b>${esc(v)}</b></div>`).join("");
}

function kw(w) {
  if (w === undefined || w === null) return "–";
  const a = Math.abs(w);
  return (a >= 1000 ? (w / 1000).toFixed(2) + " kW" : Math.round(w) + " W");
}
function fmtkW(w) {
  if (w === undefined || w === null) return "–";
  const k = w / 1000;
  return (k >= 0 ? "" : "−") + Math.abs(k).toFixed(2) + " kW";
}
function fmtW(w) { return (w === undefined || w === null) ? "–" : Math.round(w) + " W"; }
function ago(ts, now) {
  if (!ts) return "never";
  const d = now - ts;
  return d < 60 ? d + " s ago" : Math.round(d / 60) + " min ago";
}

// ---------------------------------------------------------------- hero

function setArc(id, active, rev) {
  const el = document.getElementById(id);
  if (el) {
    el.classList.toggle("active", !!active);
    // Arcs are drawn node -> centre; `rev` flips the animation for the
    // flows that can run the other way (battery charging, grid export).
    el.classList.toggle("rev", !!active && !!rev);
  }
}

/// Drive the flow diagram. Same element ids as the original driver page:
/// v_pv / v_grid / v_bat / v_load / v_soc, bat_fill, soc_bar, s_meta.
function renderHero(pv, grid, bat, load, soc, meta, evW, evSub) {
  if (!$("v_pv")) return;
  const f = (w) => (w === undefined || w === null ? "–" : fmtkW(w));
  $("v_pv").textContent = f(pv);
  $("v_grid").textContent = f(grid);
  $("v_bat").textContent = f(bat);
  $("v_load").textContent = f(load);
  if ($("v_ev")) $("v_ev").textContent = f(evW || 0);
  if ($("v_ev_sub")) $("v_ev_sub").textContent = evSub || "idle";
  $("v_soc").textContent = soc == null ? "–" : soc.toFixed(0) + " % charged";
  $("v_bat").setAttribute("class", "node-val " + (bat > 50 ? "charge" : bat < -50 ? "draw" : "node-val"));

  const top = 152, bot = 208, h = bot - top;
  const frac = Math.max(0, Math.min(1, (soc || 0) / 100));
  $("bat_fill").setAttribute("y", String(bot - h * frac));
  $("bat_fill").setAttribute("height", String(Math.max(0, h * frac)));
  const bar = $("soc_bar");
  if (bar) bar.style.width = Math.max(0, Math.min(100, soc || 0)) + "%";

  setArc("a_pv", pv > 20);
  // grid > 0 = import (grid -> centre, as drawn); grid < 0 = export (reverse).
  setArc("a_grid", Math.abs(grid) > 20, grid < 0);
  // bat > 0 = charging (centre -> battery, reversed); bat < 0 = discharging.
  setArc("a_bat", Math.abs(bat) > 20, bat > 0);
  setArc("a_ev", (evW || 0) > 20);
  setArc("a_load", load > 20);
  const m = $("s_meta");
  if (m) m.textContent = meta || "";
}

/// Collapsible device rows (the original page's tree look).
function treeGroup(title, inner, open) {
  return '<details class="dt-grp"' + (open === false ? "" : " open") + '><summary>' + esc(title) + "</summary>" + inner + "</details>";
}
function treeRow(k, v) {
  return '<div class="dt-row"><span class="dt-k">' + esc(k) + '</span><span class="dt-v">' + v + "</span></div>";
}

// Charts: 1:1 geometry so axis text is not stretched.
function chartWidth(svg, fb) { const w = svg && svg.clientWidth ? svg.clientWidth : fb; return Math.max(260, Math.round(w)); }
function chartHeight(svg, fb) { const h = svg && svg.clientHeight ? svg.clientHeight : fb; return Math.max(160, Math.round(h)); }
function setViewBox(svg, W, H) { if (svg) svg.setAttribute("viewBox", "0 0 " + W + " " + H); }
function fsChart(svg) {
  if (document.fullscreenElement) { document.exitFullscreen().catch(() => {}); return; }
  if (svg.requestFullscreen) {
    svg.requestFullscreen().then(() => {
      setTimeout(() => { if (svg.id === "histchart") renderHistory(); else refreshPlanView(); }, 120);
    }).catch(() => {});
  }
}
document.addEventListener("fullscreenchange", () => {
  if (!document.fullscreenElement) { renderHistory(); refreshPlanView(); }
});
window.addEventListener("resize", () => { renderHistory(); refreshPlanView(); });

function show(which) {
  ["setup", "login", "overview", "history", "plan", "schedule", "settings", "system", "logs"]
    .forEach((id) => { const e = $(id); if (e) e.hidden = id !== which; });
  const rs = $("role-state");
  if (rs) rs.textContent = ROLE ? "running: " + ROLE + " role" : "";
  $("nav").hidden = which === "setup" || which === "login";
  $("mode").hidden = which === "setup" || which === "login";
  // The footer (and its sign-out link) only belongs on the authenticated app,
  // not on the first-run setup or login cards.
  const appPane = which !== "setup" && which !== "login";
  const f = $("sitefoot");
  if (f) f.hidden = !appPane;
}

function applyRolePanes() {
  document.querySelectorAll("[data-pane]").forEach((e) => {
    // Nav buttons carry data-pane as a tab identifier, not a role marker;
    // their visibility is decided below.
    if (e.matches("nav button")) return;
    e.hidden = e.dataset.pane !== ROLE;
  });
  document.querySelectorAll("nav button[data-pane]").forEach((b) => {
    // Every tab exists in both roles except the raw log view, which reads
    // the bridge's log file.
    b.hidden = b.dataset.tab === "logs" && ROLE !== "bridge";
  });
}

// ---------------------------------------------------------------- auth

// The driver role stores one admin password; the bridge keeps a user map.
// The user name is whatever the operator typed - never a remembered value,
// which is how a form default silently overrode the input.

async function loadCreds() {
  // Shows/hides the user field and offers a default name; the submit path
  // reads the input itself.
  const field = $("cred-field");
  if (field) field.hidden = ROLE !== "bridge";
  if (ROLE !== "bridge") return;
  const r = await call("/api/v1/config");
  const names = ((r.j || {}).users) || [];
  const u = $("li_user");
  if (u && !u.value && Array.isArray(names) && names.length === 1) u.value = names[0];
}

async function boot() {
  const r = await call("/api/v1/role");
  const j = r.j || {};
  // The role decides which sign-in fields exist, so it is known before any
  // card is shown - otherwise the login card was rendered without a user
  // field and the submit fell back to a default name.
  ROLE = j.role || "";
  applyRolePanes();
  await loadCreds();
  if (j.setup_required) { show("setup"); return; }
  if (!j.authed) { show("login"); return; }
  startApp();
}

async function doSetup() {
  const body = {
    user: ROLE === "bridge" ? ($("su_user").value.trim() || "operator") : "admin",
    password: $("su_pw").value,
    device_name: $("su_name").value,
    broker_url: $("su_url").value,
  };
  const r = await call("/api/v1/setup", body);
  if (r.ok) { $("su_pw").value = ""; msg("su-msg", "created — log in"); show("login"); $("li_user").value = body.user; }
  else msg("su-msg", "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), "warn");
}

async function doLogin() {
  const user = ($("li_user") && $("li_user").value.trim()) || "admin";
  const r = await call("/api/v1/login", { user, password: $("li_pw").value });
  if (r.ok) { $("li_pw").value = ""; boot(); }
  else msg("li-msg", r.status === 401 ? "unknown user or wrong password" : ("log in failed: HTTP " + r.status), "warn");
}

async function doLogout() {
  await get("/api/v1/logout", {});
  if (es) { es.close(); es = null; }
  clearInterval(timer);
  timer = null;
  show("login");
}

async function startApp() {
  show("overview");
  document.querySelectorAll("nav button").forEach((x) => { if (x.id !== "adv-toggle") x.classList.toggle("on", x.dataset.tab === "overview"); });
  await loadStatus();
  startStream();
  loadHistory();
  loadEvents();
}

// ---------------------------------------------------------------- status

/// Both roles answer `/api/status`; the bridge wraps the vendor front's
/// snapshot, the driver answers its telemetry state directly.
async function loadStatus() {
  const r = await call("/api/v1/status");
  if (r.status === 401) { show("login"); return; }
  // The page renders the plan controls/values from the config; make sure it is
  // loaded even if Settings was never opened (a reload otherwise applied from
  // an empty document, wiping fields to their defaults).
  if (!CFG) loadConfig().then(() => { if (CFG) preselectPlan(); });
  if (!r.ok || !r.j) return;
  if (ROLE === "bridge") renderBridge(r.j);
  else { renderDriverState(r.j); }
  if (ROLE === "bridge") renderBridgeExtras(r.j);
}

function startStream() {
  if (es) es.close();
  es = new EventSource("/api/v1/stream");
  es.onmessage = (ev) => {
    let st = null;
    try { st = JSON.parse(ev.data); } catch (e) { return; }
    // A state frame is telemetry only; the vendor status snapshot is what
    // carries `telemetry` keyed by report. Rendering a state into the bridge
    // view blanked the battery card right after page load.
    if (st.kind === "state") {
      // State frames are telemetry; the bridge view is built from the status
      // snapshot, so refresh that (coalesced to one request per second).
      if (ROLE === "bridge") {
        const now = Date.now();
        if (!app.pendingStatus && now - (app.lastStatus || 0) > 1000) {
          app.pendingStatus = true;
          call("/api/v1/status").then((r) => {
            app.pendingStatus = false;
            app.lastStatus = Date.now();
            if (r.ok && r.j) { snap = r.j; renderBridge(r.j); }
          });
        }
      } else {
        renderDriverState(st);
      }
      return;
    }
    if (ROLE === "bridge") { snap = st; renderBridge(st); }
    else { renderDriverState(st); }
  };
  clearInterval(timer);
  timer = setInterval(() => { if (!es || es.readyState === 2) loadStatus(); }, 30000);
}

// ---------------------------------------------------------------- bridge

const MODE_NAME = { auto: "Auto", optimize: "Cost optimizer", idle: "Idle", charge: "Charge", discharge: "Discharge" };
const MODE_HELP = {
  "auto": "Auto — the battery just follows its own built-in behaviour; this software does not move energy based on electricity prices. Your charge/discharge limits, the reserve, and any schedule overrides still apply.",
  "optimize": "Cost optimizer — the software watches the electricity price (and the solar forecast), charges the battery when energy is cheap and powers the home from it when energy is expensive, to lower your bill. Your reserve and limits are always respected.",
  "idle": "Idle — battery held at 0 W (no charge, no discharge).",
  "charge": "Charge — charge at the charge limit (up to the max SOC), regardless of price.",
  "discharge": "Discharge — discharge at the discharge limit (down to the reserve), regardless of price.",
};
// The Plan selector combines the mode with the Cost Optimizer's model, so a
// user can compare the two planning methods side by side before applying.
// Values: "auto", "optimize:greedy", "optimize:dp", plus the manual modes
// (advanced only). Labels are written for laypeople.
const PLAN_OPTIONS_BASIC = [
  ["auto", "Auto"],
  ["optimize:greedy", "Quick"],
  ["optimize:dp", "Optimal"],
];
const PLAN_OPTIONS_ADV = PLAN_OPTIONS_BASIC.concat([
  ["idle", "Idle"],
  ["charge", "Charge"],
  ["discharge", "Discharge"],
]);
// Mode key ("auto"/"optimize"/"idle"/...) from a combined selector value.
function planOptMode(v) { return (v || "").split(":")[0]; }
// Planner key ("greedy"/"dp") from a combined selector value (optimize only).
function planOptPlanner(v) { const parts = (v || "").split(":"); return parts[1] || "greedy"; }

const MODES_BASIC = ["auto", "optimize"];
const MODES_ALL = ["auto", "optimize", "idle", "charge", "discharge"];

// Plain-language help for the Cost Optimizer's planning method.
const PLANNER_HELP = {
  "greedy": "Quick heuristic: charges in clearly cheap quarters and discharges in clearly expensive ones. Fast, easy to follow, and captures most of the savings.",
  "dp": "Full cost-optimal plan: works out the cheapest possible schedule for the whole planning horizon at once, taking the buy and sell prices, solar and your usage into account. Uses a little more CPU but typically saves a bit more.",
};

// ---------------------------------------------------------------- advanced

function advOn() { return document.body.classList.contains("adv"); }
function setAdv(on) {
  document.body.classList.toggle("adv", on);
  try { localStorage.setItem("emaldo_adv", on ? "1" : "0"); } catch (e) {}
  const t = $("adv-toggle");
  if (t) t.classList.toggle("on", on);
  // Rebuild the option list for the new level, keeping the current selection.
  fillModeSelect();
}
/// Rebuild the Plan selector's option list for the current level (basic vs
/// advanced). Does NOT change the user's current selection unless `select` is
/// given — so a background status refresh never yanks the choice back to the
/// applied value.
function fillModeSelect(select) {
  const sel = $("p_mode");
  if (!sel) return;
  const opts = advOn() ? PLAN_OPTIONS_ADV : PLAN_OPTIONS_BASIC;
  const have = Array.from(sel.options).map((o) => o.value);
  const want = opts.map(([v]) => v);
  const same = have.length === want.length && want.every((v) => have.includes(v));
  if (!same) {
    const cur = sel.value;
    sel.innerHTML = opts.map(([v, label]) => `<option value="${v}">${label}</option>`).join("");
    if (cur) sel.value = cur;
  }
  if (select !== undefined && document.activeElement !== sel) sel.value = select;
}

function renderBridge(s) {
  snap = s;
  const tele = s.telemetry || {};
  const pf = tele.power_flow && tele.power_flow.value;
  const bat = tele.battery && tele.battery.value;
  const first = bat && bat.items && bat.items[0];

  $("soc").textContent = first ? first.soc + "%" : "–";
  $("soc-sub").innerHTML = first
    ? kv([["SOH", first.soh + "%"], ["energy", Math.round(first.current_energy_wh) + " / " + first.full_energy_wh + " Wh"],
          ["voltage", (first.voltage_mv / 1000).toFixed(1) + " V"], ["current", (first.current_ma / 1000).toFixed(1) + " A"],
          ["cycles", first.cycle_count], ["module", first.barcode || first.id_info]])
    : '<span class="muted">no battery read yet</span>';

  $("power").innerHTML = pf
    ? kv([["battery", kw(pf.battery_w) + (pf.battery_w > 0 ? " charging" : pf.battery_w < 0 ? " discharging" : " idle")],
          ["solar", kw(pf.solar_w)],
          ["grid", kw(pf.grid_w) + (pf.grid_w > 0 ? " import" : pf.grid_w < 0 ? " export" : "")],
          ["load", kw((pf.addition_load_w || 0) + (pf.other_load_w || 0))],
          ["EV", kw(pf.ev_w)],
          ["third-party PV", pf.thirdparty_pv_on ? "on" : "off"],
          ["sampled", ago(tele.power_flow.ts, s.now)]])
    : '<span class="muted">no power read yet</span>';

  const t = s.today || {};
  $("today").innerHTML = kv([["date", t.date], ["charged", t.charged_wh + " Wh"], ["discharged", t.discharged_wh + " Wh"],
    ["imported", t.imported_wh + " Wh"], ["exported", t.exported_wh + " Wh"], ["solar", t.solar_wh + " Wh"], ["load", t.load_wh + " Wh"]]);

  $("conn").innerHTML = kv([
    ["vendor app", ago(s.app_last_seen, s.now) + " seen"],
    ["Home Assistant", s.ha_age_s === null || s.ha_age_s === undefined ? "never" : s.ha_age_s + " s ago"],
    ["logins", s.logins],
    ["relay frames", s.relay && s.relay.frames],
    ["device end", s.relay && s.relay.device_end ? "seen" : "not seen"],
    ["API hits", Object.values(s.hits || {}).reduce((a, n) => a + n, 0)],
  ]);

  // Hero: the vendor module's own numbers.
  const ev = pf ? (pf.ev_w || 0) : 0;
  renderHero(
    pf ? pf.solar_w : null,
    pf ? pf.grid_w : null,
    pf ? pf.battery_w : null,
    pf ? (pf.addition_load_w || 0) + (pf.other_load_w || 0) : null,
    first ? first.soc : null,
    pf ? "updated " + ago(tele.power_flow.ts, s.now) + (ev ? " · EV " + kw(ev) : "") : "no power read yet",
  );

  renderBridgeExtras(s);
  renderPolicy(s.optimizer || { policy: { mode: (s.mode_status && s.mode_status.mode) || "" } }, s);
}

function renderBridgeExtras(s) {
  const tele = s.telemetry || {};
  const bat = tele.battery && tele.battery.value;
  const first = bat && bat.items && bat.items[0];

  const alarms = [];
  (s.errors || []).forEach((e) => alarms.push("settings: " + e));
  const inv = s.accessories && s.accessories.inverter;
  (Array.isArray(inv) ? inv : []).forEach((i) => {
    ["battery_exceptions", "inverter_exceptions", "grid_exceptions", "system_exceptions", "mppt_exceptions", "present_exceptions", "dc_exceptions"]
      .forEach((k) => { if (i[k]) alarms.push(i.id_info + " " + k + "=0x" + i[k].toString(16)); });
  });
  if (first && first.faults) alarms.push("battery faults=0x" + first.faults.toString(16));
  $("alarms").innerHTML = alarms.length ? alarms.map((a) => '<div class="warn">' + esc(a) + "</div>").join("")
    : '<span class="muted">none reported</span>';

  $("temps").innerHTML = first
    ? kv([["BMS", first.bms_temp_c + " °C"], ["electrode A", first.electrode_a_temp_c + " °C"], ["electrode B", first.electrode_b_temp_c + " °C"]])
    : '<span class="muted">no read yet</span>';

  const treeEl = $("s_tree");
  if (treeEl) {
    let t = treeGroup("Battery",
      treeRow("State of charge", "<b>" + (first ? first.soc + " %" : "–") + "</b>") +
      treeRow("Power", first ? fmtkW(first.current_ma * first.voltage_mv / 1e6) : "–") +
      treeRow("Voltage / current", first ? (first.voltage_mv / 1000).toFixed(2) + " V · " + (first.current_ma / 1000).toFixed(1) + " A" : "–") +
      treeRow("Energy", first ? Math.round(first.current_energy_wh) + " / " + first.full_energy_wh + " Wh" : "–"));
    const items = (bat && bat.items) || [];
    if (items.length) {
      t += treeGroup("Packs (" + items.length + ")",
        items.map((x) => treeRow("Pack " + (x.slot != null ? x.slot : "?"),
          (x.soc || 0) + "% · " + ((x.voltage_mv || 0) / 1000).toFixed(2) + " V · " + (x.soh || 0) + "% SOH")).join(""), false);
    }
    t += treeGroup("Vendor front",
      treeRow("app seen", ago(s.app_last_seen, s.now)) +
      treeRow("logins", s.logins) +
      treeRow("relay frames", s.relay && s.relay.frames));
    treeEl.innerHTML = t;
  }

  const sess = (s.relay && s.relay.sessions) || [];
  $("sessions").innerHTML = sess.length
    ? "<table><tr><th>end</th><th>addr</th><th>age</th><th>role</th></tr>" + sess.map((x) =>
      `<tr><td class="mono small">${esc(x.end_id)}</td><td class="mono small">${esc(x.addr)}</td><td>${x.age_s} s</td><td>${x.device ? "module" : "app"}</td></tr>`).join("") + "</table>"
    : '<span class="muted">no E2E sessions</span>';

  const m = s.mode_status || {};
  const badge = $("mode");
  badge.textContent = (m.pinned ? "local mode" : "vendor mode") + " · bridge";
  badge.className = "badge " + (m.pinned ? "ok" : "warn");
  $("foot").textContent = `${s.name || ""} ${s.model || ""} · ${s.timezone || ""} · uptime ${Math.round((s.uptime_s || 0) / 60)} min`;
  const hi = $("ha-info");
  if (hi) hi.textContent = `${location.hostname}:${(s.relay && s.relay.port) || 1051} (e2e) / ${s.ui_port || 4443} (UI)`;
}

// ---------------------------------------------------------------- driver

let activeCur = "EUR";
function setActiveCurrency(c) {
  const v = (c || "").trim();
  if (!v) return;
  activeCur = v;
  document.querySelectorAll(".cur-unit").forEach((el) => { el.textContent = activeCur; });
}

function renderDriverState(st) {
  if (!st || !st.battery) return;
  snap = st;
  window.LASTSTATE = st;
  if (st.prices && st.prices.currency) setActiveCurrency(st.prices.currency);
  const pv   = (st.pv && st.pv.power_w) || 0;
  const grid = (st.grid && st.grid.net_w) || 0;
  const bat  = st.battery.power_w || 0;
  const load = (st.load && st.load.net_w) || 0;
  const soc  = st.battery.soc_percent ?? 0;

  $("soc").textContent = soc.toFixed(1) + "%";
  $("soc-sub").innerHTML = kv([
    ["power", fmtkW(bat) + (bat > 50 ? " charging" : bat < -50 ? " discharging" : " idle")],
    ["sleep", st.sleep && st.sleep.sleeping ? "yes — inverters off" : undefined],
    ["voltage", (st.battery.voltage_v || 0).toFixed(2) + " V"],
    ["current", (st.battery.current_a || 0).toFixed(1) + " A"],
    ["temperature", (st.battery.temp_c || 0).toFixed(1) + " °C"],
    ["remaining", Math.round(st.battery.remaining_wh || 0) + " / " + Math.round(st.battery.capacity_wh || 0) + " Wh"],
    ["health / cycles", Math.round(st.battery.soh_percent || 0) + " % · " + (st.battery.cycle_count || 0)],
  ]);
  $("power").innerHTML = kv([
    ["solar", fmtkW(pv)], ["grid", fmtkW(grid) + (grid > 0 ? " import" : grid < 0 ? " export" : "")],
    ["battery", fmtkW(bat)], ["EV", fmtkW(st.vehicle_w || 0)], ["load", fmtkW(load)],
    ["updated", new Date((st.updated_at || 0) * 1000).toLocaleTimeString()],
  ]);
  if ($("pv_big")) {
    $("pv_big").textContent = fmtkW(pv);
    const invs = st.inverters || [];
    const sol = st.solar || {};
    const mcuExtra = (st.mcu && st.mcu.extra) || {};
    const pvRows = [
      ["MPPT inputs", st.pv && st.pv.mppts ? String(st.pv.mppts) : (mcuExtra.mppt_status || "0 / idle")],
      ["forecast now", sol.kwp ? fmtkW(sol.current_w || 0) : "–"],
      ["forecast peak", sol.kwp ? fmtkW(sol.peak_w || 0) : "–"],
      ["forecast today", sol.kwp ? (sol.today_kwh || 0).toFixed(1) + " kWh (" + sol.kwp.toFixed(1) + " kWp)" : "–"],
    ];
    invs.forEach((inv) => {
      pvRows.push([
        "inv " + inv.index + " (DC/AC)",
        (inv.running ? fmtkW(inv.power_w || 0) + " · " + (inv.frequency_hz || 0).toFixed(2) + " Hz" : "off"),
      ]);
    });
    $("pv_sub").innerHTML = kv(pvRows);
  }
  if ($("ev_info_big")) {
    const ev = st.ev || {};
    const evW = ev.power_w || st.vehicle_w || 0;
    $("ev_info_big").textContent = ev.enabled ? fmtkW(evW) : "off";
    const v = ev.voltage_v || [0, 0, 0];
    const c = ev.current_a || [0, 0, 0];
    $("ev_info_sub").innerHTML = kv([
      ["status", ev.status || "offline"],
      ["L1", Number(v[0] || 0).toFixed(1) + " V · " + Number(c[0] || 0).toFixed(2) + " A · " + Math.round((v[0] || 0) * (c[0] || 0)) + " W"],
      ["L2", Number(v[1] || 0).toFixed(1) + " V · " + Number(c[1] || 0).toFixed(2) + " A · " + Math.round((v[1] || 0) * (c[1] || 0)) + " W"],
      ["L3", Number(v[2] || 0).toFixed(1) + " V · " + Number(c[2] || 0).toFixed(2) + " A · " + Math.round((v[2] || 0) * (c[2] || 0)) + " W"],
      ["target / max", (ev.target_ampere || 0) + " / " + (ev.max_ampere || 0) + " A (CP=" + (ev.cp_status ?? "–") + ")"],
      ["relay / PCB", ev.online ? Number(ev.relay_temp_c || 0).toFixed(1) + " / " + Number(ev.pcb_temp_c || 0).toFixed(1) + " °C" : "–"],
    ]);
  }
  const pol = st.policy || {};
  const td = st.today || {};
  const fmtSigned = (v) => (v >= 0 ? "+" : "") + (v || 0).toFixed(2);
  const gridIn = td.grid_import_kwh ?? (st.meter ? st.meter.import_kwh : 0) ?? 0;
  const gridOut = td.grid_export_kwh ?? (st.meter ? st.meter.export_kwh : 0) ?? 0;
  const gridNet = td.grid_net_kwh ?? (gridIn - gridOut);
  const batChg = td.bat_charge_kwh || 0;
  const batDis = td.bat_discharge_kwh || 0;
  const batNet = td.bat_net_kwh ?? (batChg - batDis);
  $("today").innerHTML = kv([
    ["mode", MODE_NAME[appliedMode()] || appliedMode() || "Auto"],
    ["price now", st.prices && st.prices.next_slots && st.prices.next_slots[0]
      ? st.prices.next_slots[0].eur_kwh.toFixed(3) + " " + (st.prices.currency || "") + "/kWh" : "–"],
    ["house", (td.house_kwh || 0).toFixed(2) + " kWh"],
    ["EV charger", (td.ev_kwh || 0).toFixed(2) + " kWh"],
    ["grid (in / out / diff)", gridIn.toFixed(2) + " / " + gridOut.toFixed(2) + " (" + fmtSigned(gridNet) + ") kWh"],
    ["battery (chg / dis / diff)", batChg.toFixed(2) + " / " + batDis.toFixed(2) + " (" + fmtSigned(batNet) + ") kWh"],
    ["solar", (td.pv_kwh || 0).toFixed(2) + " kWh" + (st.solar && st.solar.kwp ? " (forecast " + (st.solar.today_kwh || 0).toFixed(1) + " kWh)" : "")],
  ]);
  $("conn").innerHTML = kv([
    ["MCU", (st.mcu && st.mcu.present) ? "present" : "absent"],
    ["CAN", st.can && st.can.enabled ? (st.can.iface || "can0") + " · " + (st.can.frames || 0) + " frames" : "off"],
    ["grid meter", st.meter && st.meter.available ? "available" : "absent"],
    ["faults", (st.faults && st.faults.length) ? st.faults.join(", ") : "none"],
  ]);
  $("d_sources").innerHTML = kv([
    ["packs", st.battery.modules ? st.battery.modules + " via CAN BMS" : "none"],
    ["inverters", (st.inverters || []).map((i) => i.index + (i.running ? "✓" : "✗")).join(" ") || "–"],
  ]);
  renderEvCard(st.ev);

  const evW = (st.ev && st.ev.power_w) || st.vehicle_w || 0;
  const evSub = st.ev && st.ev.enabled
    ? (st.ev.charging ? (st.ev.target_ampere || st.ev.max_ampere || 0) + " A" : (st.ev.status || "offline"))
    : "off";
  renderHero(pv, grid, bat, load, soc,
    "updated " + new Date((st.updated_at || 0) * 1000).toLocaleTimeString() +
    " · MCU " + (st.mcu && st.mcu.present ? "present" : "absent") +
    (st.faults && st.faults.length ? " · FAULTS: " + st.faults.join(", ") : ""),
    evW, evSub);

  // Device tree, the same grouping the original page had.
  let tree = "";
  tree += treeGroup("Battery",
    treeRow("State of charge", "<b>" + (st.battery.soc_percent || 0).toFixed(1) + " %</b>") +
    treeRow("Power", fmtkW(st.battery.power_w)) +
    treeRow("Voltage / current", (st.battery.voltage_v || 0).toFixed(2) + " V · " + (st.battery.current_a || 0).toFixed(1) + " A") +
    treeRow("Temperature", (st.battery.temp_c || 0).toFixed(1) + " °C") +
    treeRow("Remaining", Math.round(st.battery.remaining_wh || 0) + " / " + Math.round(st.battery.capacity_wh || 0) + " Wh") +
    treeRow("Health / cycles", (st.battery.soh_percent || 0).toFixed(0) + " % · " + (st.battery.cycle_count || 0)));
  const packs = (st.can && st.can.batteries) || [];
  if (packs.length) {
    tree += treeGroup("Packs (" + packs.length + ")",
      packs.map((x) => {
        const temp = (x.temp_max_c > 0)
          ? " · " + (((x.temp_min_c || 0) + (x.temp_max_c || 0)) / 2).toFixed(1) + " °C"
          : "";
        return treeRow("Pack " + x.cabinet + "·" + x.position,
          (x.soc_percent || 0) + "% · " + ((x.voltage_mv || 0) / 1000).toFixed(2) + " V · " +
          ((x.current_ma || 0) / 1000).toFixed(2) + " A" + temp);
      }).join(""), false);
  }
  let inv = (st.inverters || []).map((i) => treeRow("Inverter " + i.index, i.running ? "running" : "off")).join("");
  inv += treeRow("MCU", (st.mcu && st.mcu.present) ? "present" : "absent");
  tree += treeGroup("Inverters &amp; MCU", inv);
  let src = treeRow("Grid meter", st.meter && st.meter.available
    ? (st.meter.import_kwh || 0).toFixed(2) + " kWh in · " + (st.meter.export_kwh || 0).toFixed(2) + " kWh out" : "absent");
  if (st.prices && st.prices.area) src += treeRow("Prices", st.prices.area + " · now " +
    (st.prices.next_slots && st.prices.next_slots[0] ? st.prices.next_slots[0].eur_kwh.toFixed(3) + " " + (st.prices.currency || "") : "–"));
  if (st.solar && st.solar.kwp) src += treeRow("PV forecast", st.solar.kwp.toFixed(2) + " kWp · " + (st.solar.today_kwh || 0).toFixed(1) + " kWh today");
  tree += treeGroup("Sources", src);
  const stEl = $("s_tree");
  if (stEl) stEl.innerHTML = tree;

  const badge = $("mode");
  badge.textContent = "direct control · driver";
  badge.className = "badge ok";
  $("foot").textContent = `uptime ${Math.round((st.uptime_s || 0) / 60) || "–"} min`;

  const raw = st.raw || {};
  const keys = Object.keys(raw).sort();
  let html = "<tr><th>block</th><th>value</th></tr>";
  for (const k of keys) html += '<tr><td><code>' + esc(k) + "</code></td><td><code>" + esc(raw[k]) + "</code></td></tr>";
  $("s_raw").innerHTML = keys.length ? html : "";

  renderPolicy({ policy: pol, actuator: st.control || {}, prices: st.prices, solar: st.solar }, null);
}

// ---------------------------------------------------------------- plan

function renderPolicy(o, bridgeSnap) {
  const pol = o.policy || {}, ctl = o.actuator || {};
  $("c_mode").textContent = MODE_NAME[appliedMode()] || appliedMode() || "Auto";
  $("c_setpoint").textContent = fmtW(pol.setpoint_w);
  // Plain language first; the technical strings live in the advanced
  // "Technical details" fold.
  $("c_reason").textContent = pol.summary || pol.reason || "";
  $("c_last").textContent = ctl.last_plain || (ctl.last_result ? "last: " + ctl.last_result : "");
  const rr = $("c_reason_raw");
  if (rr) rr.textContent = pol.reason ? "reason: " + pol.reason : "";
  const lr = $("c_last_raw");
  if (lr) lr.textContent = ctl.last_result ? "last write: " + ctl.last_result : "";
  // Writing is the normal state; only read-only mode is worth a banner.
  // (style.display, not .hidden: the .pill class sets display and would
  // override the hidden attribute.)
  $("c_writes").style.display = ctl.writes_enabled ? "none" : "";
  $("c_writes").textContent = "READ-ONLY (writes disabled)";
  $("c_writes").style.background = "#7a2e2e";
  $("c_wcount").textContent = ctl.write_count ?? 0;
  $("c_modehelp").textContent = MODE_HELP[pol.mode] || "";
  // Keep the option list in sync with the basic/advanced level, but do not
  // override the user's current selection on every status tick. The chart is
  // drawn by refreshPlanView(), which honours the selection (applied plan or
  // preview for a model that has not been applied yet).
  fillModeSelect();
  // The selector follows whatever plan the engine is actually on. Normally it
  // is already there; after a page (re)load or an Apply it is re-synced, and if
  // the plan changed from elsewhere (MQTT/HA, another tab) the selector moves
  // too instead of showing a stale model. It never overrides a selection the
  // user is in the middle of making.
  // The status now agrees with what was applied: stop overriding it.
  if (snap && snap.policy && lastAppliedMode && snap.policy.mode === lastAppliedMode) lastAppliedMode = null;
  if (snap && snap.policy && lastAppliedPlanner && snap.policy.planner === lastAppliedPlanner) lastAppliedPlanner = null;
  const psel = $("p_mode");
  if (psel && psel.dataset.applied !== appliedPlanOption() && !planAppying) {
    preselectPlan();
  }
  refreshPlanView();
  const links = $("c_links");
  if (links) links.innerHTML = '<a href="#plan">Plan</a> <a href="#schedule">Schedule</a>';
}
let planInited = false;
// The mode this page last saved (Apply). Until the status confirms it, the
// applied-mode helpers and the selector use it, so the page never flashes the
// previous mode for a tick.
let lastAppliedMode = null;
let lastAppliedPlanner = null;
// Sending-to-grid checkbox state last filled from the saved config; used to
// stop a stale loadConfig() from undoing a click the user just made.
let sellFromCfg = null;
// True from Apply until the save lands: the selector keeps the user's choice
// (declared up here so renderPolicy can read it).
let planAppying = false;

// The planner the engine is running. The status carries it straight from the
// config each policy tick, so it is authoritative even before (or without) the
// settings document being loaded. Falls back to the config copy.
function appliedPlanner() {
  const fromStatus = snap && snap.policy && snap.policy.planner;
  if (fromStatus && PLAN_OPTIONS_BASIC.some(([v]) => v === "optimize:" + fromStatus)) return fromStatus;
  if (lastAppliedPlanner) return lastAppliedPlanner;
  return (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.planner) || "greedy";
}

// The mode the engine is on, preferring what the page just applied (an Apply
// the engine has not picked up yet, or a first render right after it before
// the status confirms it — it must never show the previous mode in between).
function appliedMode() {
  // State::default() has an empty mode until the first policy tick; fall
  // through to the config in that window instead of showing "Auto".
  const fromStatus = snap && snap.policy && snap.policy.mode;
  if (fromStatus && (fromStatus === "auto" || MODES_ALL.includes(fromStatus))) return fromStatus;
  if (lastAppliedMode) return lastAppliedMode;
  return (CFG && CFG.policy && CFG.policy.mode) || "auto";
}

// The selector value for the plan the engine is on ("auto", "optimize:greedy",
// "optimize:dp", or a manual mode).
function appliedPlanOption() {
  const mode = appliedMode();
  return mode === "optimize" ? "optimize:" + appliedPlanner() : mode;
}

// Point the Plan selector at the applied plan and remember what it shows, so
// later status ticks only re-sync when the applied plan changes (or the user
// asked for a re-sync after applying something).
function preselectPlan() {
  const sel = $("p_mode");
  if (!sel) return;
  const want = appliedPlanOption();
  fillModeSelect(want);
  sel.dataset.applied = want;
  planInited = true;
}

// Draw the plan for the option currently chosen in the Plan selector: the
// applied plan when it matches, otherwise a live preview from the backend
// (without applying anything). Auto shows an explicit "no forecast" panel.
let previewPlan = null;      // last previewed plan (for redraw on resize)
let previewPlanner = "";     // which model previewPlan is for
let previewInFlight = "";
async function refreshPlanView() {
  const sel = $("p_mode");
  const opt = sel ? sel.value : "auto";
  const mode = planOptMode(opt);
  const planner = planOptPlanner(opt);
  const appliedMode = (snap && snap.policy && snap.policy.mode) || "";
  const applied = appliedPlanner();
  const matches = mode === appliedMode && (mode !== "optimize" || planner === applied);
  if (mode !== "optimize") {
    showPlanMessage("This model doesn't allow for predicted outcomes. Switch to a Cost optimizer plan to see what it would do over the next 48 hours.");
    return;
  }
  if (matches && snap && snap.policy && snap.policy.plan && snap.policy.plan.slots && snap.policy.plan.slots.length) {
    renderPlanner({ policy: snap.policy });
    return;
  }
  // Non-applied model: show the cached preview if it is for this model, else
  // fetch it once (do not refetch on every status tick).
  if (previewPlan && previewPlanner === planner) {
    renderPlanner({ policy: { plan: previewPlan, mode: "optimize" } });
    setPlanNote("Preview — " + planLabel(planner) + " (not applied). Click “Apply policy” to use it.");
    return;
  }
  if (previewInFlight === planner) return; // already fetching this model
  previewInFlight = planner;
  showPlanMessage("Computing “" + planLabel(planner) + "” preview…");
  const r = await call("/api/v1/preview", { planner, mode: "optimize" });
  previewInFlight = "";
  const j = r.j || {};
  if (!r.ok) { showPlanMessage("Preview failed: " + (j.error || r.status)); return; }
  if (j.plannable && j.plan && j.plan.slots && j.plan.slots.length) {
    previewPlan = j.plan;
    previewPlanner = planner;
    // The user may have changed the selection while the fetch was in flight.
    const nowOpt = $("p_mode") ? $("p_mode").value : "auto";
    if (planOptMode(nowOpt) === "optimize" && planOptPlanner(nowOpt) === planner) {
      renderPlanner({ policy: { plan: previewPlan, mode: "optimize" } });
      setPlanNote("Preview — " + planLabel(planner) + " (not applied). Click “Apply policy” to use it.");
    }
  } else {
    showPlanMessage("No forecast available yet (need prices and, ideally, a PV forecast).");
  }
}

// After the user applies a policy the engine picks it up on its next tick. The
// selector should keep showing the plan the user chose, and the graph should
// not keep showing the preview of the other model in the meantime: point both
// at the chosen plan, and let the next status tick confirm it.
function onPolicyApplied() {
  previewPlan = null;
  previewPlanner = "";
  planInited = false;
  const sel = $("p_mode");
  if (sel) {
    const v = sel.value;
    sel.dataset.applied = planOptMode(v) === "optimize" ? "optimize:" + planOptPlanner(v) : v;
  }
}

function planLabel(planner) {
  return planner === "dp" ? "Optimal plan" : "Quick plan";
}
function setPlanNote(text) {
  const note = $("planner_note");
  if (note) note.textContent = text;
}

// Replace the plan chart with a short message (no graph).
function showPlanMessage(text) {
  const svg = $("planner");
  if (svg) { svg.innerHTML = ""; }
  const note = $("#planner_note");
  if (note) note.textContent = text;
}

function renderPlanner(st) {
  const svg = document.getElementById("planner");
  if (!svg) return;
  const note = document.getElementById("planner_note");
  const plan = (st.policy && st.policy.plan && st.policy.plan.slots) || [];
  if (!plan.length) { svg.innerHTML = ""; if (note) note.textContent = "No plan yet — the Cost Optimizer builds one when prices and PV forecast are available (set the mode to “Cost Optimizer”)."; return; }
  const H = chartHeight(svg, 220), padL = 34, padB = 22, padT = 12;
  const W = chartWidth(svg, 720);
  setViewBox(svg, W, H);
  const n = plan.length;
  const x = (i) => padL + (i / Math.max(1, n - 1)) * (W - 2 * padL);
  const bw = (W - 2 * padL) / n;
  let pmin = Infinity, pmax = -Infinity, pvmax = 1, powmax = 1;
  plan.forEach((s) => { pmin = Math.min(pmin, s.price); pmax = Math.max(pmax, s.price); pvmax = Math.max(pvmax, s.pv_w || 0); powmax = Math.max(powmax, Math.abs(s.power_w || 0)); });
  if (!isFinite(pmin)) { pmin = 0; pmax = 1; }
  if (pmax === pmin) pmax = pmin + 0.01;
  const yP = (v) => padT + (1 - (v - pmin) / (pmax - pmin)) * (H - padB - padT);
  const yPv = (v) => (H - padB) - (v / pvmax) * (H - padB - padT) * 0.55;
  const powAreaMid = H - padB;
  let g = "";
  // Sleep slots: band over the full height (inverters off, nothing flows),
  // with a marker where each sleep run starts.
  plan.forEach((s, i) => {
    if (s.intent !== "sleep") return;
    g += '<rect x="' + (x(i) - bw / 2).toFixed(1) + '" y="' + padT + '" width="' + Math.max(1, bw).toFixed(1) + '" height="' + (H - padB - padT) + '" fill="#5a6acf" opacity="0.28"/>';
    if (i === 0 || plan[i - 1].intent !== "sleep") {
      g += '<text x="' + (x(i) + 2).toFixed(1) + '" y="' + (padT + 10) + '" fill="#aab4ff" font-size="9">sleep</text>';
    }
  });
  const pvPts = plan.map((s, i) => x(i).toFixed(1) + "," + yPv(s.pv_w || 0).toFixed(1)).join(" ");
  g += '<polygon points="' + padL + "," + (H - padB) + " " + pvPts + " " + (W - padL) + "," + (H - padB) + '" fill="var(--solar)" opacity="0.28"/>';
  // Estimated slots (tomorrow extrapolated from today, day-ahead not yet
  // published) get a dotted price line (same colour/width, round-cap dots)
  // and a tinted backdrop so they cannot be mistaken for confirmed prices.
  const estIdx = plan.findIndex((s) => s.estimated);
  if (estIdx >= 0) {
    g += '<rect x="' + (x(estIdx) - bw / 2).toFixed(1) + '" y="' + padT + '" width="' + (W - padL - x(estIdx) + bw / 2).toFixed(1) + '" height="' + (H - padB - padT) + '" fill="#ffffff" opacity="0.05"/>';
  }
  const confEnd = estIdx >= 0 ? estIdx : n;
  const confPts = plan.slice(0, confEnd + (estIdx >= 0 ? 1 : 0)).map((s, i) => x(i).toFixed(1) + "," + yP(s.price).toFixed(1)).join(" ");
  g += '<polyline points="' + confPts + '" fill="none" stroke="var(--grid)" stroke-width="2" opacity="0.9"/>';
  if (estIdx >= 0) {
    const estPts = plan.slice(estIdx).map((s, k) => x(estIdx + k).toFixed(1) + "," + yP(s.price).toFixed(1)).join(" ");
    g += '<polyline points="' + estPts + '" fill="none" stroke="var(--grid)" stroke-width="2" stroke-linecap="round" stroke-dasharray="0.1 5" opacity="0.9"/>';
  }
  const half = (H - padB - padT) * 0.22;
  plan.forEach((s, i) => {
    const p = s.power_w || 0;
    if (Math.abs(p) < 1) return;
    const h = Math.min(half, (Math.abs(p) / powmax) * half);
    if (p > 0) g += '<rect x="' + (x(i) - bw * 0.4).toFixed(1) + '" y="' + (powAreaMid - h).toFixed(1) + '" width="' + Math.max(1, bw * 0.8).toFixed(1) + '" height="' + h.toFixed(1) + '" fill="var(--battery)" opacity="0.85"/>';
    else g += '<rect x="' + (x(i) - bw * 0.4).toFixed(1) + '" y="' + powAreaMid + '" width="' + Math.max(1, bw * 0.8).toFixed(1) + '" height="' + h.toFixed(1) + '" fill="var(--load)" opacity="0.7"/>';
  });
  let lastH = -1;
  let lastDay = new Date(plan[0].start * 1000).getDate();
  plan.forEach((s, i) => {
    const d = new Date(s.start * 1000);
    const h = d.getHours();
    if (d.getDate() !== lastDay) {
      lastDay = d.getDate();
      g += '<line x1="' + x(i) + '" y1="' + padT + '" x2="' + x(i) + '" y2="' + (H - padB) + '" stroke="#ffffff40" stroke-width="1"/>';
      g += '<text x="' + (x(i) + 3) + '" y="' + (padT + 10) + '" fill="var(--mut)" font-size="9">' + d.toLocaleDateString(undefined, { weekday: "short", day: "numeric", month: "short" }) + (plan[i].estimated ? " (estimated)" : "") + "</text>";
    }
    if (h % 6 === 0 && h !== lastH) {
      lastH = h;
      g += '<line x1="' + x(i) + '" y1="' + padT + '" x2="' + x(i) + '" y2="' + (H - padB) + '" stroke="#ffffff18" stroke-width="1"/>';
      g += '<text x="' + x(i) + '" y="' + (H - 6) + '" fill="var(--mut)" font-size="10" text-anchor="middle">' + String(h).padStart(2, "0") + ":00</text>";
    }
  });
  const pmid = (pmin + pmax) / 2;
  const axis = (v) => '<text x="6" y="' + (yP(v) + 3).toFixed(1) + '" fill="var(--grid)" font-size="9">' + v.toFixed(2) + "</text>";
  g += axis(pmax) + axis(pmid) + axis(pmin);
  g += '<text x="6" y="' + (H - 2) + '" fill="var(--mut)" font-size="8">' + activeCur + '/kWh</text>';
  g += '<text x="' + (W - 4) + '" y="' + (yPv(pvmax) + 9).toFixed(1) + '" fill="var(--solar)" font-size="9" text-anchor="end">PV ' + (pvmax / 1000).toFixed(1) + " kW</text>";
  // Projected battery trajectory (dashed): integrate the plan's slot powers
  // from the current SOC, so the whole charge/discharge/sleep story is
  // visible — including energy tonight's cheap block buys for tomorrow.
  const lst = window.LASTSTATE;
  if (lst && lst.battery && lst.battery.capacity_wh > 0) {
    const cap = lst.battery.capacity_wh;
    let wh = cap * (lst.battery.soc_percent || 0) / 100;
    const yS = (v) => padT + (1 - v / 100) * (H - padB - padT);
    const pts = plan.map((s, i) => {
      wh = Math.max(0, Math.min(cap, wh + (s.power_w || 0) * 0.25));
      return x(i).toFixed(1) + "," + yS(wh * 100 / cap).toFixed(1);
    });
    g += '<polyline points="' + pts.join(" ") + '" fill="none" stroke="#eaf6f1" stroke-width="1.6" stroke-dasharray="5 4" opacity="0.85"/>';
    [0, 50, 100].forEach((v) => {
      g += '<text x="' + (W - 4) + '" y="' + (yS(v) + 3).toFixed(1) + '" fill="#eaf6f1" font-size="8" text-anchor="end" opacity="0.6">' + v + "%</text>";
    });
  }
  svg.innerHTML = g;
  if (note) note.textContent = "Price " + pmin.toFixed(2) + "–" + pmax.toFixed(2) + " " + activeCur + "/kWh · PV peak " + (pvmax / 1000).toFixed(1) + " kW · bars: green = charge, orange = discharge · shaded = sleep · dashed line = projected battery %"
    + (estIdx >= 0 ? " · prices after midnight are ESTIMATED (today's curve repeated; day-ahead publishes around midday)" : "");
}

// ---------------------------------------------------------------- history

async function loadHistory() {
  const r = await call("/api/v1/history");
  if (!r.ok || !r.j) return;
  HIST = r.j.samples || r.j || [];
  renderHistory();
}

function renderHistory() {
  const svg = document.getElementById("histchart");
  if (!svg) return;
  const note = document.getElementById("hist_note");
  const d = HIST.slice(-576);
  if (!d.length) { svg.innerHTML = ""; if (note) note.textContent = "No samples yet."; return; }
  const H = chartHeight(svg, 200), W = chartWidth(svg, 720), padL = 34, padB = 20, padT = 10;
  setViewBox(svg, W, H);
  const n = d.length;
  const x = (i) => padL + (i / Math.max(1, n - 1)) * (W - padL - 6);
  const ySoc = (v) => padT + (1 - v / 100) * (H - padB - padT);
  let pmax = 1;
  d.forEach((s) => { pmax = Math.max(pmax, Math.abs(s.grid || 0), Math.abs(s.pv || 0), Math.abs(s.load || 0)); });
  const yP = (v) => (H - padB) - (Math.max(0, v) / pmax) * (H - padB - padT) * 0.4;
  const line = (key) => d.map((s, i) => x(i).toFixed(1) + "," + yP(s[key] || 0).toFixed(1)).join(" ");
  let g = "";
  g += '<polyline points="' + line("pv") + '" fill="none" stroke="var(--solar)" stroke-width="1.6"/>';
  g += '<polyline points="' + line("grid") + '" fill="none" stroke="var(--grid)" stroke-width="1.4"/>';
  g += '<polyline points="' + line("load") + '" fill="none" stroke="var(--load)" stroke-width="1.2" opacity=".8"/>';
  g += '<polyline points="' + d.map((s, i) => x(i).toFixed(1) + "," + ySoc(s.soc || 0).toFixed(1)).join(" ") + '" fill="none" stroke="var(--battery)" stroke-width="2"/>';
  [0, 50, 100].forEach((v) => {
    g += '<text x="' + (W - 4) + '" y="' + ySoc(v).toFixed(1) + '" fill="var(--battery)" font-size="9" text-anchor="end">' + v + "%</text>";
  });
  svg.innerHTML = g;
  const last = d[d.length - 1];
  if (note) note.textContent = "SOC " + (last.soc || 0).toFixed(0) + "% · grid now " + fmtkW(last.grid) + ", PV " + fmtkW(last.pv) + ", load " + fmtkW(last.load);
}

// ---------------------------------------------------------------- scheduler / settings (bridge)

const ACTIONS = ["none", "idle", "charge-low", "charge-high", "charge-100", "discharge-low", "discharge-high"];
const ACTION_LABEL = {
  "none": "no override",
  "idle": "idle (0 W)",
  "charge-low": "charge to low %",
  "charge-high": "charge to high %",
  "charge-100": "charge to 100 %",
  "discharge-low": "discharge to low %",
  "discharge-high": "discharge to high %",
};
function slotSelects() { return Array.from($("slots").querySelectorAll("select")); }

function hhmm(slotIdx) {
  const i = slotIdx % 96;
  return String(Math.floor(i / 4)).padStart(2, "0") + ":" + String((i % 4) * 15).padStart(2, "0");
}

async function loadSchedule() {
  const r = await call("/api/v1/schedule");
  const j = r.j || {};
  if (!r.ok) { msg("sched-msg", j.error || ("HTTP " + r.status), "warn"); return; }
  $("ov-high").value = j.high;
  $("ov-low").value = j.low;
  $("ov-enable").checked = !!j.enable;
  const rep = $("ov-repeat");
  if (rep) {
    rep.checked = !!j.repeat;
    // The bridge writes the module's own table, which always repeats.
    rep.disabled = !!j.repeat_fixed;
  }
  const slots = j.slots && j.slots.length ? j.slots : new Array(96).fill(0x80);
  const twoDays = slots.length > 96;
  const today = new Date();
  const tomorrow = new Date(today.getTime() + 86400000);
  const dstr = (d) => d.toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long" });
  const days = $("sched-days");
  if (days) {
    if (twoDays) {
      days.textContent = `Day 1 = ${dstr(today)}, day 2 = ${dstr(tomorrow)}.`;
    } else if (j.repeat) {
      days.textContent = `This schedule repeats every day. Today is ${dstr(today)}.`;
    } else if (j.enable && j.until) {
      days.textContent = `One-shot: each slot runs once; the table clears itself ${new Date(j.until * 1000).toLocaleString()}.`;
    } else {
      days.textContent = `One-shot (default): the table is valid for 24 h after saving, then clears itself. Tick "Repeat daily" to keep it.`;
    }
  }
  const wrap = $("slots");
  wrap.innerHTML = "";
  slots.forEach((code, i) => {
    const cell = document.createElement("div");
    const lab = document.createElement("div");
    lab.className = "slot-time";
    lab.textContent = hhmm(i) + "–" + hhmm(i + 1);
    const sel = document.createElement("select");
    ACTIONS.forEach((a) => { const o = document.createElement("option"); o.value = a; o.textContent = ACTION_LABEL[a] || a; sel.appendChild(o); });
    const rawLabel = (j.labels || [])[i] || "none";
    const key = rawLabel.split(" ")[0];
    if (ACTIONS.includes(key)) {
      sel.value = key;
    } else {
      const custom = document.createElement("option");
      custom.value = String(code);
      custom.textContent = rawLabel;
      sel.appendChild(custom);
      sel.value = String(code);
    }
    sel.title = `slot ${i} (${hhmm(i)}–${hhmm(i + 1)}) code 0x${code.toString(16)}`;
    cell.appendChild(lab);
    cell.appendChild(sel);
    wrap.appendChild(cell);
  });
  msg("sched-msg", `${slots.length} slots · source ${j.source || "bridge"}${twoDays ? " (2 days)" : ""}`);
}

async function saveSchedule() {
  const slots = slotSelects().map((s) => (/^\d+$/.test(s.value) ? Number(s.value) : s.value));
  if (!slots.length) { msg("sched-msg", "no slots loaded", "warn"); return; }
  msg("sched-msg", "writing…");
  const r = await call("/api/v1/schedule", { high: +$("ov-high").value, low: +$("ov-low").value, enable: $("ov-enable").checked ? 1 : 0, repeat: $("ov-repeat") && $("ov-repeat").checked ? 1 : 0, slots });
  const j = r.j || {};
  msg("sched-msg", r.ok && j.ok ? `written (${j.result.slots} slots)` : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  if (r.ok && j.ok) loadSchedule();
}

function fillSettingsForm(tele) {
  const st = (tele && tele.settings && tele.settings.value) || {};
  const rc = st.reserve_config || {};
  if (rc.reserve_mode !== undefined) $("rs-mode").value = String(rc.reserve_mode);
  if (rc.smart_pct !== undefined) $("rs-smart").value = rc.smart_pct;
  if (rc.emergency_pct !== undefined) $("rs-emergency").value = rc.emergency_pct;
  const sp = st.selling_protection || {};
  $("sp-on").checked = !!sp.on;
  if (sp.threshold_kwh !== undefined) $("sp-kwh").value = sp.threshold_kwh;
}

async function loadSchema() {
  const r = await call("/api/v1/schema");
  const j = r.j || {};
  if (!j.read_only) return;
  $("readonly").innerHTML = j.read_only.map((x) => `<li><b>${esc(x.name)}</b> (${esc(x.key)}) — ${esc(x.reason)}</li>`).join("");
}

async function postSetting(path, body, id, okText) {
  msg(id, "writing…");
  const r = await call(path, body);
  const j = r.j || {};
  msg(id, r.ok && j.ok !== false ? (okText || "written") : "failed: " + (j.error || r.status), r.ok && j.ok !== false ? "" : "warn");
}

function wireBridgeSettings() {
  $("save-reserve").addEventListener("click", () => postSetting("/api/v1/settings/reserve",
    { mode: +$("rs-mode").value, smart: +$("rs-smart").value, emergency: +$("rs-emergency").value, sync: $("rs-sync").checked ? 1 : 0, enable: 0 }, "rs-msg"));
  $("save-sp").addEventListener("click", () => postSetting("/api/v1/settings/selling_protection",
    { on: $("sp-on").checked ? 1 : 0, threshold_kwh: +$("sp-kwh").value }, "sp-msg"));
  $("save-ms").addEventListener("click", () => postSetting("/api/v1/settings/manual_selling",
    { on: $("ms-on").checked ? 1 : 0, target_kwh: +$("ms-kwh").value }, "ms-msg"));
  $("save-ec").addEventListener("click", () => {
    const s = $("ec-start").value ? Math.floor(new Date($("ec-start").value).getTime() / 1000) : 0;
    const e = $("ec-end").value ? Math.floor(new Date($("ec-end").value).getTime() / 1000) : 0;
    postSetting("/api/v1/settings/emergency_charge", { on: $("ec-on").checked ? 1 : 0, start: s, end: e }, "ec-msg");
  });
  $("save-schedule").addEventListener("click", saveSchedule);
  $("reload-schedule").addEventListener("click", loadSchedule);
  $("apply-bulk").addEventListener("click", () => { const a = $("bulk").value; if (a) slotSelects().forEach((s) => { s.value = a; }); });
  $("bulk").innerHTML = '<option value="">choose action…</option>' + ACTIONS.map((a) => `<option value="${a}">${ACTION_LABEL[a] || a}</option>`).join("");
  $("refresh").addEventListener("click", async () => {
    msg("refresh-msg", "reading…");
    const r = await call("/api/v1/refresh", { what: "all" });
    const j = r.j || {};
    msg("refresh-msg", r.ok && j.ok ? "read " + new Date().toLocaleTimeString() : (j.error || "failed"), r.ok && j.ok ? "" : "warn");
    loadStatus();
  });
  $("go-local").addEventListener("click", async () => {
    msg("sys-msg", "switching…");
    const r = await call("/api/v1/mode", { mode: "local" });
    const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "local mode active" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem(); loadStatus();
  });
  $("go-vendor").addEventListener("click", async () => {
    if (!confirm("Switch to vendor mode? The bridge's cloud leg will pass traffic through and the vendor app restarts against its original cloud path.")) return;
    msg("sys-msg", "switching…");
    const r = await call("/api/v1/mode", { mode: "vendor" });
    const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "vendor mode active" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem(); loadStatus();
  });
  $("lte-off").addEventListener("click", async () => {
    if (!confirm("Close the LTE path? The modem is unbound from USB and pppd stops; the vendor app cannot dial out until it is restored.")) return;
    msg("lte-msg", "closing…");
    const r = await call("/api/v1/lte", { on: false }); const j = r.j || {};
    msg("lte-msg", r.ok && j.ok ? "LTE path closed" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("lte-on").addEventListener("click", async () => {
    msg("lte-msg", "restoring…");
    const r = await call("/api/v1/lte", { on: true }); const j = r.j || {};
    msg("lte-msg", r.ok && j.ok ? "modem bound: the app will redial" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("restart-app").addEventListener("click", async () => {
    if (!confirm("Restart the vendor app (not the SoC)?")) return;
    const r = await call("/api/v1/restart", { target: "app" }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "app restarted" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  });
  $("mk-backup").addEventListener("click", async () => {
    const r = await call("/api/v1/backups", { action: "create" }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "backup " + j.result.file : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("backups").addEventListener("click", async (e) => {
    const n = e.target && e.target.dataset && e.target.dataset.restore;
    if (!n) return;
    if (!confirm("Restore " + n + "? The vendor app restarts and its current state is moved aside.")) return;
    const r = await call("/api/v1/backups", { action: "restore", name: n }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "restored " + n : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
}

async function loadSystem() {
  const r = await call("/api/v1/mode");
  const m = r.j || {};
  $("mode-state").textContent = JSON.stringify(m, null, 1);
  const l = m.lte || {};
  $("lte-state").textContent = "modem " + (l.modem || "-") + ": " + (l.modem_bound ? "bound" : "unbound") +
    " · pppd " + (l.pppd ? "running" : "stopped") +
    " · " + (l.interfaces || []).map((i) => i.name + (i.present ? " up" : " down")).join(", ");
  const c = (await call("/api/v1/config")).j || {};
  const fields = [["timezone", "str"], ["log_level", "str"], ["poll_power_flow_s", "int"], ["poll_settings_s", "int"],
    ["chat_rotate_s", "int"], ["session_hours", "int"], ["relay_advertise_host", "str"], ["ack_style", "str"],
    ["log_max_bytes", "int"], ["log_keep", "int"]];
  $("config").innerHTML = fields.map(([k]) => `<label>${k} <input id="cfg-${k}" value="${esc(c[k] === undefined ? "" : c[k])}"></label>`).join("")
    + `<p class="muted small">users: ${esc((c.users || []).join(", "))} · external cert: ${c.external_cert ? "yes" : "generated self-signed"} · api :${c.api_port} · e2e :${c.relay_port}/${c.util_port} · ui :${c.ui_port}</p>`;
  const b = (await call("/api/v1/backups")).j;
  $("backups").innerHTML = "<tr><th>name</th><th>bytes</th><th>when</th><th></th></tr>" +
    (Array.isArray(b) ? b.map((x) => `<tr><td class="mono small">${esc(x.name)}</td><td>${x.bytes}</td><td>${new Date((x.mtime || 0) * 1000).toLocaleString()}</td><td><button data-restore="${esc(x.name)}">restore</button></td></tr>`).join("") : "");
}

// ---------------------------------------------------------------- driver settings

async function loadConfig() {
  const r = await call("/api/v1/config");
  if (!r.ok || typeof r.j !== "object") return;
  CFG = r.j;
  brightnessControls();
  $("s_cfg").textContent = JSON.stringify(CFG, null, 2);
  fillSettingsFields(CFG);
}

/// Save only what this page changed. A whole-document PUT from a page that
/// has been open for hours silently reverts everything edited elsewhere in
/// the meantime (schedule, EV mode, markers). Instead the changed leaves are
/// sent as dotted-key patches, which the server merges into its live config.
/// `base` is the document `c` was derived from (defaults to the page's CFG).
function diffLeaves(base, cur, path, out) {
  const isObj = (v) => v && typeof v === "object" && !Array.isArray(v);
  if (isObj(cur)) {
    for (const k of Object.keys(cur)) {
      diffLeaves(isObj(base) ? base[k] : undefined, cur[k], path ? path + "." + k : k, out);
    }
  } else if (cur !== undefined && JSON.stringify(base) !== JSON.stringify(cur)) {
    out[path] = cur;
  }
}

async function putConfig(c, base) {
  const patch = {};
  diffLeaves(base || CFG || {}, c, "", patch);
  const keys = Object.keys(patch);
  if (!keys.length) return call("/api/v1/config");
  if (!keys.every((k) => k.includes("."))) return call("/api/v1/config", { config: c });
  return call("/api/v1/config", patch);
}

/// Fill the Settings form from a config document (the page's CFG). Called on
/// load and after an Apply, so a later Settings save starts from what was
/// actually applied instead of the copy from page open.
function fillSettingsFields(CFG) {
  const m = CFG.mqtt || {}, pr = CFG.prices || {}, so = CFG.solar || {},
        hw = CFG.hardware || {}, po = CFG.policy || {}, dv = CFG.device || {};
  if (ROLE === "bridge") po = (CFG.driver && CFG.driver.policy) || po;
  $("cfg_mqtt_on").checked = !!m.broker_url;
  $("cfg_mqtt_box").hidden = !$("cfg_mqtt_on").checked;
  $("cfg_mqtt_url").value = m.broker_url || "";
  $("cfg_mqtt_prefix").value = m.topic_prefix || "emaldo/powercore";
  $("cfg_mqtt_disc").value = String(m.ha_discovery !== false);
  $("cfg_mqtt_dprefix").value = m.discovery_prefix || "homeassistant";
  $("cfg_prices_enabled").value = String(!!pr.enabled);
  $("cfg_prices_area").value = pr.area || "";
  $("cfg_prices_currency").value = pr.currency || "EUR";
  setActiveCurrency(pr.currency || "EUR");
  $("cfg_prices_tz").value = pr.tz_offset_secs ?? 3600;
  $("cfg_prices_refresh").value = pr.refresh_secs ?? 21600;
  $("cfg_solar_enabled").value = String(!!so.enabled);
  $("cfg_solar_lat").value = so.latitude ?? "";
  $("cfg_solar_lon").value = so.longitude ?? "";
  $("cfg_solar_pr").value = so.performance_ratio ?? 0.8;
  renderSolarStrings(so.strings || []);
  $("cfg_reserve").value = po.reserve_percent ?? 15;
  $("cfg_absmin").value = po.absolute_min_percent ?? 10;
  if ($("cfg_fuse_limit")) $("cfg_fuse_limit").value = po.fuse_limit_a ?? 0;
  if ($("cfg_fuse_margin")) $("cfg_fuse_margin").value = po.fuse_margin_a ?? 1.0;
  const op = po.optimizer || {};
  $("cfg_opt_margin").value = op.reserve_margin_percent ?? 0;
  $("cfg_sleep").checked = !(po.sleep && po.sleep.enabled === false);
  $("cfg_opt_spread").value = op.min_spread_eur_kwh ?? 0.03;
  $("cfg_opt_eta").value = op.round_trip_eff ?? 0.9;
  $("cfg_opt_max").value = op.max_soc_percent ?? 100;
  const tf = op.tariff || {};
  $("cfg_tariff_enabled").value = String(!!tf.enabled);
  $("cfg_tariff_preset").value = tf.preset || "custom";
  $("cfg_tariff_markup").value = tf.import_markup_eur_kwh ?? 0;
  $("cfg_tariff_hourly_extra").value = tf.hourly_extra_eur_kwh ?? 0;
  $("cfg_tariff_vat").value = tf.vat_rate ?? 0;
  $("cfg_tariff_vat_import").checked = tf.vat_on_import !== false;
  $("cfg_tariff_export_fee").value = tf.export_fee_eur_kwh ?? 0;
  $("cfg_tariff_export_floor").value = tf.export_floor_eur_kwh ?? 0;
  $("cfg_planner").value = op.planner || "greedy";
  $("cfg_wear").value = op.wear_eur_per_kwh ?? 0;
  $("cfg_ev_no_discharge").checked = op.ev_no_discharge !== false;
  const sellSaved = !!op.sell_from_battery;
  $("cfg_sell_from_battery").checked = sellSaved;
  // A background config refresh must not undo a click on the Plan page that
  // has not been reflected here yet; only follow genuine changes.
  if ($("p_sell_from_battery") && (sellFromCfg === null || sellFromCfg !== sellSaved)) {
    $("p_sell_from_battery").checked = sellSaved;
  }
  sellFromCfg = sellSaved;
  updateDkRow();
  $("cfg_profile").value = hw.profile || "powercore2";
  $("cfg_can").value = String(!!hw.can_listen);
  $("cfg_can_poll").value = String(!!hw.can_poll);
  $("cfg_meter").value = String(!!hw.meter_enabled);
  $("cfg_poll").value = hw.poll_interval_secs ?? 5;
  $("cfg_device_name").value = dv.name || "Power Core";
  const ev = CFG.ev || {};
  if ($("cfg_ev_enabled")) $("cfg_ev_enabled").checked = !!ev.enabled;
  if ($("cfg_ev_mode")) $("cfg_ev_mode").value = ev.mode || "off";
  if ($("cfg_ev_max_a")) $("cfg_ev_max_a").value = ev.max_current_a ?? 8;
  if ($("cfg_ev_port")) $("cfg_ev_port").value = ev.port || "/dev/ttyCH9344USB4";
  if ($("cfg_ev_ramp_up")) $("cfg_ev_ramp_up").value = ev.ramp_up_secs ?? 30;
  if ($("cfg_ev_thermal_win")) $("cfg_ev_thermal_win").value = ev.thermal_window_secs ?? 120;
  if ($("ev_quick_mode")) $("ev_quick_mode").value = ev.mode || "off";
  if ($("ev_quick_max")) $("ev_quick_max").value = ev.max_current_a ?? 8;
  if ($("ev_quick_no_discharge")) $("ev_quick_no_discharge").checked = !!(op && op.ev_no_discharge);
  renderEvSchedule(ev);
  $("cfg_display").value = String(hw.display_enabled !== false);
  $("cfg_ups").checked = !!hw.display_ups_installed;
  $("cfg_brightness").value = hw.display_brightness ?? 50;
  $("cfg_bl_timeout").value = hw.display_backlight_timeout_secs ?? 60;
  if ($("p_reserve")) $("p_reserve").value = po.reserve_percent ?? 15;
  if ($("p_absmin")) $("p_absmin").value = po.absolute_min_percent ?? 10;
  // The Plan page's limits come from the policy too, so a reload shows the
  // applied cap (0 = no cap, shown as an empty "no limit" field).
  if ($("p_charge")) $("p_charge").value = po.charge_limit_w ?? 0;
  if ($("p_discharge")) $("p_discharge").value = po.discharge_limit_w ?? 0;
}

function renderSolarStrings(list) {
  const t = $("cfg_solar_strings");
  t.querySelectorAll("tr.ss").forEach((e) => e.remove());
  list.forEach((st) => {
    const tr = document.createElement("tr");
    tr.className = "ss";
    tr.innerHTML = '<td><input class="ss_name" value="' + esc(st.name || "") + '"></td>'
      + '<td><input class="ss_panels" type="number" value="' + (st.panels || 0) + '"></td>'
      + '<td><input class="ss_wp" type="number" value="' + (st.panel_wp || 0) + '"></td>'
      + '<td><input class="ss_tilt" type="number" value="' + (st.tilt_deg || 0) + '"></td>'
      + '<td><input class="ss_az" type="number" value="' + (st.azimuth_deg || 0) + '"></td>'
      + '<td><select class="ss_bi"><option value="true">yes</option><option value="false">no</option></select></td>'
      + '<td><button type="button" class="ghost rm">×</button></td>';
    t.appendChild(tr);
    tr.querySelector(".ss_bi").value = String(!!st.bifacial);
    const rm = tr.querySelector(".rm");
    if (rm) rm.addEventListener("click", () => tr.remove());
  });
}

function readSolarStrings() {
  const out = [];
  $("cfg_solar_strings").querySelectorAll("tr.ss").forEach((tr) => {
    const q = (cls) => tr.querySelector("." + cls);
    const val = (cls, d) => { const e = q(cls); return e ? e.value : d; };
    out.push({
      name: val("ss_name", ""),
      panels: parseInt(val("ss_panels", "0") || "0"),
      panel_wp: parseInt(val("ss_wp", "0") || "0"),
      tilt_deg: parseFloat(val("ss_tilt", "0") || "0"),
      azimuth_deg: parseFloat(val("ss_az", "0") || "0"),
      bifacial: (q("ss_bi") ? q("ss_bi").value : "false") === "true",
    });
  });
  return out;
}

// Dim the front-panel backlight from Settings without touching the rest of the
// config: the number input applies live (debounced) so the slider effect is
// visible on the battery before the full config is saved.
let blTimer = null;
function brightnessControls() {
  const el = $("cfg_brightness");
  if (!el || el.dataset.wired) return;
  el.dataset.wired = "1";
  el.addEventListener("input", () => {
    clearTimeout(blTimer);
    blTimer = setTimeout(async () => {
      const v = Math.max(0, Math.min(100, parseInt(el.value, 10) || 0));
      const r = await call("/api/v1/config", { "hardware.display_brightness": v });
      if (r.ok) msg("cfg_msg", "brightness set to " + v + "%", "");
    }, 350);
  });
}

async function saveSettings() {
  if (!CFG) return;
  const c = JSON.parse(JSON.stringify(CFG));
  const b = (id) => $(id).value === "true";
  const n = (id, d) => { const v = parseFloat($(id).value); return isNaN(v) ? d : v; };
  c.mqtt = Object.assign(c.mqtt || {}, {
    broker_url: $("cfg_mqtt_on").checked ? $("cfg_mqtt_url").value : "",
    topic_prefix: $("cfg_mqtt_prefix").value,
    ha_discovery: b("cfg_mqtt_disc"),
    discovery_prefix: $("cfg_mqtt_dprefix").value,
  });
  c.prices = Object.assign(c.prices || {}, {
    enabled: b("cfg_prices_enabled"), area: $("cfg_prices_area").value,
    currency: $("cfg_prices_currency").value, tz_offset_secs: n("cfg_prices_tz", 3600),
    refresh_secs: n("cfg_prices_refresh", 21600),
  });
  const so = c.solar || {};
  so.enabled = b("cfg_solar_enabled");
  so.latitude = n("cfg_solar_lat", 0);
  so.longitude = n("cfg_solar_lon", 0);
  so.performance_ratio = n("cfg_solar_pr", 0.8);
  so.strings = readSolarStrings();
  c.solar = so;
  const pol = c.policy || {};
  pol.reserve_percent = n("cfg_reserve", 15);
  pol.absolute_min_percent = n("cfg_absmin", 10);
  if ($("cfg_fuse_limit")) pol.fuse_limit_a = n("cfg_fuse_limit", 0);
  if ($("cfg_fuse_margin")) pol.fuse_margin_a = n("cfg_fuse_margin", 1.0);
  pol.sleep = Object.assign(pol.sleep || {}, { enabled: $("cfg_sleep").checked });
  pol.optimizer = Object.assign(pol.optimizer || {}, {
    min_spread_eur_kwh: n("cfg_opt_spread", 0.03),
    round_trip_eff: n("cfg_opt_eta", 0.9), max_soc_percent: n("cfg_opt_max", 100),
    planner: $("cfg_planner").value,
    wear_eur_per_kwh: n("cfg_wear", 0),
    reserve_margin_percent: n("cfg_opt_margin", 0),
    ev_no_discharge: $("cfg_ev_no_discharge").checked,
    sell_from_battery: $("cfg_sell_from_battery").checked,
    tariff: Object.assign((pol.optimizer && pol.optimizer.tariff) || {}, {
      enabled: b("cfg_tariff_enabled"),
      preset: $("cfg_tariff_preset").value,
      import_markup_eur_kwh: n("cfg_tariff_markup", 0),
      hourly_extra_eur_kwh: n("cfg_tariff_hourly_extra", 0),
      vat_rate: n("cfg_tariff_vat", 0),
      vat_on_import: $("cfg_tariff_vat_import").checked,
      export_fee_eur_kwh: n("cfg_tariff_export_fee", 0),
      export_floor_eur_kwh: n("cfg_tariff_export_floor", 0),
    }),
  });
  c.policy = pol;
  c.hardware = Object.assign(c.hardware || {}, {
    profile: $("cfg_profile").value,
    can_listen: b("cfg_can"), can_poll: b("cfg_can_poll"), meter_enabled: b("cfg_meter"),
    poll_interval_secs: n("cfg_poll", 5), display_enabled: b("cfg_display"),
    display_ups_installed: $("cfg_ups").checked,
    display_brightness: Math.max(0, Math.min(100, n("cfg_brightness", 50))),
    display_backlight_timeout_secs: Math.max(0, n("cfg_bl_timeout", 60)),
  });
  c.device = Object.assign(c.device || {}, { name: $("cfg_device_name").value });
  if ($("cfg_ev_enabled")) {
    c.ev = Object.assign(c.ev || {}, {
      enabled: $("cfg_ev_enabled").checked,
      mode: $("cfg_ev_mode").value,
      max_current_a: Math.max(6, Math.min(16, Math.round(n("cfg_ev_max_a", 8)))),
      port: $("cfg_ev_port").value || "/dev/ttyCH9344USB4",
      ramp_up_secs: Math.max(5, Math.round(n("cfg_ev_ramp_up", 30))),
      thermal_window_secs: Math.max(10, Math.round(n("cfg_ev_thermal_win", 120))),
    });
  }
  const r = await putConfig(c);
  const j = r.j || {};
  msg("cfg_msg", r.ok ? "saved" : ("failed: " + (j.error || r.status)), r.ok ? "" : "warn");
  if (r.ok) { CFG = j; $("s_cfg").textContent = JSON.stringify(j, null, 2); }
}

// Country presets, mirroring TariffConfig::preset_values() in tariff.rs.
// Selecting one fills the fields a new install should not have to work out
// (VAT, typical grid tariff, export fee); the user still edits them freely.
const TARIFF_PRESETS = {
  dk: { preset: "dk", import_markup_eur_kwh: 0.05, import_markup_spot_share: 0, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0165, vat_rate: 0.25, vat_on_import: true, export_fee_eur_kwh: 0.01, export_floor_eur_kwh: 0.0 },
  se: { preset: "se", import_markup_eur_kwh: 0.056, import_markup_spot_share: 0.05, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0, vat_rate: 0.25, vat_on_import: true, export_fee_eur_kwh: 0.01, export_floor_eur_kwh: 0.0 },
  fi: { preset: "fi", import_markup_eur_kwh: 0.40, import_markup_spot_share: 0, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0, vat_rate: 0.255, vat_on_import: true, export_fee_eur_kwh: 0.01, export_floor_eur_kwh: 0.0 },
};

function applyTariffPreset() {
  const p = TARIFF_PRESETS[$("cfg_tariff_preset").value];
  if (!p) return;
  $("cfg_tariff_enabled").value = "true";
  $("cfg_tariff_markup").value = p.import_markup_eur_kwh;
  if (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.tariff) {
    CFG.policy.optimizer.tariff.import_markup_spot_share = p.import_markup_spot_share;
    CFG.policy.optimizer.tariff.hourly_grid_share = p.hourly_grid_share;
  }
  $("cfg_tariff_hourly_extra").value = p.hourly_extra_eur_kwh;
  $("cfg_tariff_vat").value = p.vat_rate;
  $("cfg_tariff_vat_import").checked = p.vat_on_import;
  $("cfg_tariff_export_fee").value = p.export_fee_eur_kwh;
  $("cfg_tariff_export_floor").value = p.export_floor_eur_kwh;
  updateDkRow();
  msg("cfg_msg", "filled in typical " + $("cfg_tariff_preset").selectedOptions[0].text + " values — check them against your bill and save", "");
}

function updateDkRow() {
  const area = ($("cfg_prices_area").value || "").toUpperCase();
  const dk = area.startsWith("DK");
  const row = $("eds_row");
  if (row) row.style.display = dk ? "" : "none";
  const extra = $("tariff_extra_row");
  if (extra) extra.style.display = dk ? "" : "none";
}

function wireDriverSettings() {
  $("cfg_mqtt_on").addEventListener("change", () => { $("cfg_mqtt_box").hidden = !$("cfg_mqtt_on").checked; });
  $("discover-broker").addEventListener("click", async () => {
    const r = await call("/api/v1/broker");
    const j = r.j || {};
    if (j.found) { $("cfg_mqtt_url").value = j.broker_url; msg("cfg_mqtt_hint", "found broker at " + j.candidate); }
    else { if (j.suggested && !$("cfg_mqtt_url").value) $("cfg_mqtt_url").value = j.suggested; msg("cfg_mqtt_hint", "no broker found locally; using a guess — edit if needed", "warn"); }
  });
  $("add-string").addEventListener("click", () => renderSolarStrings([...readSolarStrings(), { name: "", panels: 0, panel_wp: 0, tilt_deg: 30, azimuth_deg: 180, bifacial: false }]));
  $("save-settings").addEventListener("click", saveSettings);
  $("reload-config").addEventListener("click", loadConfig);
  if ($("cfg_prices_area")) $("cfg_prices_area").addEventListener("input", updateDkRow);
  if ($("cfg_tariff_preset")) $("cfg_tariff_preset").addEventListener("change", applyTariffPreset);
  if ($("geo-go")) $("geo-go").addEventListener("click", async () => {
    const address = $("geo_addr").value.trim();
    if (!address) { msg("geo_msg", "enter an address", "warn"); return; }
    msg("geo_msg", "looking up…");
    const r = await call("/api/v1/geocode", { address, apply: true });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("geo_msg", "set to " + j.result.latitude.toFixed(4) + ", " + j.result.longitude.toFixed(4) + " — " + (j.result.display_name || ""));
      $("cfg_solar_lat").value = j.result.latitude.toFixed(5);
      $("cfg_solar_lon").value = j.result.longitude.toFixed(5);
      await loadConfig();
    } else { msg("geo_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("solar-backfill")) $("solar-backfill").addEventListener("click", async () => {
    msg("geo_msg", "fetching history…");
    const r = await call("/api/v1/solar/backfill", { days: 14 });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("geo_msg", j.result.learned
        ? "calibrated from " + j.result.samples + " samples (scale " + (j.result.global || 1).toFixed(2) + ")"
        : "too little data to calibrate yet");
    } else if (r.status === 429) { msg("geo_msg", "rate limited — try again in a bit", "warn"); }
    else { msg("geo_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("metno-check")) $("metno-check").addEventListener("click", async () => {
    msg("geo_msg", "checking…");
    const r = await call("/api/v1/weather/metno");
    const j = r.j || {};
    if (r.ok && j.points && j.points.length) {
      const p = j.points[0];
      msg("geo_msg", "MET Norway: " + (p.air_temp_c != null ? p.air_temp_c.toFixed(1) + " °C" : "?") + ", cloud " + (p.cloud_pct != null ? Math.round(p.cloud_pct) + "%" : "?"));
    } else if (r.status === 429) { msg("geo_msg", "rate limited — try again in a bit", "warn"); }
    else { msg("geo_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("eds-fetch")) $("eds-fetch").addEventListener("click", async () => {
    const owner = $("eds_owner").value.trim();
    if (!owner) { msg("eds_msg", "enter your exact netselskab name", "warn"); return; }
    msg("eds_msg", "fetching tariff…");
    const r = await call("/api/v1/tariff/dk", { owner });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("eds_msg", "stored tariff for " + j.result.owner + " (mean " + (j.result.mean_eur_kwh || 0).toFixed(3) + " EUR/kWh)");
      await loadConfig();
    } else if (r.status === 429) { msg("eds_msg", "rate limited — try again in a minute", "warn"); }
    else { msg("eds_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("backtest-run")) $("backtest-run").addEventListener("click", async () => {
    msg("backtest_msg", "running…");
    const r = await call("/api/v1/backtest");
    const j = r.j || {};
    if (r.ok && j.no_battery) {
      const f = (x) => (x == null ? "?" : x.toFixed(2));
      const pfx = activeCur === "EUR" ? "€" : (activeCur + " ");
      msg("backtest_msg", "no battery " + pfx + f(j.no_battery.cost_eur) + " · greedy " + pfx + f(j.greedy.cost_eur)
        + " (saves " + pfx + f(j.greedy_saving_eur) + ") · DP " + pfx + f(j.dp.cost_eur) + " (saves " + pfx + f(j.dp_saving_eur)
        + "; DP vs greedy " + pfx + f(j.dp_vs_greedy_eur) + ")");
    } else { msg("backtest_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  $("do-walk").addEventListener("click", async () => {
    msg("walk-msg", "running…");
    const r = await call("/api/v1/walk", {});
    msg("walk-msg", r.ok ? "started — result in Events" : "failed: " + r.status, r.ok ? "" : "warn");
  });
}

async function applyPolicy() {
  const opt = $("p_mode").value;
  const mode = planOptMode(opt);
  const planner = planOptPlanner(opt);
  const p = { mode, charge: +$("p_charge").value || 0, discharge: +$("p_discharge").value || 0, reserve: +$("p_reserve").value || 0,
    absmin: $("p_absmin") ? (+$("p_absmin").value || 0) : null };
  // Persist the planner choice (only meaningful for the Cost Optimizer) so the
  // policy loop uses it. Dotted key updates just this field.
  // The current choice, so the apply message is right even when the planner
  // was already saved (set_mode below carries it for the driver role).
  const appLabel = planner === "dp" ? "full optimal plan" : "quick plan";
  // Driver role: save only the planner through the config (the set_mode
  // command below carries the mode+planner together). Bridge role: the
  // policy command saves both into the driver table.
  if (mode === "optimize" && ROLE !== "bridge") {
    postSetting("/api/v1/config", { "policy.optimizer.planner": planner }, "p-msg",
      "applied — " + appLabel + " selected");
  }
  if (ROLE === "bridge") {
    // The bridge role is the page server here, and on this box the *driver*
    // owns the hardware policy (the vendor app is parked). Save the policy
    // into the shared document so the reload and the running engine agree;
    // the bridge's own policy.* keys are set as well so a vendor-mode box
    // behaves the same.
    planAppying = true;
    const body = { "policy.mode": mode, "policy.reserve_percent": p.reserve };
    if (mode === "optimize") {
      body["policy.optimizer.planner"] = planner;
      body["driver.policy.mode"] = mode;
      body["driver.policy.optimizer.planner"] = planner;
    } else {
      body["driver.policy.mode"] = mode;
    }
    body["driver.policy.reserve_percent"] = p.reserve;
    if (p.absmin !== null) body["driver.policy.absolute_min_percent"] = p.absmin;
    call("/api/v1/config", body).then((r) => {
      const j = r.j || {};
      planAppying = false;
      const rej = (j.rejected || []).length ? " (not applied: " + j.rejected.join(", ") + ")" : "";
      msg("p-msg", r.ok ? "applied — " + (mode === "optimize" ? appLabel : mode) + rej
                       : "failed: " + (j.error || r.status), r.ok && !rej ? "" : "warn");
      onPolicyApplied();
      if (r.ok) setTimeout(() => { planInited = false; loadStatus(); }, 800);
    });
    return;
  }
  // One save for the whole policy, then let the engine pick it up: this used
  // to be a chain of set_mode/set_charge_limit/set_discharge_limit/dotted
  // config writes, each one a separate read-modify-write of the same file (and
  // the selectors' previous values were re-applied until the engine's next
  // tick). The whole document also carries reserve, absolute min and
  // selling-to-grid, so nothing is left behind after a reload.
  planAppying = true;
  msg("p-msg", "applying…");
  // Load the current document fresh; CFG may be the copy loaded at page open.
  const cr = await call("/api/v1/config");
  const base = (cr.ok && cr.j) ? cr.j : CFG;
  if (!base || typeof base !== "object" || !base.policy) {
    msg("p-msg", "could not read the current settings — not applied", "warn");
    planAppying = false;
    return;
  }
  const c = JSON.parse(JSON.stringify(base));
  c.policy = Object.assign(c.policy || {}, {
    mode,
    reserve_percent: p.reserve,
    charge_limit_w: p.charge,
    discharge_limit_w: p.discharge,
  });
  if (mode === "optimize") c.policy.optimizer = Object.assign(c.policy.optimizer || {}, { planner });
  if (p.absmin !== null) c.policy.absolute_min_percent = p.absmin;
  if ($("p_sell_from_battery")) c.policy.optimizer = Object.assign(c.policy.optimizer || {}, { sell_from_battery: $("p_sell_from_battery").checked });
  const r = await putConfig(c, base);
  const j = r.j || {};
  msg("p-msg", r.ok ? "applied — " + (mode === "optimize" ? appLabel : mode) : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
  planAppying = false;
  if (r.ok) {
    CFG = j;
    fillSettingsFields(j);
    // What the page shows from now on is the applied policy, so a reload
    // shows these values rather than the copy from page open.
    savePagePolicyView({ mode, planner, reserve: p.reserve, absmin: p.absmin, sell: $("p_sell_from_battery") ? $("p_sell_from_battery").checked : null });
    onPolicyApplied();
    // Confirm against the engine once its next tick has run.
    setTimeout(loadStatus, 1500);
  }
}

// Keep the in-memory config the page renders from in step with an applied
// policy (the Settings pane and the Sell box read CFG.policy).
function savePagePolicyView(v) {
  lastAppliedMode = v.mode;
  lastAppliedPlanner = v.mode === "optimize" ? v.planner : null;
  if (!CFG) return;
  CFG.policy = Object.assign(CFG.policy || {}, { mode: v.mode });
  CFG.policy.reserve_percent = v.reserve;
  if (v.absmin !== null) CFG.policy.absolute_min_percent = v.absmin;
  const op = Object.assign(CFG.policy.optimizer || {}, { planner: v.planner });
  if (v.sell !== null) op.sell_from_battery = v.sell;
  CFG.policy.optimizer = op;
  if (v.sell !== null) sellFromCfg = v.sell;
}

// ---------------------------------------------------------------- events / logs

async function loadEvents() {
  const r = await call("/api/v1/events");
  if (!r.ok || !Array.isArray(r.j)) return;
  $("s_events").textContent = r.j.map((e) =>
    new Date((e.time || e.ts) * 1000).toLocaleString() + " [" + (e.level || e.lvl) + "] " + (e.source || e.tag) + ": " + (e.message || e.msg)
  ).join("\n") || "(no events yet)";
  setTimeout(loadEvents, 15000);
  setTimeout(loadHistory, 120000);
}

async function loadLogs() {
  const q = encodeURIComponent($("logq").value || "");
  const r = await call("/api/v1/logs?n=300&q=" + q);
  const j = r.j || {};
  const lines = (j.lines || []).concat((j.events || []).map((e) => `[ev] ${new Date(e.ts * 1000).toLocaleTimeString()} ${e.lvl} ${e.tag}: ${e.msg}`));
  $("log").textContent = r.ok ? lines.join("\n") : ((j.error || ("HTTP " + r.status)) + " — the driver role writes events, not a log file");
}

// ---------------------------------------------------------------- wiring

document.querySelectorAll("nav button").forEach((b) => b.addEventListener("click", () => {
  if (b.id === "adv-toggle") { setAdv(!advOn()); return; }
  document.querySelectorAll("nav button").forEach((x) => { if (x.id !== "adv-toggle") x.classList.toggle("on", x === b); });
  show(b.dataset.tab);
  if (b.dataset.tab === "schedule") loadSchedule();
  if (b.dataset.tab === "settings") { if (ROLE === "bridge") { loadSchema(); fillSettingsForm(snap && snap.telemetry); } else loadConfig(); }
  if (b.dataset.tab === "system") { if (ROLE === "bridge") loadSystem(); }
  if (b.dataset.tab === "logs") loadLogs();
  if (b.dataset.tab === "plan") loadStatus();
}));

$("do-setup").addEventListener("click", doSetup);
$("do-login").addEventListener("click", doLogin);
$("li_pw").addEventListener("keydown", (e) => { if (e.key === "Enter") doLogin(); });
$("logout").addEventListener("click", doLogout);
$("apply-policy").addEventListener("click", applyPolicy);
// Selecting a different mode/model previews it (nothing is applied until the
// user clicks Apply policy).
if ($("p_mode")) $("p_mode").addEventListener("change", () => { refreshPlanView(); });
// Selling to grid changes what the optimiser is allowed to plan, so save it
// (dotted config key) and redraw the currently-selected model.
if ($("p_sell_from_battery")) $("p_sell_from_battery").addEventListener("change", async () => {
  const on = $("p_sell_from_battery").checked;
  if ($("cfg_sell_from_battery")) $("cfg_sell_from_battery").checked = on;
  sellFromCfg = on;
  await call("/api/v1/config", { "policy.optimizer.sell_from_battery": on });
  if (CFG && CFG.policy && CFG.policy.optimizer) CFG.policy.optimizer.sell_from_battery = on;
  previewPlan = null;
  refreshPlanView();
});
$("switch-role-all").addEventListener("click", async () => {
  const target = ROLE === "bridge" ? "driver" : "bridge";
  if (!confirm("Hand the box to the " + target + " role? The vendor app is parked for the driver role; the page reloads on the same address.")) return;
  msg("role-msg", "switching…");
  const r = await call("/api/v1/role", { role: target });
  const j = r.j || {};
  msg("role-msg", r.ok && j.ok ? "starting " + j.unit : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  if (r.ok && j.ok) setTimeout(() => location.reload(), 6000);
});
$("restart-service").addEventListener("click", async () => {
  if (!confirm("Restart this service (the bridge stops for a few seconds)?")) return;
  await call("/api/v1/restart", { target: "bridge" });
  msg("sys-msg", "restarting…");
  setTimeout(() => location.reload(), 5000);
});
$("save-config").addEventListener("click", async () => {
  const body = {};
  document.querySelectorAll("#config input").forEach((i) => {
    const k = i.id.slice(4);
    body[k] = /^\d+$/.test(i.value) ? +i.value : i.value;
  });
  const r = await call("/api/v1/config", body);
  const j = r.j || {};
  msg("cfg-msg2", r.ok ? "saved" + (j.rejected && j.rejected.length ? " (rejected: " + j.rejected.join(", ") + ")" : "") : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
});
$("save-pw").addEventListener("click", async () => {
  const r = await call("/api/v1/password", { current: $("pw-cur").value, new: $("pw-new").value });
  const j = r.j || {};
  msg("pw-msg", r.ok ? "password changed" : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
  $("pw-cur").value = ""; $("pw-new").value = "";
});
$("log-refresh").addEventListener("click", loadLogs);
$("logq").addEventListener("keydown", (e) => { if (e.key === "Enter") loadLogs(); });

// ---- Built-in EV charger UI (Fas 5) ----------------------------------------
let EV_SLOTS = new Array(96).fill(false);

function renderEvCard(ev) {
  if (!$("ev_status")) return;
  if (!ev || !ev.enabled) {
    $("ev_status").textContent = "disabled";
    $("ev_power").textContent = "0 W";
    $("ev_current").textContent = "0.0 A";
    $("ev_target").textContent = "–";
    $("ev_temp").textContent = "–";
    $("ev_reason").textContent = "Enable EV charger in Settings to poll /dev/ttyCH9344USB4.";
    return;
  }
  const st = ev.status || (ev.online ? "connected" : "offline");
  $("ev_status").textContent = st;
  $("ev_power").textContent = Math.round(ev.power_w || 0) + " W";
  const cur = (ev.current_a || [0, 0, 0]).map((x) => Number(x || 0).toFixed(1));
  $("ev_current").textContent = cur.join(" / ") + " A";
  $("ev_target").textContent = (ev.target_ampere || 0) + " / " + (ev.max_ampere || 0) + " A";
  $("ev_temp").textContent = ev.online
    ? (Number(ev.relay_temp_c || 0).toFixed(1) + " / " + Number(ev.pcb_temp_c || 0).toFixed(1) + " °C")
    : "–";
  $("ev_reason").textContent = (ev.reason || "–") + (ev.sw_version ? " · " + ev.sw_version : "");
}

function renderEvSchedule(ev) {
  const host = $("ev_slots");
  if (!host) return;
  const src = (ev && Array.isArray(ev.schedule_slots) && ev.schedule_slots.length === 96)
    ? ev.schedule_slots.map(Boolean)
    : new Array(96).fill(false);
  EV_SLOTS = src;
  if ($("ev_sched_repeat")) $("ev_sched_repeat").checked = !(ev && ev.repeat_daily === false);
  host.innerHTML = "";
  for (let i = 0; i < 96; i++) {
    const h = String(Math.floor(i / 4)).padStart(2, "0");
    const m = String((i % 4) * 15).padStart(2, "0");
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = EV_SLOTS[i] ? "primary" : "ghost";
    btn.style.padding = "4px 6px";
    btn.style.fontSize = "11px";
    btn.textContent = h + ":" + m + (EV_SLOTS[i] ? " ON" : "");
    btn.addEventListener("click", () => {
      EV_SLOTS[i] = !EV_SLOTS[i];
      btn.className = EV_SLOTS[i] ? "primary" : "ghost";
      btn.textContent = h + ":" + m + (EV_SLOTS[i] ? " ON" : "");
    });
    host.appendChild(btn);
  }
}

function wireEvUi() {
  if ($("ev_quick_apply")) {
    $("ev_quick_apply").addEventListener("click", async () => {
      if (!CFG) await loadConfig();
      const c = JSON.parse(JSON.stringify(CFG || {}));
      const mode = $("ev_quick_mode").value;
      const maxA = Math.max(6, Math.min(16, Math.round(Number($("ev_quick_max").value) || 8)));
      c.ev = Object.assign(c.ev || {}, { enabled: true, mode, max_current_a: maxA });
      if ($("ev_quick_no_discharge")) {
        c.policy = c.policy || {};
        c.policy.optimizer = Object.assign(c.policy.optimizer || {}, {
          ev_no_discharge: $("ev_quick_no_discharge").checked,
        });
      }
      const r = await putConfig(c);
      const j = r.j || {};
      msg("ev_quick_msg", r.ok ? ("saved: " + mode + " @ " + maxA + " A") : ("failed: " + (j.error || r.status)), r.ok ? "" : "warn");
      if (r.ok) { CFG = j; fillSettingsFields(j); }
    });
  }
  if ($("ev_quick_no_discharge")) {
    $("ev_quick_no_discharge").addEventListener("change", async () => {
      if (!CFG) await loadConfig();
      const c = JSON.parse(JSON.stringify(CFG || {}));
      const checked = $("ev_quick_no_discharge").checked;
      c.policy = c.policy || {};
      c.policy.optimizer = Object.assign(c.policy.optimizer || {}, { ev_no_discharge: checked });
      const r = await putConfig(c);
      const j = r.j || {};
      msg("ev_quick_msg", r.ok ? (checked ? "won't discharge into car" : "may discharge into car") : ("failed: " + (j.error || r.status)), r.ok ? "" : "warn");
      if (r.ok) { CFG = j; fillSettingsFields(j); }
    });
  }
  if ($("ev_sched_night")) {
    $("ev_sched_night").addEventListener("click", () => {
      EV_SLOTS = EV_SLOTS.map((_, i) => i < 24);
      renderEvSchedule({ schedule_slots: EV_SLOTS, repeat_daily: $("ev_sched_repeat").checked });
    });
  }
  if ($("ev_sched_all")) {
    $("ev_sched_all").addEventListener("click", () => {
      EV_SLOTS = new Array(96).fill(true);
      renderEvSchedule({ schedule_slots: EV_SLOTS, repeat_daily: $("ev_sched_repeat").checked });
    });
  }
  if ($("ev_sched_clear")) {
    $("ev_sched_clear").addEventListener("click", () => {
      EV_SLOTS = new Array(96).fill(false);
      renderEvSchedule({ schedule_slots: EV_SLOTS, repeat_daily: $("ev_sched_repeat").checked });
    });
  }
  if ($("save-ev-schedule")) {
    $("save-ev-schedule").addEventListener("click", async () => {
      if (!CFG) await loadConfig();
      const c = JSON.parse(JSON.stringify(CFG || {}));
      const repeat = $("ev_sched_repeat").checked;
      c.ev = Object.assign(c.ev || {}, {
        schedule_slots: EV_SLOTS.slice(0, 96),
        repeat_daily: repeat,
        schedule_until: repeat ? 0 : (Math.floor(Date.now() / 1000) + 86400),
      });
      const r = await putConfig(c);
      const j = r.j || {};
      msg("ev-sched-msg", r.ok ? "EV schedule saved" : ("failed: " + (j.error || r.status)), r.ok ? "" : "warn");
      if (r.ok) { CFG = j; }
    });
  }
}

wireBridgeSettings();
wireDriverSettings();
wireEvUi();
try { setAdv(localStorage.getItem("emaldo_adv") === "1"); } catch (e) {}
boot();
