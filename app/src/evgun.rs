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

use crate::modbus;
use crate::serial::SerialPort;
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: &str = "/dev/ttyCH9344USB4";
pub const DEFAULT_BAUD: u32 = 9600;
pub const MIN_AMPS: u8 = 6;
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
}
