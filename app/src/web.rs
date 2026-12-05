// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Web UI + REST API. Hand-rolled HTTP/1.1 over TLS (rustls) or plain TCP.
// Auth: bearer token or session cookie; everything except
// /api/v1/setup (first boot only) and /api/v1/login requires auth once the
// admin password is set. Phase 1 is read-only: /api/v1/cmd only accepts
// diagnostic commands (slave walk); there are no control actions.

use crate::config::{self, Store as ConfigStore};
use crate::telemetry::Store as TelemStore;
use crate::util;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// One page for both roles; the bridge embeds the very same file.
static INDEX_HTML: &[u8] = include_bytes!("web/index.html");
// The page loads its script as `/app.js`; without this route the document
// renders and the script 404s (driver mode showed an empty page).
static APP_JS: &str = include_str!("web/app.js");
static MANIFEST: &[u8] = include_bytes!("../static/manifest.webmanifest");
static SW_JS: &[u8] = include_bytes!("../static/sw.js");
static ICON_SVG: &[u8] = include_bytes!("../static/icon.svg");

/// Command handler shared by the REST API and MQTT cmd topics.
pub type CmdHandler =
    Arc<dyn Fn(&str, &serde_json::Value) -> Result<String, String> + Send + Sync>;

pub struct WebServer {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    sessions: Mutex<HashMap<String, Instant>>,
    started: Instant,
    on_config_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_cmd: Mutex<Option<CmdHandler>>,
    tls: Option<Arc<rustls::ServerConfig>>,
    /// Last external-call time per rate-limit bucket (key = route/host), so the
    /// keyless upstreams (EDS, Nominatim, MET Norway, Open-Meteo) are not
    /// hammered. Their terms forbid aggressive polling.
    ext_calls: Mutex<HashMap<&'static str, Instant>>,
}

