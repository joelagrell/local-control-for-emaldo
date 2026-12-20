// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Joel Agrell / local-control-for-emaldo contributors
//
// Serial driver for the Emaldo Power Core 2.0 built-in EV charger ("EV-gun").
//
// Protocol recovered from vendor binary (peripherals/evgun/ev.go):
//   Port:    /dev/ttyCH9344USB4 @ 9600 baud, 8N1 (plain UART, TIOCSRS485=0)
//   Framing: <payload> + 2-byte swapped CRC-16/MODBUS ([crc_hi, crc_lo], poly 0xA001, init 0xFFFF)
//            Verified against vendor table_A/table_B: 01040034->ce41, 0104000a->1ec0, 01040010->d541.
//
// Read-only commands:
//   Read state:         01 04 00 0A       -> resp[3] = state (2 = charging)
//   Read CP status:     01 04 00 10       -> resp[3] = IEC 61851 CP state
//   Read max current:   01 03 00 32 00 00 -> resp[3] = amps (6..=16)
//   Read V1..V3/I1..I3: 01 04 00 00..05   -> BE f32 at resp[3..7]
//   Read relay temp:    01 04 00 07       -> BE f32 at resp[3..7] (deg C)
//   Read PCB temp:      01 04 00 08       -> BE f32 at resp[3..7] (deg C)
//
// Write commands (NOT called by --ev-probe; gated for Fas 3B):
//   Set max current:    01 03 00 32 01 <amps> (6..=16) -> len >= 8, resp[4] == 0xFF
//   Start charging:     01 10 00 30 00 01              -> len >= 8, resp[4] == 0xFF
//   Stop charging:      01 10 00 31 00 01              -> len >= 8, resp[4] == 0xFF

use crate::bus::Bus;
use crate::config::{EvConfig, PolicyConfig, Store as ConfigStore};
use crate::modbus;
use crate::serial::SerialPort;
use crate::sleep::SleepController;
use crate::telemetry::{EvState, State, Store as TelemStore};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: &str = "/dev/ttyCH9344USB4";
pub const DEFAULT_BAUD: u32 = 9600;
pub const MIN_AMPS: u8 = 6;

/// Slack added to `ramp_up_secs` while the balancer still reserves the car's
/// not-yet-flowing current for the battery.
pub const RAMP_RESERVE_MARGIN_SECS: u64 = 15;
pub const MAX_AMPS: u8 = 16;

const CMD_READ_STATE: &[u8] = &[0x01, 0x04, 0x00, 0x0A];
const CMD_READ_CP_STATUS: &[u8] = &[0x01, 0x04, 0x00, 0x10];
const CMD_READ_MAX_AMPERE: &[u8] = &[0x01, 0x03, 0x00, 0x32, 0x00, 0x00];
const CMD_READ_RELAY_TEMP: &[u8] = &[0x01, 0x04, 0x00, 0x07];
const CMD_READ_PCB_TEMP: &[u8] = &[0x01, 0x04, 0x00, 0x08];
const CMD_READ_INIT_34: &[u8] = &[0x01, 0x04, 0x00, 0x34];
const CMD_READ_INIT_35: &[u8] = &[0x01, 0x04, 0x00, 0x35];
#[allow(dead_code)]
const CMD_START_CHARGING: &[u8] = &[0x01, 0x10, 0x00, 0x30, 0x00, 0x01];
#[allow(dead_code)]
const CMD_STOP_CHARGING: &[u8] = &[0x01, 0x10, 0x00, 0x31, 0x00, 0x01];

/// Append 2-byte swapped CRC-16/MODBUS (`[crc_hi, crc_lo]`, matching vendor evgun) to `payload`.
pub fn build_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 2);
    out.extend_from_slice(payload);
    let [lo, hi] = modbus::crc16(payload);
    out.push(hi);
    out.push(lo);
    out
}

/// Check that a reply has at least 5 bytes and a valid trailing `[crc_hi, crc_lo]` CRC-16/MODBUS.
pub fn verify_frame(resp: &[u8]) -> bool {
    if resp.len() < 5 {
        return false;
    }
    let body = &resp[..resp.len() - 2];
    let got = [resp[resp.len() - 2], resp[resp.len() - 1]];
    let [lo, hi] = modbus::crc16(body);
    got == [hi, lo]
}

pub fn hex_str(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Send one framed payload and read back a complete CRC-validated reply.
pub fn exchange(port: &mut SerialPort, payload: &[u8], timeout: Duration) -> Result<Vec<u8>, String> {
    let frame = build_frame(payload);
    port.flush_rx();
    port.write_all(&frame)?;
    port.drain_tx();

    let deadline = Instant::now() + timeout;
    let idle_gap = Duration::from_millis(50);
    let mut rx = Vec::with_capacity(32);
    let mut tmp = [0u8; 64];

    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let wait = if rx.len() >= 5 { left.min(idle_gap) } else { left };
        match port.read_timeout(&mut tmp, wait) {
            Ok(n) if n > 0 => {
                rx.extend_from_slice(&tmp[..n]);
                if rx.len() >= 64 {
                    break;
                }
            }
            Ok(_) => break,
            Err(e) if e == "timeout" => {
                if !rx.is_empty() {
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            Err(e) => return Err(e),
        }
    }

    if rx.is_empty() {
        return Err("timeout (0 bytes)".into());
    }
    if !verify_frame(&rx) {
        return Err(format!(
            "bad crc or short frame (len={}): {}",
            rx.len(),
            hex_str(&rx)
        ));
    }
    Ok(rx)
}

pub fn decode_u8_resp(resp: &[u8]) -> Result<u8, String> {
    if !verify_frame(resp) {
        return Err(format!("invalid crc (len={}): {}", resp.len(), hex_str(resp)));
    }
    if resp.len() < 6 {
        return Err(format!("short u8 reply (len={}): {}", resp.len(), hex_str(resp)));
    }
    Ok(resp[3])
}

pub fn decode_f32_resp(resp: &[u8]) -> Result<f32, String> {
    if !verify_frame(resp) {
        return Err(format!("invalid crc (len={}): {}", resp.len(), hex_str(resp)));
    }
    if resp.len() < 9 {
        return Err(format!("short f32 reply (len={}): {}", resp.len(), hex_str(resp)));
    }
    Ok(f32::from_be_bytes([resp[3], resp[4], resp[5], resp[6]]))
}

#[allow(dead_code)]
pub fn decode_write_ack(resp: &[u8]) -> Result<(), String> {
    if !verify_frame(resp) {
        return Err(format!("invalid crc (len={}): {}", resp.len(), hex_str(resp)));
    }
    if resp.len() < 8 {
        return Err(format!("short write ack (len={}): {}", resp.len(), hex_str(resp)));
    }
    if resp[4] != 0xFF {
        return Err(format!(
            "write rejected (resp[4]=0x{:02x}): {}",
            resp[4],
            hex_str(resp)
        ));
    }
    Ok(())
}

#[allow(dead_code)]
pub fn validate_amps(amps: u8) -> Result<(), String> {
    if !(MIN_AMPS..=MAX_AMPS).contains(&amps) {
        return Err(format!(
            "ampere {amps} out of IEC 61851 range ({MIN_AMPS}..={MAX_AMPS})"
        ));
    }
    Ok(())
}

#[allow(dead_code)]
pub fn read_state(port: &mut SerialPort, timeout: Duration) -> Result<u8, String> {
    let rx = exchange(port, CMD_READ_STATE, timeout)?;
    decode_u8_resp(&rx)
}

#[allow(dead_code)]
pub fn read_cp_status(port: &mut SerialPort, timeout: Duration) -> Result<u8, String> {
    let rx = exchange(port, CMD_READ_CP_STATUS, timeout)?;
    decode_u8_resp(&rx)
}

#[allow(dead_code)]
pub fn read_max_ampere(port: &mut SerialPort, timeout: Duration) -> Result<u8, String> {
    let rx = exchange(port, CMD_READ_MAX_AMPERE, timeout)?;
    decode_u8_resp(&rx)
}

#[allow(dead_code)]
pub fn read_vc(port: &mut SerialPort, ch: u8, timeout: Duration) -> Result<f32, String> {
    if ch > 5 {
        return Err(format!("invalid V/I channel {ch} (expected 0..=5)"));
    }
    let rx = exchange(port, &[0x01, 0x04, 0x00, ch], timeout)?;
    decode_f32_resp(&rx)
}

#[allow(dead_code)]
pub fn read_relay_temp(port: &mut SerialPort, timeout: Duration) -> Result<f32, String> {
    let rx = exchange(port, CMD_READ_RELAY_TEMP, timeout)?;
    decode_f32_resp(&rx)
}

#[allow(dead_code)]
pub fn read_pcb_temp(port: &mut SerialPort, timeout: Duration) -> Result<f32, String> {
    let rx = exchange(port, CMD_READ_PCB_TEMP, timeout)?;
    decode_f32_resp(&rx)
}

#[allow(dead_code)]
pub fn set_max_ampere(port: &mut SerialPort, amps: u8, timeout: Duration) -> Result<(), String> {
    validate_amps(amps)?;
    let rx = exchange(port, &[0x01, 0x03, 0x00, 0x32, 0x01, amps], timeout)?;
    decode_write_ack(&rx)
}

#[allow(dead_code)]
pub fn toggle_charging(port: &mut SerialPort, start: bool, timeout: Duration) -> Result<(), String> {
    let cmd = if start {
        CMD_START_CHARGING
    } else {
        CMD_STOP_CHARGING
    };
    let rx = exchange(port, cmd, timeout)?;
    decode_write_ack(&rx)
}

/// Strictly read-only diagnostic probe of the EV-gun serial port.
/// Never sends any start/stop or current-set commands.
pub fn probe(port_path: &str, timeout_ms: u64) -> Result<(), String> {
    let mut port = SerialPort::open_plain(port_path, DEFAULT_BAUD)?;
    let timeout = Duration::from_millis(timeout_ms.max(100));
    let gap = Duration::from_millis(50);

    let mut ok_count = 0usize;
    let mut err_count = 0usize;

    let run_raw = |port: &mut SerialPort,
                   name: &str,
                   payload: &[u8],
                   ok_count: &mut usize,
                   err_count: &mut usize| {
        match exchange(port, payload, timeout) {
            Ok(rx) => {
                *ok_count += 1;
                println!(
                    "{}",
                    serde_json::json!({
                        "cmd": name,
                        "ok": true,
                        "len": rx.len(),
                        "raw_hex": hex_str(&rx),
                    })
                );
            }
            Err(e) => {
                *err_count += 1;
                println!(
                    "{}",
                    serde_json::json!({
                        "cmd": name,
                        "ok": false,
                        "error": e,
                    })
                );
            }
        }
        std::thread::sleep(gap);
    };

    let run_u8 = |port: &mut SerialPort,
                  name: &str,
                  payload: &[u8],
                  ok_count: &mut usize,
                  err_count: &mut usize| {
        match exchange(port, payload, timeout) {
            Ok(rx) => match decode_u8_resp(&rx) {
                Ok(v) => {
                    *ok_count += 1;
                    println!(
                        "{}",
                        serde_json::json!({
                            "cmd": name,
                            "ok": true,
                            "value": v,
                            "raw_hex": hex_str(&rx),
                        })
                    );
                }
                Err(e) => {
                    *err_count += 1;
                    println!(
                        "{}",
                        serde_json::json!({
                            "cmd": name,
                            "ok": false,
                            "error": e,
                            "raw_hex": hex_str(&rx),
                        })
                    );
                }
            },
            Err(e) => {
                *err_count += 1;
                println!(
                    "{}",
                    serde_json::json!({
                        "cmd": name,
                        "ok": false,
                        "error": e,
                    })
                );
            }
        }
        std::thread::sleep(gap);
    };

    let run_f32 = |port: &mut SerialPort,
                   name: &str,
                   payload: &[u8],
                   ok_count: &mut usize,
                   err_count: &mut usize| {
        match exchange(port, payload, timeout) {
            Ok(rx) => match decode_f32_resp(&rx) {
                Ok(v) => {
                    *ok_count += 1;
                    println!(
                        "{}",
                        serde_json::json!({
                            "cmd": name,
                            "ok": true,
                            "value": (v as f64 * 1000.0).round() / 1000.0,
                            "raw_hex": hex_str(&rx),
                        })
                    );
                }
                Err(e) => {
                    *err_count += 1;
                    println!(
                        "{}",
                        serde_json::json!({
                            "cmd": name,
                            "ok": false,
                            "error": e,
                            "raw_hex": hex_str(&rx),
                        })
                    );
                }
            },
            Err(e) => {
                *err_count += 1;
                println!(
                    "{}",
                    serde_json::json!({
                        "cmd": name,
                        "ok": false,
                        "error": e,
                    })
                );
            }
        }
        std::thread::sleep(gap);
    };

    run_raw(&mut port, "init_34", CMD_READ_INIT_34, &mut ok_count, &mut err_count);
    run_raw(&mut port, "init_35", CMD_READ_INIT_35, &mut ok_count, &mut err_count);
    run_u8(&mut port, "state", CMD_READ_STATE, &mut ok_count, &mut err_count);
    run_u8(&mut port, "cp_status", CMD_READ_CP_STATUS, &mut ok_count, &mut err_count);
    run_u8(&mut port, "max_ampere", CMD_READ_MAX_AMPERE, &mut ok_count, &mut err_count);
    run_f32(&mut port, "relay_temp_c", CMD_READ_RELAY_TEMP, &mut ok_count, &mut err_count);
    run_f32(&mut port, "pcb_temp_c", CMD_READ_PCB_TEMP, &mut ok_count, &mut err_count);

    let vc_names = ["v1_v", "v2_v", "v3_v", "i1_a", "i2_a", "i3_a"];
    for (ch, name) in vc_names.iter().enumerate() {
        run_f32(
            &mut port,
            name,
            &[0x01, 0x04, 0x00, ch as u8],
            &mut ok_count,
            &mut err_count,
        );
    }

    println!(
        "{}",
        serde_json::json!({
            "summary": true,
            "port": port_path,
            "baud": DEFAULT_BAUD,
            "ok": ok_count,
            "errors": err_count,
        })
    );
    Ok(())
}

/// Decode a 13-byte ASCII version reply from `init_34` / `init_35`.
pub fn decode_ascii_resp(resp: &[u8]) -> Result<String, String> {
    if !verify_frame(resp) {
        return Err(format!("invalid crc (len={}): {}", resp.len(), hex_str(resp)));
    }
    if resp.len() < 6 {
        return Err(format!("short ascii reply (len={}): {}", resp.len(), hex_str(resp)));
    }
    let payload = &resp[3..resp.len() - 2];
    let s: String = payload
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .filter(|&b| (0x20..0x7f).contains(&b))
        .map(|b| b as char)
        .collect();
    Ok(s)
}

/// Live-verified IEC 61851 CP status codes:
/// `3` = plugged in & ready, `5` = plugged in & paused by EVSE, `6` = charging.
pub fn is_plugged_in(cp_status: u8) -> bool {
    matches!(cp_status, 3 | 5 | 6)
}

pub fn classify_status(online: bool, raw_state: u8, cp_status: u8) -> &'static str {
    if !online {
        return "offline";
    }
    if raw_state == 2 || cp_status == 6 {
        return "charging";
    }
    match cp_status {
        5 => "paused",
        3 => "connected",
        _ => "disconnected",
    }
}

/// Returns true when the EV schedule allows charging at local timestamp `now_unix`.
pub fn ev_schedule_active(ev_cfg: &EvConfig, now_unix: i64) -> bool {
    if ev_cfg.schedule_slots.is_empty() {
        return false;
    }
    if !ev_cfg.repeat_daily
        && ev_cfg.schedule_until != 0
        && now_unix >= ev_cfg.schedule_until as i64
    {
        return false;
    }
    let idx = crate::policy::local_quarter_index(now_unix);
    ev_cfg.schedule_slots.get(idx).copied().unwrap_or(false)
}

/// Pure IEC 61851 + symmetric 3-phase fuse regulator with thermal melting-fuse
/// tolerance and asymmetric ramp-down / ramp-up hysteresis (Fas 3B + Fas 4).
#[derive(Clone, Debug, Default)]
pub struct EvRegulator {
    pub current_target_a: u8,
    pub last_change_unix: u64,
    pub thermal_overload_since: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvDecision {
    /// `0` = stop / actively block; `6..=16` = charge at this symmetric 3-phase current.
    pub target_a: u8,
    pub reason: String,
}

impl EvRegulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn step(
        &mut self,
        ev_cfg: &EvConfig,
        pol_cfg: &PolicyConfig,
        st: &State,
        ev_charging: bool,
        ev_plugged_in: bool,
        ev_current_a: [f64; 3],
        now_unix: u64,
    ) -> EvDecision {
        let user_max = ev_cfg.max_current_a.clamp(MIN_AMPS, MAX_AMPS);
        let mode = ev_cfg.mode.trim().to_ascii_lowercase();

        // 1. Check whether the configured mode wants charging right now.
        let want_charge = match mode.as_str() {
            "now" => true,
            "schedule" => ev_schedule_active(ev_cfg, now_unix as i64),
            "solar" => {
                // Surplus = PV export (negative grid net_w) + whatever EV is already drawing.
                let ev_w = if ev_charging { st.ev.power_w } else { 0.0 };
                let surplus_w = (-st.meter.net_w_avg) + ev_w;
                let threshold_w = if ev_charging { 3600.0 } else { 4200.0 };
                surplus_w >= threshold_w
            }
            _ => false, // "off" or unknown -> actively block
        };

        if !want_charge {
            self.current_target_a = 0;
            self.thermal_overload_since = None;
            let reason = match mode.as_str() {
                "schedule" => "outside EV schedule (blocked)".into(),
                "solar" => "waiting for solar surplus (blocked)".into(),
                _ => "EV mode off (blocked)".into(),
            };
            return EvDecision { target_a: 0, reason };
        }

        if !ev_plugged_in {
            self.current_target_a = 0;
            self.thermal_overload_since = None;
            return EvDecision {
                target_a: 0,
                reason: format!("mode {mode}: waiting for car"),
            };
        }

        // 2. If fuse protection is disabled (fuse_limit_a <= 0), use user_max directly.
        if pol_cfg.fuse_limit_a <= 0.0 {
            self.current_target_a = user_max;
            self.thermal_overload_since = None;
            return EvDecision {
                target_a: user_max,
                reason: format!("mode {mode}: {user_max} A (no fuse limit)"),
            };
        }

        // 3. Two-stage stale B-sensor fail-safe.
        let age = now_unix.saturating_sub(st.meter.updated_at);
        if !st.meter.available || age > 30 {
            self.current_target_a = 0;
            self.thermal_overload_since = None;
            return EvDecision {
                target_a: 0,
                reason: "fuse fail-safe: meter stale >30s -> paused".into(),
            };
        }

        // 4. Compute clean house load per phase (subtracting EV + actual per-phase battery charge).
        let hard_spike_a = pol_cfg.fuse_limit_a * 1.20;
        let target_fuse_a = (pol_cfg.fuse_limit_a - pol_cfg.fuse_margin_a.max(0.0)).max(1.0);
        let bat_charge_total_w = st.battery.power_w.max(0.0);
        let pos_pp: [f64; 3] = std::array::from_fn(|p| st.policy.per_phase_w[p].max(0) as f64);
        let pos_sum: f64 = pos_pp.iter().sum();
        let bat_phase_w: [f64; 3] = if pos_sum > 1.0 {
            let scale = (bat_charge_total_w / pos_sum).clamp(0.0, 1.15);
            std::array::from_fn(|p| pos_pp[p] * scale)
        } else {
            [bat_charge_total_w / 3.0; 3]
        };

        let mut worst_house_a = 0.0f64;
        let mut max_grid_a = 0.0f64;
        for p in 0..3 {
            let v = if st.meter.voltage_v[p] > 180.0 {
                st.meter.voltage_v[p]
            } else {
                230.0
            };
            let grid_a = if st.meter.power_w[p] >= 0 {
                st.meter.current_a[p].max(st.meter.power_w[p] as f64 / v)
            } else {
                st.meter.power_w[p] as f64 / v
            };
            if grid_a > max_grid_a {
                max_grid_a = grid_a;
            }
            let ev_a = if ev_charging { ev_current_a[p].max(0.0) } else { 0.0 };
            let bat_a = bat_phase_w[p] / v;
            let house_a = (grid_a - ev_a - bat_a).max(0.0);
            if house_a > worst_house_a {
                worst_house_a = house_a;
            }
        }

        // Stage 1 hard spike (>120% of fuse_limit_a): pause immediately.
        if max_grid_a > hard_spike_a {
            self.current_target_a = 0;
            self.last_change_unix = now_unix;
            self.thermal_overload_since = None;
            return EvDecision {
                target_a: 0,
                reason: format!(
                    "fuse hard spike ({max_grid_a:.1} A > {hard_spike_a:.1} A) -> paused"
                ),
            };
        }

        // Symmetric 3-phase available amps for EV.
        let mut avail_a = (target_fuse_a - worst_house_a).floor() as i32;
        if age > 15 {
            avail_a /= 2;
        }
        let avail_u8 = avail_a.clamp(0, user_max as i32) as u8;

        // 5. IEC 61851 6 A minimum + thermal gG melting-fuse window.
        if avail_u8 < MIN_AMPS {
            if !ev_charging {
                self.current_target_a = 0;
                self.thermal_overload_since = None;
                return EvDecision {
                    target_a: 0,
                    reason: format!(
                        "fuse headroom {avail_u8} A < {MIN_AMPS} A (worst house {worst_house_a:.1} A) -> waiting"
                    ),
                };
            }
            // Already charging and below hard spike (120%): hold 6 A for the thermal window
            // before pausing, so brief house spikes don't nuisance-trip the car contactor.
            let since = *self.thermal_overload_since.get_or_insert(now_unix);
            let elapsed = now_unix.saturating_sub(since);
            if elapsed >= ev_cfg.thermal_window_secs {
                self.current_target_a = 0;
                self.last_change_unix = now_unix;
                self.thermal_overload_since = None;
                return EvDecision {
                    target_a: 0,
                    reason: format!(
                        "fuse thermal window ({elapsed}s >= {}s) -> paused",
                        ev_cfg.thermal_window_secs
                    ),
                };
            }
            self.current_target_a = MIN_AMPS;
            return EvDecision {
                target_a: MIN_AMPS,
                reason: format!(
                    "fuse thermal hold 6 A ({elapsed}s/{}s, grid {max_grid_a:.1} A)",
                    ev_cfg.thermal_window_secs
                ),
            };
        }

        // Sufficient headroom (>= 6 A): clear thermal timer.
        self.thermal_overload_since = None;

        // 6. Asymmetric ramp-down (fast) / ramp-up (slow hysteresis).
        if self.current_target_a == 0 {
            self.current_target_a = avail_u8;
            self.last_change_unix = now_unix;
        } else if avail_u8 < self.current_target_a {
            if now_unix.saturating_sub(self.last_change_unix) >= ev_cfg.ramp_down_secs {
                self.current_target_a = avail_u8;
                self.last_change_unix = now_unix;
            }
        } else if avail_u8 > self.current_target_a {
            if now_unix.saturating_sub(self.last_change_unix) >= ev_cfg.ramp_up_secs {
                self.current_target_a = avail_u8;
                self.last_change_unix = now_unix;
            }
        }

        let target_a = self.current_target_a.clamp(MIN_AMPS, user_max);
        self.current_target_a = target_a;
        let note = if age > 15 {
            format!("fuse stale >15s (50%): {target_a} A")
        } else if target_a < user_max {
            format!("fuse balanced: {target_a} A (worst house {worst_house_a:.1} A)")
        } else {
            format!("mode {mode}: {target_a} A")
        };
        EvDecision {
            target_a,
            reason: note,
        }
    }
}

/// Start the background EV-gun polling & control thread.
pub fn start(
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    bus: Arc<Bus>,
    sleep: Arc<SleepController>,
) {
    std::thread::Builder::new()
        .name("evgun".into())
        .spawn(move || run_loop(cfg, telem, bus, sleep))
        .expect("spawn evgun thread");
}

fn run_loop(
    cfg_store: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    bus: Arc<Bus>,
    sleep: Arc<SleepController>,
) {
    let mut port: Option<(String, u32, SerialPort)> = None;
    let mut hw_ver = String::new();
    let mut sw_ver = String::new();
    let mut reg = EvRegulator::new();
    let mut last_ac_enable = Instant::now() - Duration::from_secs(3600);
    let mut last_online = false;
    let mut known_max_ampere: u8 = 0;
    let mut last_block_stop = Instant::now() - Duration::from_secs(3600);
    let mut prev_charging = false;
    let mut prev_target_a: u8 = 0;
    let mut ramp_until: u64 = 0;
    let timeout = Duration::from_millis(450);

    loop {
        let full_cfg = cfg_store.get();
        let mut ev_cfg = full_cfg.ev.clone();
        let interval = Duration::from_secs(ev_cfg.poll_interval_secs.max(1));
        let now_cfg = crate::telemetry::now_unix();

        // One-shot EV schedule lifecycle (`repeat_daily = false`): stamp a 24 h
        // deadline if missing, and clear `schedule_slots` once expired.
        if !ev_cfg.repeat_daily && ev_cfg.schedule_slots.iter().any(|&b| b) {
            if ev_cfg.schedule_until == 0 {
                let mut c = full_cfg.clone();
                c.ev.schedule_until = now_cfg + 86_400;
                ev_cfg.schedule_until = c.ev.schedule_until;
                let _ = cfg_store.save(&c);
            } else if now_cfg >= ev_cfg.schedule_until {
                let mut c = full_cfg.clone();
                c.ev.schedule_slots = vec![false; 96];
                c.ev.schedule_until = 0;
                ev_cfg = c.ev.clone();
                if cfg_store.save(&c).is_ok() {
                    telem.add_event(
                        "info",
                        "evgun",
                        "one-shot EV schedule expired after 24 h — cleared",
                    );
                }
            }
        }

        if !ev_cfg.enabled {
            if port.is_some() {
                port = None;
            }
            known_max_ampere = 0;
            telem.update(|s| {
                if s.vehicle_w.abs() > 1e-6 {
                    s.dirty_signals |= crate::telemetry::SIG_VEH;
                }
                s.ev.enabled = false;
                s.ev.online = false;
                s.ev.status = "offline".into();
                s.ev.charging = false;
                s.ev.power_w = 0.0;
                s.ev.target_ampere = 0;
                s.ev.mode = ev_cfg.mode.clone();
                s.ev.reason = "disabled".into();
                s.vehicle_w = 0.0;
            });
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        // Skip polling the EV-gun UART while the inverters are sleeping,
        // draining into sleep, or waking/booting before Modbus ready — the gun
        // board is unpowered until inverters are awake and AC output is enabled.
        if sleep.is_desired_sleep() || !sleep.ready_for_setpoints() {
            last_online = false;
            known_max_ampere = 0;
            let ev_reason = if sleep.is_desired_sleep() {
                "inverters sleeping"
            } else {
                "inverters waking"
            };
            telem.update(|s| {
                if s.vehicle_w.abs() > 1e-6 {
                    s.dirty_signals |= crate::telemetry::SIG_VEH;
                }
                s.ev.enabled = true;
                s.ev.online = false;
                s.ev.status = "sleeping".into();
                s.ev.charging = false;
                s.ev.power_w = 0.0;
                s.ev.target_ampere = 0;
                s.ev.mode = ev_cfg.mode.clone();
                s.ev.reason = ev_reason.into();
                s.vehicle_w = 0.0;
            });
            std::thread::sleep(interval);
            continue;
        }

        // Open/reopen serial port if path or baud changed.
        let need_open = match &port {
            Some((p, b, _)) => p != &ev_cfg.port || *b != ev_cfg.baud,
            None => true,
        };
        if need_open {
            port = None;
            match SerialPort::open_plain(&ev_cfg.port, ev_cfg.baud) {
                Ok(sp) => {
                    port = Some((ev_cfg.port.clone(), ev_cfg.baud, sp));
                }
                Err(e) => {
                    telem.add_event("warn", "evgun", format!("open {}: {e}", ev_cfg.port));
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            }
        }

        let Some((_, _, sp)) = port.as_mut() else {
            std::thread::sleep(interval);
            continue;
        };

        // Read core status (state + cp_status + max_ampere).
        let state_res = read_state(sp, timeout);
        let cp_res = read_cp_status(sp, timeout);

        let (Ok(raw_state), Ok(cp_status)) = (state_res, cp_res) else {
            // EV-gun is silent: if inverters are awake and writes are enabled,
            // assert 0x0FD3 = 1 (ToggleAlternatingCurrent) to power the EV-gun board.
            if last_online {
                telem.add_event("warn", "evgun", "EV-gun offline (no serial reply)");
                last_online = false;
            }
            known_max_ampere = 0;
            if full_cfg.control.writes_enabled
                && !sleep.sleeping()
                && bus.is_connected()
                && last_ac_enable.elapsed() >= Duration::from_secs(30)
            {
                last_ac_enable = Instant::now();
                let inv_to = Duration::from_millis(full_cfg.control.inverter_timeout_ms.max(400));
                let (ok, errs) = bus.enable_ac_output_all(full_cfg.hardware.inverter_slave_id, inv_to);
                if ok > 0 {
                    telem.add_event(
                        "info",
                        "evgun",
                        format!("enabled inverter AC output (0x0FD3=1) on {ok} inverter(s)"),
                    );
                } else if !errs.is_empty() {
                    telem.add_event(
                        "warn",
                        "evgun",
                        format!("0x0FD3=1 failed on {} port(s)", errs.len()),
                    );
                }
            }
            telem.update(|s| {
                if s.vehicle_w.abs() > 1e-6 {
                    s.dirty_signals |= crate::telemetry::SIG_VEH;
                }
                s.ev.enabled = true;
                s.ev.online = false;
                s.ev.status = "offline".into();
                s.ev.charging = false;
                s.ev.power_w = 0.0;
                s.ev.target_ampere = 0;
                s.ev.mode = ev_cfg.mode.clone();
                s.ev.reason = "waiting for EV-gun power (0x0FD3)".into();
                s.vehicle_w = 0.0;
            });
            std::thread::sleep(interval);
            continue;
        };

        // EV-gun answered! Fetch versions once on connect.
        if !last_online || sw_ver.is_empty() || hw_ver.is_empty() {
            if let Ok(rx) = exchange(sp, CMD_READ_INIT_34, timeout) {
                if let Ok(v) = decode_ascii_resp(&rx) {
                    sw_ver = v;
                }
            }
            if let Ok(rx) = exchange(sp, CMD_READ_INIT_35, timeout) {
                if let Ok(v) = decode_ascii_resp(&rx) {
                    hw_ver = v;
                }
            }
            if !last_online {
                telem.add_event(
                    "info",
                    "evgun",
                    format!("EV-gun online (hw={hw_ver}, sw={sw_ver})"),
                );
                last_online = true;
            }
        }

        if let Ok(a) = read_max_ampere(sp, timeout) {
            if (MIN_AMPS..=MAX_AMPS).contains(&a) {
                known_max_ampere = a;
            }
        }
        let mut max_ampere = known_max_ampere;
        let relay_temp = read_relay_temp(sp, timeout).unwrap_or(0.0) as f64;
        let pcb_temp = read_pcb_temp(sp, timeout).unwrap_or(0.0) as f64;
        let mut voltage_v = [0.0f64; 3];
        let mut current_a = [0.0f64; 3];
        for i in 0..3 {
            if let Ok(v) = read_vc(sp, i as u8, timeout) {
                voltage_v[i] = v as f64;
            }
            if let Ok(a) = read_vc(sp, (i + 3) as u8, timeout) {
                current_a[i] = a as f64;
            }
        }

        let plugged = is_plugged_in(cp_status);
        let charging = raw_state == 2;
        let power_w = if charging {
            (0..3).map(|i| voltage_v[i] * current_a[i]).sum::<f64>()
        } else {
            0.0
        };
        let status = classify_status(true, raw_state, cp_status).to_string();
        let now_unix = crate::telemetry::now_unix();

        // Compute load-balanced IEC 61851 target.
        let st_snap = telem.current();
        let decision = reg.step(
            &ev_cfg,
            &full_cfg.policy,
            &st_snap,
            charging,
            plugged,
            current_a,
            now_unix,
        );

        // Actuate when writes are enabled.
        if full_cfg.control.writes_enabled {
            if decision.target_a == 0 {
                // Actively stop/block charging if charging or car is in ready state (cp==3).
                let need_stop = charging
                    || (cp_status == 3 && last_block_stop.elapsed() >= Duration::from_secs(15));
                if need_stop {
                    match toggle_charging(sp, false, timeout) {
                        Ok(()) => {
                            last_block_stop = Instant::now();
                            if charging {
                                telem.add_event(
                                    "info",
                                    "evgun",
                                    format!("EV charging stopped ({})", decision.reason),
                                );
                            }
                        }
                        Err(e) => {
                            telem.add_event("warn", "evgun", format!("stop failed: {e}"));
                        }
                    }
                }
            } else {
                let target_a = decision.target_a.clamp(MIN_AMPS, MAX_AMPS);
                let mut amp_verified = known_max_ampere == target_a;
                if !amp_verified {
                    match set_max_ampere(sp, target_a, timeout) {
                        Ok(()) => {
                            known_max_ampere = target_a;
                            max_ampere = target_a;
                            amp_verified = true;
                            telem.add_event(
                                "info",
                                "evgun",
                                format!("EV max current -> {target_a} A ({})", decision.reason),
                            );
                        }
                        Err(e) => {
                            telem.add_event(
                                "warn",
                                "evgun",
                                format!("set_max_ampere({target_a}) failed: {e}"),
                            );
                            // Safety: if already charging at an unknown or higher
                            // limit when a fuse throttle write fails, pause immediately
                            // rather than allowing 16 A draw above fuse target.
                            if charging && (known_max_ampere == 0 || known_max_ampere > target_a) {
                                let _ = toggle_charging(sp, false, timeout);
                            }
                        }
                    }
                }
                if amp_verified && !charging && plugged {
                    match toggle_charging(sp, true, timeout) {
                        Ok(()) => {
                            telem.add_event(
                                "info",
                                "evgun",
                                format!("EV charging started at {target_a} A ({})", decision.reason),
                            );
                        }
                        Err(e) => {
                            telem.add_event("warn", "evgun", format!("start failed: {e}"));
                        }
                    }
                }
            }
        }

        if !charging {
            ramp_until = 0;
        } else if !prev_charging || decision.target_a > prev_target_a {
            ramp_until = now_unix + ev_cfg.ramp_up_secs + RAMP_RESERVE_MARGIN_SECS;
        }
        prev_charging = charging;
        prev_target_a = decision.target_a;

        let ev_state = EvState {
            enabled: true,
            online: true,
            hw_version: hw_ver.clone(),
            sw_version: sw_ver.clone(),
            raw_state,
            cp_status,
            status,
            plugged_in: plugged,
            charging,
            max_ampere,
            target_ampere: decision.target_a,
            voltage_v,
            current_a,
            power_w: (power_w * 10.0).round() / 10.0,
            relay_temp_c: (relay_temp * 10.0).round() / 10.0,
            pcb_temp_c: (pcb_temp * 10.0).round() / 10.0,
            mode: ev_cfg.mode.clone(),
            reason: decision.reason,
            updated_at: now_unix,
            ramp_until,
        };

        telem.update(|s| {
            let new_veh = ev_state.power_w;
            if (s.vehicle_w - new_veh).abs() > 1e-6 {
                s.dirty_signals |= crate::telemetry::SIG_VEH;
            }
            s.ev = ev_state;
            s.vehicle_w = new_veh;
        });

        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_crc_roundtrip() {
        assert_eq!(
            build_frame(CMD_READ_INIT_34),
            vec![0x01, 0x04, 0x00, 0x34, 0xCE, 0x41]
        );
        assert_eq!(
            build_frame(CMD_READ_STATE),
            vec![0x01, 0x04, 0x00, 0x0A, 0x1E, 0xC0]
        );
        assert_eq!(
            build_frame(CMD_READ_CP_STATUS),
            vec![0x01, 0x04, 0x00, 0x10, 0xD5, 0x41]
        );
        let f = build_frame(CMD_READ_STATE);
        assert!(verify_frame(&f));

        let mut bad = f.clone();
        bad[5] ^= 0x01;
        assert!(!verify_frame(&bad));
        assert!(!verify_frame(&[0x01, 0x04, 0x00, 0x0A]));
    }

    #[test]
    fn decode_u8_state_cp_and_amps() {
        // state = 2 (charging)
        let state_frame = build_frame(&[0x01, 0x04, 0x01, 0x02]);
        assert_eq!(decode_u8_resp(&state_frame).unwrap(), 2);

        // cp_status = 3
        let cp_frame = build_frame(&[0x01, 0x04, 0x01, 0x03]);
        assert_eq!(decode_u8_resp(&cp_frame).unwrap(), 3);

        // max_ampere = 16
        let amp_frame = build_frame(&[0x01, 0x03, 0x01, 0x10]);
        assert_eq!(decode_u8_resp(&amp_frame).unwrap(), 16);

        // invalid CRC rejected
        let mut corrupted = amp_frame.clone();
        corrupted[3] = 0x06;
        assert!(decode_u8_resp(&corrupted).is_err());
    }

    #[test]
    fn decode_f32_temps_and_vc() {
        let v: f32 = 231.5;
        let b = v.to_be_bytes();
        let frame = build_frame(&[0x01, 0x04, 0x04, b[0], b[1], b[2], b[3]]);
        let got = decode_f32_resp(&frame).unwrap();
        assert!((got - 231.5).abs() < 1e-4);

        let t: f32 = 24.75;
        let tb = t.to_be_bytes();
        let tframe = build_frame(&[0x01, 0x04, 0x04, tb[0], tb[1], tb[2], tb[3]]);
        assert!((decode_f32_resp(&tframe).unwrap() - 24.75).abs() < 1e-4);

        // short reply rejected
        let short = build_frame(&[0x01, 0x04, 0x02, 0x00, 0x01]);
        assert!(decode_f32_resp(&short).is_err());
    }

    #[test]
    fn decode_write_ack_and_amp_bounds() {
        let ok = build_frame(&[0x01, 0x10, 0x00, 0x30, 0xFF, 0x00]);
        assert!(decode_write_ack(&ok).is_ok());

        let rej = build_frame(&[0x01, 0x10, 0x00, 0x30, 0x00, 0x00]);
        assert!(decode_write_ack(&rej).is_err());

        assert!(validate_amps(5).is_err());
        assert!(validate_amps(6).is_ok());
        assert!(validate_amps(16).is_ok());
        assert!(validate_amps(17).is_err());
    }

    #[test]
    fn decode_ascii_and_cp_classification() {
        let sw = build_frame(b"\x01\x04\x0dV2.2.4.240311");
        assert_eq!(decode_ascii_resp(&sw).unwrap(), "V2.2.4.240311");
        assert!(is_plugged_in(3));
        assert!(is_plugged_in(5));
        assert!(is_plugged_in(6));
        assert!(!is_plugged_in(0));
        assert!(!is_plugged_in(1));
        assert_eq!(classify_status(false, 0, 3), "offline");
        assert_eq!(classify_status(true, 0, 3), "connected");
        assert_eq!(classify_status(true, 0, 5), "paused");
        assert_eq!(classify_status(true, 2, 6), "charging");
        assert_eq!(classify_status(true, 0, 0), "disconnected");
    }

    fn test_state(meter_a: [f64; 3], now: u64, age: u64) -> State {
        let mut st = State::default();
        st.meter.available = true;
        st.meter.updated_at = now.saturating_sub(age);
        st.meter.voltage_v = [230.0, 230.0, 230.0];
        st.meter.current_a = meter_a;
        st.meter.power_w = [
            (meter_a[0] * 230.0) as i32,
            (meter_a[1] * 230.0) as i32,
            (meter_a[2] * 230.0) as i32,
        ];
        st
    }

    #[test]
    fn regulator_mode_off_and_now_symmetric_headroom() {
        let mut reg = EvRegulator::new();
        let mut ev_cfg = EvConfig::default();
        ev_cfg.enabled = true;
        ev_cfg.max_current_a = 16;
        let mut pol = PolicyConfig::default();
        pol.fuse_limit_a = 20.5;
        pol.fuse_margin_a = 1.0; // target = 19.5 A

        let st = test_state([5.0, 8.0, 10.5], 1000, 1);
        // mode = off -> actively blocked
        ev_cfg.mode = "off".into();
        let d = reg.step(&ev_cfg, &pol, &st, false, true, [0.0; 3], 1000);
        assert_eq!(d.target_a, 0);

        // mode = now -> worst house = 10.5 A, target = 19.5 A -> floor(9.0) = 9 A
        ev_cfg.mode = "now".into();
        let d = reg.step(&ev_cfg, &pol, &st, false, true, [0.0; 3], 1002);
        assert_eq!(d.target_a, 9);

        // Fast ramp-down: L3 house jumps to 12.5 A -> avail = floor(7.0) = 7 A after 2s
        let st_hi = test_state([5.0, 8.0, 12.5], 1004, 1);
        let d = reg.step(&ev_cfg, &pol, &st_hi, true, true, [0.0; 3], 1004);
        assert_eq!(d.target_a, 7);

        // Slow ramp-up hysteresis: L3 drops back to 5 A -> holds 7 A until 30s elapsed
        let st_lo = test_state([5.0, 5.0, 5.0], 1020, 1);
        let d = reg.step(&ev_cfg, &pol, &st_lo, true, true, [0.0; 3], 1020);
        assert_eq!(d.target_a, 7);

        // After 30s elapsed -> ramps up to floor(19.5 - 5.0) = 14 A
        let st_lo2 = test_state([5.0, 5.0, 5.0], 1035, 1);
        let d = reg.step(&ev_cfg, &pol, &st_lo2, true, true, [0.0; 3], 1035);
        assert_eq!(d.target_a, 14);
    }

    #[test]
    fn regulator_thermal_window_hard_spike_and_stale_failsafe() {
        let mut reg = EvRegulator::new();
        let mut ev_cfg = EvConfig::default();
        ev_cfg.enabled = true;
        ev_cfg.mode = "now".into();
        ev_cfg.max_current_a = 10;
        ev_cfg.thermal_window_secs = 120;
        let mut pol = PolicyConfig::default();
        pol.fuse_limit_a = 20.5;
        pol.fuse_margin_a = 1.0;

        // Start charging at 10 A (house = 5 A, EV = 0 A)
        let st0 = test_state([5.0, 5.0, 5.0], 2000, 1);
        assert_eq!(reg.step(&ev_cfg, &pol, &st0, false, true, [0.0; 3], 2000).target_a, 10);

        // Moderate overload while charging: house L3 = 16 A, EV = 6 A -> grid = 22 A (< 24.6 A hard spike)
        // avail = 19.5 - 16 = 3.5 A (< 6 A), so holds 6 A during thermal window
        let st_mod = test_state([11.0, 11.0, 22.0], 2010, 1);
        assert_eq!(reg.step(&ev_cfg, &pol, &st_mod, true, true, [6.0, 6.0, 6.0], 2010).target_a, 6);
        let st_mod2 = test_state([11.0, 11.0, 22.0], 2100, 1);
        assert_eq!(reg.step(&ev_cfg, &pol, &st_mod2, true, true, [6.0, 6.0, 6.0], 2100).target_a, 6);
        // Past 120s thermal window -> pauses (0 A)
        let st_mod_end = test_state([11.0, 11.0, 22.0], 2131, 1);
        assert_eq!(reg.step(&ev_cfg, &pol, &st_mod_end, true, true, [6.0, 6.0, 6.0], 2131).target_a, 0);

        // Hard spike > 120% (20.5 * 1.20 = 24.6 A) -> immediate pause
        let st_spike = test_state([10.0, 10.0, 25.0], 2200, 1);
        assert_eq!(reg.step(&ev_cfg, &pol, &st_spike, true, true, [6.0, 6.0, 6.0], 2200).target_a, 0);

        // Stale meter > 30s -> immediate pause
        let st_stale = test_state([5.0, 5.0, 5.0], 2300, 35);
        assert_eq!(reg.step(&ev_cfg, &pol, &st_stale, true, true, [6.0, 6.0, 6.0], 2300).target_a, 0);
    }

    #[test]
    fn asymmetric_battery_charge_does_not_overestimate_heavy_phase_headroom() {
        let mut reg = EvRegulator::new();
        let mut ev_cfg = EvConfig::default();
        ev_cfg.enabled = true;
        ev_cfg.mode = "now".into();
        ev_cfg.max_current_a = 16;
        let mut pol = PolicyConfig::default();
        pol.fuse_limit_a = 20.5;
        pol.fuse_margin_a = 1.0; // continuous target = 19.5 A

        // L1 and L2 are charging battery at 3450 W (15 A @ 230 V) + 1 A house = 16 A grid;
        // L3 has heat pump drawing 18.0 A house load and 0 W battery charge!
        // Total battery charge = 6900 W, per_phase_w = [3450, 3450, 0].
        // Real house load on L3 is 18.0 A -> available symmetric EV headroom is 1.5 A (< 6 A -> 0 A!).
        let mut st = test_state([16.0, 16.0, 18.0], 3000, 1);
        st.battery.power_w = 6900.0;
        st.policy.per_phase_w = [3450, 3450, 0];
        let d = reg.step(&ev_cfg, &pol, &st, false, true, [0.0; 3], 3000);
        assert_eq!(
            d.target_a, 0,
            "EV must NOT start when L3 house load is 18 A and battery charges only on L1/L2: {d:?}"
        );
    }

    #[test]
    fn one_shot_ev_schedule_expires_at_schedule_until() {
        let mut ev_cfg = EvConfig::default();
        ev_cfg.schedule_slots = vec![true; 96];
        ev_cfg.repeat_daily = false;
        ev_cfg.schedule_until = 5_000;
        assert!(ev_schedule_active(&ev_cfg, 4_999));
        assert!(!ev_schedule_active(&ev_cfg, 5_000));
        ev_cfg.repeat_daily = true;
        assert!(ev_schedule_active(&ev_cfg, 9_999));
    }
}