impl WebServer {
    pub fn new(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Arc<WebServer> {
        Arc::new(WebServer {
            cfg,
            telem,
            sessions: Mutex::new(HashMap::new()),
            started: Instant::now(),
            on_config_change: Mutex::new(None),
            on_cmd: Mutex::new(None),
            tls,
            ext_calls: Mutex::new(HashMap::new()),
        })
    }

    /// Rate-limit an external call bucket. Returns `Ok(())` and records the
    /// call when allowed, or `Err(seconds_remaining)` when too soon.
    fn allow_ext_call(&self, bucket: &'static str, min: Duration) -> Result<(), u64> {
        let mut map = self.ext_calls.lock().unwrap();
        let now = Instant::now();
        if let Some(&last) = map.get(bucket) {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < min {
                let wait = (min - elapsed).as_secs().max(1);
                return Err(wait);
            }
        }
        map.insert(bucket, now);
        Ok(())
    }

    pub fn set_on_config_change(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.on_config_change.lock().unwrap() = Some(f);
    }

    pub fn set_on_cmd(&self, f: CmdHandler) {
        *self.on_cmd.lock().unwrap() = Some(f);
    }

    pub fn start(self: &Arc<Self>, addr: &str) -> Result<(), String> {
        let listener = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        let me = self.clone();
        std::thread::Builder::new()
            .name("web".into())
            .spawn(move || loop {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        // Same boundary as the bridge role: an operator page is
                        // for the LAN, and the CELLULAR address counts as
                        // outside it.
                        let web = me.cfg.get().web.clone();
                        if web.lan_only && !crate::bridge::config::lan_allowed(&web.lan_cidrs, peer.ip()) {
                            me.telem.add_event("warn", "web", format!("refused {peer}: outside lan_cidrs"));
                            drop(stream);
                            continue;
                        }
                        let me = me.clone();
                        std::thread::spawn(move || me.handle_conn(stream));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn handle_conn(&self, mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_nodelay(true);
        if let Some(tls_cfg) = &self.tls {
            if let Ok(conn) = rustls::ServerConnection::new(tls_cfg.clone()) {
                let mut tls_stream = rustls::StreamOwned::new(conn, stream);
                // Drive the handshake explicitly so a broken client
                // doesn't hang the reader.
                while tls_stream.conn.is_handshaking() {
                    match tls_stream.conn.complete_io(&mut tls_stream.sock) {
                        Ok(_) => {}
                        Err(_) => return,
                    }
                }
                self.serve(&mut tls_stream, true);
            }
        } else {
            self.serve(&mut stream, false);
        }
    }

    /// Plain-HTTP listener for LAN use (`web.http_listen_addr`). Always
    /// enforces the loopback/`lan_cidrs` boundary, whatever `lan_only`
    /// says: a credential-carrying page without TLS stays on the LAN.
    pub fn start_http(self: &Arc<Self>, addr: &str) -> Result<(), String> {
        let listener = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        let me = self.clone();
        std::thread::Builder::new()
            .name("web-http".into())
            .spawn(move || loop {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        let web = me.cfg.get().web.clone();
                        if !crate::bridge::config::lan_allowed(&web.lan_cidrs, peer.ip()) {
                            me.telem.add_event("warn", "web", format!("http: refused {peer}: outside lan_cidrs"));
                            drop(stream);
                            continue;
                        }
                        let me = me.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                            let _ = stream.set_nodelay(true);
                            let mut s = stream;
                            me.serve(&mut s, false);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `secure` = the connection is TLS; it only controls the cookie's
    /// `Secure` attribute (browsers refuse Secure cookies over HTTP).
    fn serve<S: Read + Write>(&self, stream: &mut S, secure: bool) {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.is_empty() {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        // Headers
        let mut headers = HashMap::new();
        let mut content_len = 0usize;
        loop {
            let mut h = String::new();
            match reader.read_line(&mut h) {
                Ok(0) => return,
                Err(_) => return,
                Ok(_) => {}
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim().to_string();
                if k == "content-length" {
                    content_len = v.parse().unwrap_or(0);
                }
                headers.insert(k, v);
            }
        }
        if content_len > 64 * 1024 {
            let _ = respond(reader.get_mut(), 413, "application/json", br#"{"error":"too large"}"#);
            return;
        }
        let mut body = vec![0u8; content_len];
        if content_len > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        let stream = reader.get_mut();
        match (method.as_str(), path.as_str()) {
            ("GET", "/") | ("GET", "/index.html") => {
                let _ = respond(stream, 200, "text/html; charset=utf-8", INDEX_HTML);
            }
            ("GET", "/app.js") => {
                let _ = respond(stream, 200, "application/javascript", APP_JS.as_bytes());
            }
            ("GET", "/manifest.webmanifest") | ("GET", "/manifest.json") => {
                let _ = respond(stream, 200, "application/manifest+json", MANIFEST);
            }
            ("GET", "/sw.js") => {
                let _ = respond(stream, 200, "text/javascript", SW_JS);
            }
            ("GET", "/icon.svg") => {
                let _ = respond(stream, 200, "image/svg+xml", ICON_SVG);
            }
            // Shared surface: the same paths answer in both roles so one page
            // serves either. The bridge role implements them in bridge/ui.rs.
            ("GET", "/api/v1/config") => self.api_config(stream, &headers, b"{}"),
            ("POST", "/api/v1/config") => self.api_config(stream, &headers, &body),
            ("GET", "/api/v1/role") => {
                let body = serde_json::json!({
                    "role": "driver",
                    "setup_required": self.cfg.get().admin.password_hash.is_empty(),
                    "authed": self.authed(&headers),
                });
                let _ = respond_json(stream, 200, &body);
            }
            ("POST", "/api/v1/login") => self.handle_login(stream, &body, secure),
            ("POST", "/api/v1/setup") => self.handle_setup(stream, &body),
            ("GET", "/api/v1/schedule") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let p = self.cfg.get().policy;
                let (high, low) = (p.override_high, p.override_low);
                let slots: Vec<u8> = if p.override_slots.is_empty() {
                    vec![lce_proto::cmds::SLOT_NONE; lce_proto::cmds::SLOTS_PER_DAY]
                } else {
                    p.override_slots.clone()
                };
                let labels: Vec<String> = slots
                    .iter()
                    .map(|s| lce_proto::cmds::slot_label(*s, low, high))
                    .collect();
                let body = serde_json::json!({
                    "high": high,
                    "low": low,
                    "enable": if p.override_slots.is_empty() { 0 } else { 1 },
                    "repeat": p.override_repeat,
                    "until": p.override_until,
                    "slots": slots,
                    "labels": labels,
                    "updated": null,
                    "source": "driver policy",
                    "actions": ["none", "idle", "charge-low", "charge-high", "charge-100", "discharge-low", "discharge-high"],
                });
                let _ = respond_json(stream, 200, &body);
            }
            ("POST", "/api/v1/schedule") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = respond(stream, 400, "application/json", br#"{"error":"bad json"}"#);
                        return;
                    }
                };
                let high = req["high"].as_u64().unwrap_or(72) as u8;
                let low = req["low"].as_u64().unwrap_or(20) as u8;
                let enable = req["enable"].as_u64().unwrap_or(0) != 0;
                // One-shot by default: the table runs 24 h (every slot once),
                // then the policy loop clears it. repeat=1 keeps it daily.
                let repeat = req["repeat"].as_bool().unwrap_or_else(|| req["repeat"].as_u64().unwrap_or(0) != 0);
                if high > 100 || low > 100 || high < low {
                    let _ = respond(stream, 400, "application/json",
                        br#"{"ok":false,"error":"markers must be 0-100 with high >= low"}"#);
                    return;
                }
                // Same input shape as the bridge: raw slot bytes or named
                // actions resolved against the markers. Disabling
                // (enable=0) may omit the table entirely.
                let raw = req["slots"].as_array().cloned().unwrap_or_default();
                let slots: Vec<u8> = raw
                    .iter()
                    .map(|s| match s {
                        serde_json::Value::Number(n) => n.as_u64().unwrap_or(0x80) as u8,
                        serde_json::Value::String(t) => {
                            lce_proto::cmds::slot_action(t, low, high)
                                .unwrap_or(lce_proto::cmds::SLOT_NONE)
                        }
                        _ => lce_proto::cmds::SLOT_NONE,
                    })
                    .collect();
                if enable && slots.len() != lce_proto::cmds::SLOTS_PER_DAY {
                    let _ = respond(stream, 400, "application/json", format!(
                        r#"{{"ok":false,"error":"{} slots: expected 96"}}"#, slots.len()).as_bytes());
                    return;
                }
                let mut cfg = self.cfg.get();
                cfg.policy.override_high = high;
                cfg.policy.override_low = low;
                cfg.policy.override_slots = if enable { slots.clone() } else { Vec::new() };
                cfg.policy.override_repeat = repeat;
                cfg.policy.override_until = if !enable || repeat {
                    0
                } else {
                    crate::telemetry::now_unix() + 24 * 3600
                };
                match self.cfg.save(&cfg) {
                    Ok(()) => {
                        self.telem.add_event("info", "config", format!(
                            "schedule {} ({} slots, high {high}% low {low}%, {})",
                            if enable { "written" } else { "cleared" }, slots.len(),
                            if repeat { "repeats daily" } else { "one-shot, 24 h" }));
                        let _ = respond_json(stream, 200, &serde_json::json!(
                            {"ok": true, "result": {"slots": slots.len(), "enable": enable, "repeat": repeat}}));
                    }
                    Err(e) => {
                        let _ = respond(stream, 500, "application/json",
                            format!(r#"{{"ok":false,"error":"save failed: {e}"}}"#).as_bytes());
                    }
                }
            }
            ("GET", "/api/v1/status") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                // Same envelope the bridge role answers: the state under
                // `telemetry`, itself under the role tag, so one page can
                // render either.
                let mut v = serde_json::to_value(self.telem.current()).unwrap_or(serde_json::json!({}));
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("role".into(), serde_json::json!("driver"));
                    obj.insert("version".into(), serde_json::json!(env!("CARGO_PKG_VERSION")));
                    obj.insert("uptime_s".into(), serde_json::json!(self.started.elapsed().as_secs()));
                }
                let _ = respond_json(stream, 200, &v);
            }
            ("GET", "/api/v1/stream") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.handle_sse(stream);
            }
            ("GET", "/api/v1/events") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &self.telem.events());
            }
            ("GET", "/api/v1/history") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let samples = crate::history::load(&self.history_dir());
                let _ = respond_json(stream, 200, &serde_json::json!({ "samples": samples }));
            }
            ("GET", "/api/v1/backtest") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                // Replay the recorded history through no-battery / greedy / DP
                // and compare costs. Read-only; uses the current policy.
                let cfg = self.cfg.get();
                let report = crate::backtest::run_dir(&self.history_dir(), &cfg.policy);
                let res = |r: &crate::backtest::Result| {
                    serde_json::json!({
                        "name": r.name,
                        "cost_eur": r.cost_eur,
                        "cost_per_day": r.cost_per_day,
                        "import_kwh": r.import_kwh,
                        "export_kwh": r.export_kwh,
                        "throughput_kwh": r.throughput_kwh,
                        "slots": r.slots,
                    })
                };
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "no_battery": res(&report.no_battery),
                        "greedy": res(&report.greedy),
                        "dp": res(&report.dp),
                        "greedy_saving_eur": report.greedy_saving_eur,
                        "dp_saving_eur": report.dp_saving_eur,
                        "dp_vs_greedy_eur": report.dp_vs_greedy_eur,
                    }),
                );
            }
            ("GET", "/api/v1/planners") => {
                // The registered planning models (built-in + any third-party
                // feature-gated models), for the Plan-page selector.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let list: Vec<serde_json::Value> = crate::planners::registry()
                    .iter()
                    .map(|e| serde_json::json!({"id": e.id, "label": e.label, "order": e.order}))
                    .collect();
                let _ = respond_json(stream, 200, &serde_json::json!({ "planners": list }));
            }
            ("POST", "/api/v1/preview") => {
                // Compute what a given model (greedy/dp) or "auto" would plan
                // for the next ~48 h, WITHOUT applying it. The Plan page uses
                // this to show the graph for the option the user is hovering /
                // has selected but not yet saved.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let planner = req["planner"].as_str().unwrap_or("greedy").to_string();
                let mode = req["mode"].as_str().unwrap_or("optimize");
                if mode != "optimize" {
                    // Auto (and the manual modes) have no price-driven plan.
                    let _ = respond_json(stream, 200, &serde_json::json!({
                        "ok": true, "plannable": false, "planner": planner, "mode": mode,
                    }));
                    return;
                }
                let cfg = self.cfg.get();
                let st = self.telem.current();
                // Learned inputs, same as the live engine (rebuilt here per
                // request; the preview is user-initiated, not per tick).
                let forecast = crate::loadforecast::from_dir(&self.history_dir());
                let solar_cal = crate::solarcal::learn_dir(&self.history_dir());
                let ctx = crate::policy::PlannerContext {
                    history_dir: Some(self.history_dir()),
                    site: crate::policy::site_of(&cfg.solar),
                };
                match crate::policy::preview_plan_with_inputs(
                    &cfg.policy,
                    &st,
                    &planner,
                    Some(&forecast),
                    Some(&solar_cal),
                    &ctx,
                ) {
                    Some(plan) => {
                        let _ = respond_json(stream, 200, &serde_json::json!({
                            "ok": true, "plannable": true, "planner": planner, "mode": mode,
                            "plan": plan,
                        }));
                    }
                    None => {
                        let _ = respond_json(stream, 200, &serde_json::json!({
                            "ok": true, "plannable": false, "planner": planner, "mode": mode,
                            "note": "no prices / PV yet",
                        }));
                    }
                }
            }
            ("POST", "/api/v1/geocode") => {
                // Address -> lat/long (Nominatim, keyless). Writes the resolved
                // coordinates into the solar config so the PV forecast uses
                // them; the user only types an address.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let query = req["address"].as_str().unwrap_or("");
                let apply = req["apply"].as_bool().unwrap_or(true);
                // Nominatim allows ~1 request/second; keep a 2 s gap.
                if let Err(wait) = self.allow_ext_call("nominatim", Duration::from_secs(2)) {
                    let _ = respond(stream, 429, "application/json",
                        format!(r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#).as_bytes());
                    return;
                }
                match crate::geo::geocode(query) {
                    Ok(Some(loc)) => {
                        if apply {
                            let mut cfg = self.cfg.get();
                            cfg.solar.latitude = loc.latitude;
                            cfg.solar.longitude = loc.longitude;
                            if let Err(e) = self.cfg.save(&cfg) {
                                let _ = respond(stream, 500, "application/json",
                                    format!(r#"{{"ok":false,"error":"save failed: {e}"}}"#).as_bytes());
                                return;
                            }
                            if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                                f();
                            }
                        }
                        self.telem.add_event("info", "geo", format!(
                            "geocoded {:?} -> {:.4},{:.4}", query, loc.latitude, loc.longitude));
                        let _ = respond_json(stream, 200, &serde_json::json!({
                            "ok": true, "result": {
                                "latitude": loc.latitude, "longitude": loc.longitude,
                                "display_name": loc.display_name, "applied": apply,
                            }}));
                    }
                    Ok(None) => {
                        let _ = respond(stream, 404, "application/json",
                            br#"{"ok":false,"error":"no match"}"#);
                    }
                    Err(e) => {
                        let _ = respond(stream, 502, "application/json",
                            format!(r#"{{"ok":false,"error":"geocode failed: {e}"}}"#).as_bytes());
                    }
                }
            }
            ("POST", "/api/v1/tariff/dk") => {
                // Fetch the DK grid tariff (Energi Data Service, keyless) for
                // a netselskab and store its hourly profile in the tariff
                // model. Rate-limited upstream: intended for a manual refresh.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let owner = req["owner"].as_str().unwrap_or("").trim().to_string();
                if owner.is_empty() {
                    let _ = respond(stream, 400, "application/json",
                        br#"{"ok":false,"error":"owner required"}"#);
                    return;
                }
                // Only meaningful for a Danish price area (DK1/DK2): the
                // Energi Data Service tariffs are DK netselskab tariffs.
                let area = self.cfg.get().prices.area;
                if !area_is_dk(&area) {
                    let _ = respond(stream, 400, "application/json",
                        format!(r#"{{"ok":false,"error":"DK tariff requires a DK price area (current: {area})"}}"#).as_bytes());
                    return;
                }
                // Energi Data Service rate-limits hard; keep a 60 s gap.
                if let Err(wait) = self.allow_ext_call("eds", Duration::from_secs(60)) {
                    let _ = respond(stream, 429, "application/json",
                        format!(r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#).as_bytes());
                    return;
                }
                let today = crate::timectl::date_string(crate::telemetry::now_unix() as i64, 3600);
                match crate::eds::fetch(&owner, &today) {
                    Ok(Some(t)) => {
                        let mut cfg = self.cfg.get();
                        cfg.policy.optimizer.tariff.hourly_grid_eur = t.eur_kwh.to_vec();
                        cfg.policy.optimizer.tariff.enabled = true;
                        if let Err(e) = self.cfg.save(&cfg) {
                            let _ = respond(stream, 500, "application/json",
                                format!(r#"{{"ok":false,"error":"save failed: {e}"}}"#).as_bytes());
                            return;
                        }
                        if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                            f();
                        }
                        self.telem.add_event("info", "tariff", format!(
                            "DK grid tariff for {} (code {}, valid from {}) mean {:.4} EUR/kWh",
                            t.owner, t.code, t.valid_from, t.mean()));
                        let _ = respond_json(stream, 200, &serde_json::json!({
                            "ok": true, "result": {
                                "owner": t.owner, "code": t.code, "valid_from": t.valid_from,
                                "mean_eur_kwh": t.mean(), "hourly_eur_kwh": t.eur_kwh,
                            }}));
                    }
                    Ok(None) => {
                        let _ = respond(stream, 404, "application/json",
                            br#"{"ok":false,"error":"no tariff for that owner/date"}"#);
                    }
                    Err(e) => {
                        let _ = respond(stream, 502, "application/json",
                            format!(r#"{{"ok":false,"error":"tariff fetch failed: {e}"}}"#).as_bytes());
                    }
                }
            }
            ("GET", "/api/v1/weather/metno") => {
                // Second weather opinion (MET Norway, keyless): air temp and
                // cloud for cross-checking the Open-Meteo PV model.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let cfg = self.cfg.get();
                // MET Norway requires identifying requests and forbids
                // aggressive polling; keep a 5 min gap.
                if let Err(wait) = self.allow_ext_call("metno", Duration::from_secs(300)) {
                    let _ = respond(stream, 429, "application/json",
                        format!(r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#).as_bytes());
                    return;
                }
                match crate::metno::fetch(cfg.solar.latitude, cfg.solar.longitude) {
                    Ok(pts) => {
                        let out: Vec<serde_json::Value> = pts.iter().take(48).map(|p| serde_json::json!({
                            "time": p.time, "air_temp_c": p.air_temp_c, "cloud_pct": p.cloud_pct,
                        })).collect();
                        let _ = respond_json(stream, 200, &serde_json::json!({ "points": out }));
                    }
                    Err(e) => {
                        let _ = respond(stream, 502, "application/json",
                            format!(r#"{{"ok":false,"error":"metno failed: {e}"}}"#).as_bytes());
                    }
                }
            }
            ("POST", "/api/v1/solar/backfill") => {
                // Warm up the PV calibration from Open-Meteo's historical
                // forecast (keyless) instead of waiting for live history.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let days = req["days"].as_u64().unwrap_or(14) as u32;
                let cfg = self.cfg.get();
                if !cfg.solar.enabled {
                    let _ = respond(stream, 400, "application/json",
                        br#"{"ok":false,"error":"solar not configured"}"#);
                    return;
                }
                let today = crate::timectl::date_string(crate::telemetry::now_unix() as i64, 0);
                // Open-Meteo backfill is heavy; allow at most once per 10 min.
                if let Err(wait) = self.allow_ext_call("openmeteo_backfill", Duration::from_secs(600)) {
                    let _ = respond(stream, 429, "application/json",
                        format!(r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#).as_bytes());
                    return;
                }
                match crate::solar::history(&cfg.solar, days, &today) {
                    Ok(hist) => {
                        let dir = self.history_dir();
                        let cal = crate::solarcal::backfill(&dir, &cfg.solar, &hist);
                        self.telem.add_event("info", "solar", format!(
                            "calibration backfill {}d: learned={} samples={} global={:.2}",
                            days, cal.learned, cal.samples, cal.global));
                        let _ = respond_json(stream, 200, &serde_json::json!({
                            "ok": true, "result": {
                                "learned": cal.learned, "samples": cal.samples,
                                "global": cal.global, "hourly": cal.hourly,
                            }}));
                    }
                    Err(e) => {
                        let _ = respond(stream, 502, "application/json",
                            format!(r#"{{"ok":false,"error":"backfill failed: {e}"}}"#).as_bytes());
                    }
                }
            }
            ("POST", "/api/v1/role") => {
                // Hand the box to the other role, the same one-command switch
                // the bridge exposes: enable the target unit (Conflicts=
                // stops the other) and let systemd do the transition.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let target = match req["role"].as_str().unwrap_or("") {
                    "bridge" => "lce.service",
                    "driver" => "lce-driver.service",
                    other => {
                        let _ = respond(stream, 400, "application/json",
                            format!(r#"{{"error":"unknown role {other}"}}"#).as_bytes());
                        return;
                    }
                };
                let out = std::process::Command::new("systemctl")
                    .args(["enable", "--now", target])
                    .output();
                let ok = out.map(|o| o.status.success()).unwrap_or(false);
                self.telem.add_event(if ok { "warn" } else { "error" }, "mode",
                    format!("role switch to {target}: {}", if ok { "started" } else { "failed" }));
                let msg = serde_json::json!({"ok": ok, "unit": target});
                let _ = respond_json(stream, 200, &msg);
                if ok {
                    std::thread::sleep(Duration::from_millis(500));
                    std::process::exit(0);
                }
            }
            ("GET", "/api/v1/broker") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &self.discover_broker());
            }
            ("GET", "/api/v1/day") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &self.day_summary());
            }
            ("POST", "/api/v1/walk") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                match self.on_cmd.lock().unwrap().clone() {
                    Some(f) => {
                        // The driver's cmd hook takes (cmd, args); a walk is sync, so
                        // hand it the armed command and report the acceptance.
                        match f("walk", &serde_json::Value::Null) {
                            Ok(msg) => { let _ = respond_json(stream, 200, &serde_json::json!({"ok": true, "result": msg})); }
                            Err(e) => { let _ = respond_json(stream, 400, &serde_json::json!({"error": e})); }
                        }
                    }
                    None => { let _ = respond(stream, 409, "application/json", br#"{"error":"command handler not ready"}"#); }
                }
            }
            ("POST", "/api/v1/cmd") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let cmd = req["cmd"].as_str().unwrap_or("").to_string();
                let args = req["args"].clone();
                match self.on_cmd.lock().unwrap().clone() {
                    Some(f) => match f(&cmd, &args) {
                        Ok(msg) => { let _ = respond_json(stream, 200, &serde_json::json!({"ok": true, "result": msg})); }
                        Err(e) => { let _ = respond_json(stream, 400, &serde_json::json!({"error": e})); }
                    },
                    None => { let _ = respond(stream, 409, "application/json", br#"{"error":"command handler not ready"}"#); }
                }
            }
            ("POST", "/api/v1/password") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.handle_password(stream, &body);
            }
            ("POST", "/api/v1/logout") => self.handle_logout(stream, &headers, secure),
            _ => {
                let _ = respond(stream, 404, "application/json", br#"{"error":"not found"}"#);
            }
        }
    }

    /// Where the 48-hour series lives: the role that recorded it does not
    /// matter, so both read the shared `paths.state_dir` when set.
    fn history_dir(&self) -> std::path::PathBuf {
        let sd = self.cfg.get().paths.state_dir;
        if sd.is_empty() { self.cfg.dir() } else { std::path::PathBuf::from(sd) }
    }

    /// The whole config document (secrets masked) for the settings pane, and
    /// a whole-document save when the request carries `{"config": {...}}`.
    fn api_config(&self, stream: &mut impl Write, headers: &HashMap<String, String>, body: &[u8]) {
        if !self.check_auth(stream, headers) {
            return;
        }
        let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        if let Some(c) = req.get("config") {
            self.handle_config_put(stream, &serde_json::to_vec(c).unwrap_or_default());
            return;
        }
        // Dotted-key partial update, e.g. {"policy.optimizer.planner": "dp"}.
        // Lets the Plan page change one field without round-tripping the
        // whole (secret-masked) document.
        if let Some(obj) = req.as_object() {
            if obj.keys().any(|k| k.contains('.')) {
                let mut val = serde_json::to_value(self.cfg.get()).unwrap_or_default();
                for (k, v) in obj {
                    set_dotted(&mut val, k, v.clone());
                }
                self.handle_config_put(stream, &serde_json::to_vec(&val).unwrap_or_default());
                return;
            }
        }
        let masked = config::Store::masked(&self.cfg.get());
        let _ = respond_json(stream, 200, &masked);
    }

    fn authed(&self, headers: &HashMap<String, String>) -> bool {
        if self.cfg.get().admin.password_hash.is_empty() {
            return false; // setup mode: API reports setup_required
        }
        let mut tok = String::new();
        if let Some(a) = headers.get("authorization") {
            tok = a.trim_start_matches("Bearer ").to_string();
        }
        if tok.is_empty() {
            if let Some(c) = headers.get("cookie") {
                for part in c.split(';') {
                    let part = part.trim();
                    if let Some(v) = part.strip_prefix("emaldo_sid=") {
                        tok = v.to_string();
                    }
                }
            }
        }
        if tok.is_empty() {
            return false;
        }
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, exp| *exp > Instant::now());
        sessions.contains_key(&tok)
    }

    /// Returns true when the request may proceed; otherwise writes the
    /// error response and returns false.
    fn check_auth(&self, stream: &mut impl Write, headers: &HashMap<String, String>) -> bool {
        if self.cfg.get().admin.password_hash.is_empty() {
            let _ = respond(stream, 200, "application/json", br#"{"setup_required":true}"#);
            return false;
        }
        if !self.authed(headers) {
            let _ = respond(stream, 401, "application/json", br#"{"error":"unauthorized"}"#);
            return false;
        }
        true
    }

    fn handle_setup(&self, stream: &mut impl Write, body: &[u8]) {
        if !self.cfg.get().admin.password_hash.is_empty() {
            let _ = respond(stream, 403, "application/json", br#"{"error":"setup already completed"}"#);
            return;
        }
        let req: serde_json::Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                let _ = respond(stream, 400, "application/json", br#"{"error":"bad json"}"#);
                return;
            }
        };
        let pw = req["password"].as_str().unwrap_or("");
        if pw.len() < 8 {
            let _ = respond(stream, 400, "application/json", br#"{"error":"password required (min 8 chars)"}"#);
            return;
        }
        let mut cfg = self.cfg.get();
        let salt = util::new_salt();
        cfg.admin.password_salt = salt.clone();
        cfg.admin.password_hash = util::hash_password(pw, &salt);
        if let Some(v) = req["broker_url"].as_str() {
            cfg.mqtt.broker_url = v.to_string();
        }
        if let Some(v) = req["username"].as_str() {
            cfg.mqtt.username = v.to_string();
        }
        if let Some(v) = req["mqtt_password"].as_str() {
            cfg.mqtt.password = v.to_string();
        }
        if let Some(v) = req["device_name"].as_str() {
            cfg.device.name = v.to_string();
        }
        match self.cfg.save(&cfg) {
            Ok(()) => {
                self.telem.add_event("info", "config", "setup completed");
                if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                    f();
                }
                let _ = respond(stream, 200, "application/json", br#"{"ok":true}"#);
            }
            Err(e) => {
                let _ = respond(stream, 500, "application/json", format!(r#"{{"error":"save failed: {e}"}}"#).as_bytes());
            }
        }
    }

    fn handle_login(&self, stream: &mut impl Write, body: &[u8], secure: bool) {
        let req: serde_json::Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                let _ = respond(stream, 400, "application/json", br#"{"error":"bad json"}"#);
                return;
            }
        };
        let pw = req["password"].as_str().unwrap_or("");
        let cfg = self.cfg.get();
        if cfg.admin.password_hash.is_empty()
            || util::hash_password(pw, &cfg.admin.password_salt) != cfg.admin.password_hash
        {
            let _ = respond(stream, 401, "application/json", br#"{"error":"invalid password"}"#);
            return;
        }
        let tok = util::new_token();
        self.sessions
            .lock()
            .unwrap()
            .insert(tok.clone(), Instant::now() + Duration::from_secs(30 * 24 * 3600));
        let body = format!(r#"{{"token":"{tok}"}}"#);
        let sec = if secure { "; Secure" } else { "" };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: emaldo_sid={tok}; Path=/; HttpOnly; SameSite=Strict{sec}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    }

    /// Change the admin password: current password required, minimum length
    /// the same as first-run setup.
    fn handle_password(&self, stream: &mut impl Write, body: &[u8]) {
        let req: serde_json::Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                let _ = respond(stream, 400, "application/json", br#"{"error":"bad json"}"#);
                return;
            }
        };
        let cur = req["current"].as_str().unwrap_or("");
        let fresh = req["new"].as_str().unwrap_or("");
        if !self.check_password(cur) {
            let _ = respond(stream, 401, "application/json", br#"{"error":"current password does not match"}"#);
            return;
        }
        if fresh.len() < 8 {
            let _ = respond(stream, 400, "application/json", br#"{"error":"new password must be at least 8 characters"}"#);
            return;
        }
        let mut cfg = self.cfg.get();
        let salt = util::new_salt();
        cfg.admin.password_salt = salt.clone();
        cfg.admin.password_hash = util::hash_password(fresh, &salt);
        match self.cfg.save(&cfg) {
            Ok(()) => {
                self.telem.add_event("warn", "auth", "admin password changed");
                let _ = respond(stream, 200, "application/json", br#"{"ok":true}"#);
            }
            Err(e) => {
                let _ = respond(stream, 500, "application/json", format!(r#"{{"error":"save failed: {e}"}}"#).as_bytes());
            }
        }
    }

    /// Verify the admin password against the stored hash.
    fn check_password(&self, pw: &str) -> bool {
        let cfg = self.cfg.get();
        !cfg.admin.password_hash.is_empty()
            && util::hash_password(pw, &cfg.admin.password_salt) == cfg.admin.password_hash
    }

    /// Drop the caller's session (best effort; returns 200 regardless).
    fn handle_logout(&self, stream: &mut impl Write, headers: &HashMap<String, String>, secure: bool) {
        let mut tok = String::new();
        if let Some(a) = headers.get("authorization") {
            tok = a.trim_start_matches("Bearer ").to_string();
        }
        if tok.is_empty() {
            if let Some(c) = headers.get("cookie") {
                for part in c.split(';') {
                    if let Some(v) = part.trim().strip_prefix("emaldo_sid=") {
                        tok = v.to_string();
                    }
                }
            }
        }
        if !tok.is_empty() {
            self.sessions.lock().unwrap().remove(&tok);
        }
        let sec = if secure { "; Secure" } else { "" };
        let resp = format!("HTTP/1.1 200 OK\r\nSet-Cookie: emaldo_sid=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict{sec}\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{{\"ok\":true}}");
        let _ = stream.write_all(resp.as_bytes());
    }

    /// Compact read-only daily summary (REST API / HA consumers): current
    /// power flows, SOC, prices, PV forecast, grid energy counters.
    fn day_summary(&self) -> serde_json::Value {
        let st = self.telem.current();
        let planner = self.cfg.get().policy.optimizer.planner;
        // Current-quarter-hour price (EUR/kWh) and next few.
        let now = crate::telemetry::now_unix() as i64;
        let cur_price = st
            .prices
            .next_slots
            .iter()
            .rfind(|s| (s.start as i64) <= now + 900)
            .map(|s| s.eur_kwh);
        serde_json::json!({
            "timestamp": now,
            "soc_percent": st.battery.soc_percent,
            "battery_power_w": st.battery.power_w,     // + charge / - discharge
            "grid_power_w": st.grid.net_w,             // + import / - export
            "pv_power_w": st.pv.power_w,
            "load_power_w": st.load.net_w,
            "grid_import_today_kwh": st.meter.import_kwh,
            "grid_export_today_kwh": st.meter.export_kwh,
            "price_now_eur_kwh": cur_price,
            "price_today_mean_eur_kwh": st.prices.today_mean_eur_mwh.map(|v| v / 1000.0),
            "pv_forecast_today_kwh": st.solar.today_kwh,
            "optimizer": {
                "mode": st.policy.mode,
                "setpoint_w": st.policy.setpoint_w,
                "intent": format!("{:?}", st.policy.plan.now_intent).to_lowercase(),
                "planner": planner,
            },
            "batteries": st.can.batteries.iter().map(|b| serde_json::json!({
                "cabinet": b.cabinet, "position": b.position,
                "soc_percent": b.soc_percent, "voltage_mv": b.voltage_mv,
                "current_ma": b.current_ma, "temp_min_c": b.temp_min_c, "temp_max_c": b.temp_max_c,
            })).collect::<Vec<_>>(),
        })
    }

    /// Best-effort MQTT broker discovery: probe common local hostnames/ports.
    /// Returns a suggested broker_url (empty if nothing found). Blocking is
    /// bounded to ~1 s total so the API stays responsive.
    fn discover_broker(&self) -> serde_json::Value {
        use std::net::{TcpStream, ToSocketAddrs};
        let candidates = [
            "127.0.0.1:1883",
            "192.0.2.1:1883",
            "homeassistant.local:1883",
            "mqtt.local:1883",
            "mosquitto.local:1883",
            "core-mosquitto.local:1883",
            "localhost:8883",
        ];
        for cand in candidates {
            if let Ok(mut addrs) = cand.to_socket_addrs() {
                if let Some(a) = addrs.next() {
                    if TcpStream::connect_timeout(&a, std::time::Duration::from_millis(200)).is_ok() {
                        let scheme = if cand.ends_with(":8883") { "mqtts" } else { "mqtt" };
                        return serde_json::json!({
                            "found": true,
                            "broker_url": format!("{scheme}://{cand}"),
                            "candidate": cand,
                        });
                    }
                }
            }
        }
        serde_json::json!({ "found": false, "broker_url": "", "suggested": "mqtt://192.0.2.1:1883" })
    }

    fn handle_config_put(&self, stream: &mut impl Write, body: &[u8]) {
        let mut in_cfg: config::Config = match serde_json::from_slice(body) {
            Ok(c) => c,
            Err(e) => {
                let _ = respond(stream, 400, "application/json", format!(r#"{{"error":"bad json: {e}"}}"#).as_bytes());
                return;
            }
        };
        self.cfg.merge_secrets(&mut in_cfg);
        // A DK grid-tariff overlay only makes sense for a DK price area; clear
        // it when the area changes away from DK so it is never misapplied.
        let new_dk = area_is_dk(&in_cfg.prices.area);
        let old_dk = area_is_dk(&self.cfg.get().prices.area);
        if old_dk && !new_dk && !in_cfg.policy.optimizer.tariff.hourly_grid_eur.is_empty() {
            in_cfg.policy.optimizer.tariff.hourly_grid_eur.clear();
            self.telem.add_event("info", "tariff",
                "price area left DK — cleared the DK hourly grid-tariff overlay");
        }
        match self.cfg.save(&in_cfg) {
            Ok(()) => {
                self.telem.add_event("info", "config", "configuration updated");
                if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                    f();
                }
                let masked = config::Store::masked(&in_cfg);
                let _ = respond_json(stream, 200, &masked);
            }
            Err(e) => {
                let _ = respond(stream, 500, "application/json", format!(r#"{{"error":"save failed: {e}"}}"#).as_bytes());
            }
        }
    }

    /// Server-sent events of state updates; a comment ping every 15 s
    /// detects dead clients.
    fn handle_sse(&self, stream: &mut impl Write) {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let rx = self.telem.subscribe();
        let mut last_ping = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(st) => {
                    // `kind` lets the page route the frame: a bare state is
                    // not a vendor status snapshot.
                    let mut v = serde_json::to_value(&st).unwrap_or(serde_json::json!({}));
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("kind".into(), serde_json::json!("state"));
                        obj.insert("role".into(), serde_json::json!("driver"));
                    }
                    if let Ok(b) = serde_json::to_vec(&v) {
                        let mut frame = b"data: ".to_vec();
                        frame.extend_from_slice(&b);
                        frame.extend_from_slice(b"\n\n");
                        if stream.write_all(&frame).is_err() {
                            return;
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if last_ping.elapsed() > Duration::from_secs(15) {
                        if stream.write_all(b": ping\n\n").is_err() {
                            return;
                        }
                        last_ping = Instant::now();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// True when a Nordpool price area is Danish (DK1/DK2), for which the Energi
/// Data Service grid-tariff feed applies.
fn area_is_dk(area: &str) -> bool {
    area.trim().to_ascii_uppercase().starts_with("DK")
}

/// Set `path` (dot-separated, e.g. "policy.optimizer.planner") in a JSON
/// object to `v`, creating intermediate objects as needed.
fn set_dotted(root: &mut serde_json::Value, path: &str, v: serde_json::Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = root;
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if !cur.is_object() {
            *cur = serde_json::json!({});
        }
        let map = cur.as_object_mut().unwrap();
        if last {
            map.insert((*part).to_string(), v);
            return;
        }
        cur = map.entry((*part).to_string()).or_insert(serde_json::json!({}));
    }
}

fn respond(stream: &mut impl Write, code: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let status = match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    };
    // no-cache: the UI is tiny and served from the box itself; a stale
    // cached app.js surviving a firmware upgrade is worse than a refetch.
    let head = format!(
        "HTTP/1.1 {code} {status}\r\nContent-Type: {ctype}\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

fn respond_json(stream: &mut impl Write, code: u16, v: &impl serde::Serialize) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    respond(stream, code, "application/json", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dk_price_area_detection() {
        assert!(area_is_dk("DK1"));
        assert!(area_is_dk("dk2"));
        assert!(area_is_dk(" DK1 "));
        assert!(!area_is_dk("SE4"));
        assert!(!area_is_dk("FI"));
        assert!(!area_is_dk("NO1"));
        assert!(!area_is_dk(""));
    }
}
