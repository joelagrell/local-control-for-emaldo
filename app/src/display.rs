// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// E-ink panel driver (/dev/fb0). Port of internal/display/display.go.
//
// e-ink specifics (the panel is electrophoretic — vendor strings
// "eink"/"ePD"):
//   - grayscale only; "colors" map to black/white, SOC is text + a battery
//     outline glyph, not color.
//   - flush = msync(MS_SYNC) of the mapping. That is what the vendor app
//     does (RE of internal/display/abi, see docs/ISSUES.md #1): it opens
//     /dev/fb0 O_RDWR, mmaps it, memmoves packed pixels in, and its only
//     "refresh" call is mappedFramebuffer.Sync -> os.File.Sync (fsync of
//     the fb fd). On a char device that reaches the fb driver's fsync hook
//     (if it has one) which schedules the deferred screen update; msync on
//     the same mapping is the equivalent from our side.
//   - the vendor app issues no fb ioctls at all (FBIOGET_* are only ever
//     used by fbcon, not by app.bin); FBIOPUT_VSCREENINFO was a no-op
//     guess. On a char device we msync; a regular file (emulator) has no
//     fsync path that does anything, so we skip it there.
//   - full refreshes flash: we draw into a shadow buffer, write only
//     changed bytes, refresh at most every REFRESH_INTERVAL and only when
//     the visible content changed.
//
// The emulator backs /dev/fb0 with a regular file (15001 bytes, 400x300,
// 1 bpp, row stride 50), so when FBIOGET_* fail we fall back to exactly
// that geometry and to the file backend (no msync).

use crate::config::Store as ConfigStore;
use crate::font;
use crate::telemetry::Store as TelemStore;
use std::sync::Arc;
use std::time::Duration;

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;
// No custom ioctl here on purpose. The panel is the NXP mxc_epdc controller
// (`fb_uc8276`), whose update path only the closed vendor kernel module knows;
// `FBIO_LCD_CHANGE_CONTROL` and the legacy 0x46xx numbers all return ENOTTY on
// this unit (probed 2026-11-27, docs/ISSUES.md #1), and `/dev/mem` is blocked,
// so the number cannot be recovered from the running kernel. The vendor app's
// own update trigger is the fsync this module already does.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// How the e-ink panel is told to pick up new pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlushMode {
    /// Live /dev/fb0 char device: the kernel ends up with an fsync on the fb
    /// file, so the vendor path (and ours) is msync(MS_SYNC).
    Msync,
    /// Regular-file backend (emulator): writing the mapping is the update.
    File,
}

// Ink polarity, set from the panel itself: with the buffer holding 0x00 for
// paper the display showed WHITE text on a black field, so this panel inverts
// whatever we write. Paper must therefore be max and ink 0x00.
const INK_POLARITY_NORMAL: bool = false;

#[repr(C)]
#[derive(Default)]
struct FbVarScreenInfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: [u32; 4],
    green: [u32; 4],
    blue: [u32; 4],
    transp: [u32; 4],
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct FbFixScreenInfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    fb_type: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

pub struct Renderer {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
}

impl Renderer {
    pub fn new(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<Renderer> {
        let r = Arc::new(Renderer { cfg, telem });
        let r2 = r.clone();
        std::thread::Builder::new()
            .name("display".into())
            .spawn(move || r2.run())
            .expect("spawn display thread");
        r
    }

    fn run(&self) {
        let cfg = self.cfg.get();
        let path = cfg.hardware.framebuffer.clone();
        let file = match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => f,
            Err(e) => {
                self.telem
                    .add_event("warn", "display", format!("no {path}: {e}"));
                return;
            }
        };
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&file);

        let mut vi = FbVarScreenInfo::default();
        let mut fi = FbFixScreenInfo::default();
        let have_ioctl = unsafe {
            libc::ioctl(fd, FBIOGET_VSCREENINFO, &mut vi) == 0
                && libc::ioctl(fd, FBIOGET_FSCREENINFO, &mut fi) == 0
        };
        let (xres, yres, bpp, line_len, size, mode) = if have_ioctl && fi.smem_len > 0 && fi.smem_len < (64 << 20) {
            (
                vi.xres as usize,
                vi.yres as usize,
                vi.bits_per_pixel as usize,
                fi.line_length as usize,
                fi.smem_len as usize,
                FlushMode::Msync,
            )
        } else {
            // Emulator fallback: regular file, 400x300 @ 1bpp, stride 50.
            let size = file.metadata().map(|m| m.len() as usize).unwrap_or(15001);
            let size = if size >= 15001 { 15001 } else { size };
            self.telem.add_event(
                "info",
                "display",
                "fb ioctls unavailable; assuming 400x300 1bpp (emulator file backend)",
            );
            (400, 300, 1, 50, size, FlushMode::File)
        };
        if size == 0 || xres == 0 || yres == 0 {
            self.telem.add_event("warn", "display", "bad fb geometry");
            return;
        }

        let buf = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if buf == libc::MAP_FAILED {
            self.telem.add_event(
                "warn",
                "display",
                format!("mmap: {}", std::io::Error::last_os_error()),
            );
            return;
        }
        let fb0 = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, size) };
        let mut shadow = vec![0u8; size];

        let maxv: u8 = if bpp >= 8 { 0xFF } else { 0xFF >> (8 - bpp) };
        let (white, black) = if INK_POLARITY_NORMAL {
            (0u8, maxv)
        } else {
            (maxv, 0u8)
        };
        self.telem.add_event(
            "info",
            "display",
            format!(
                "e-ink fb {xres}x{yres} {bpp}bpp, refresh={}",
                match mode {
                    FlushMode::Msync => "msync",
                    FlushMode::File => "file (emulator)",
                }
            ),
        );

        let mut cv = Canvas {
            shadow: &mut shadow,
            xres,
            yres,
            bpp,
            line_len,
            white,
            black,
        };

        // Boot clear. The whole mapping, not just the visible rectangle, so
        // nothing a previous renderer (the other role, the vendor app) left
        // in the buffer survives. Pixels left on an e-ink panel persist until
        // something repaints them, which is why the driver clears the screen
        // it no longer owns.
        //
        // The bridge role does NOT clear by default: there the vendor app
        // draws the panel and its content is wanted. `display_clear_on_start`
        // forces it (e.g. to clean up after a driver run).
        // The byte that fills a whole run of paper pixels (at 1 bpp `white`
        // is a per-pixel value, not a byte pattern).
        let paper_byte = if white != 0 { 0xFFu8 } else { 0x00u8 };
        if cfg.hardware.display_clear_on_start {
            // Full-inversion boot flash: whole panel black; the first
            // content frame below is then a full-screen inversion to paper.
            epd_flash(fb0, black, Some(fd), mode);
            cv.shadow.fill(paper_byte);
        } else {
            // Adopt what is on screen: only our own future changes get written.
            cv.shadow.copy_from_slice(fb0);
        }

        let mut last_fp = String::new();
        let flash_every = cfg.hardware.display_flash_every;
        let mut since_flash = 0u32;
        loop {
            let st = self.telem.current();
            let fp = format!(
                "{:.0}|{:.0}|{:.0}|{:.0}|{}|{}|{}",
                st.battery.soc_percent,
                st.battery.power_w,
                st.grid.net_w,
                st.pv.power_w,
                !st.faults.is_empty(),
                st.inverters.len(),
                st.updated_at / 60 // minute granularity for the clock
            );
            if fp != last_fp {
                last_fp = fp;
                if flash_every > 0 && since_flash >= flash_every {
                    since_flash = 0;
                    epd_flash(fb0, black, Some(fd), mode);
                    // fb0 now holds ink everywhere; reset the shadow to paper
                    // so the content frame is a full-screen inversion.
                    cv.shadow.fill(paper_byte);
                }
                self.render(&mut cv, &st);
                flush_diff(fb0, cv.shadow, Some(fd), mode);
                since_flash += 1;
            }
            std::thread::sleep(REFRESH_INTERVAL);
        }
    }

    fn render(&self, cv: &mut Canvas, st: &crate::telemetry::State) {
        // Full-frame repaint: e-ink keeps whatever is not rewritten, so every
        // element is drawn each time and the canvas is cleared first.
        for y in 0..cv.yres as i32 {
            for x in 0..cv.xres as i32 {
                cv.set_ink(x, y, false);
            }
        }
        let w = cv.xres as i32;
        let h = cv.yres as i32;
        let m = 26; // margin: the first ~24 px of the panel are not addressable

        // Centre: state of charge, large, with the pack glyph under it.
        let pct = format!("{:.0}", st.battery.soc_percent);
        // Digits advance 16 px at scale 2 (8 px cell x2); the sign is drawn at
        // scale 1 and needs a small gap, so the two are laid out together and
        // the group is centred rather than each part separately.
        let pct_w = pct.len() as i32 * 16;
        let sign_gap = 4;
        let sign_w = 7; // the % glyph spans columns 0..6 at scale 1
        let group_w = pct_w + sign_gap + sign_w;
        let cx = (w - group_w) / 2;
        let cy = h / 2 - 34;
        cv.text(cx, cy, &pct, true, true);
        cv.text(cx + pct_w + sign_gap, cy + 10, "%", true, false);
        cv.battery_glyph((w - 22) / 2, h / 2 + 16, st.battery.soc_percent);

        // Left column: production side.
        let rows = [
            ("Solar", st.pv.power_w),
            ("Grid", st.grid.net_w),
            ("Battery", st.battery.power_w),
        ];
        let mut y = h / 4;
        for (label, watts) in rows {
            cv.text(m, y, &format!("{:.1} kW", (watts / 1000.0).abs()), true, true);
            cv.text(m, y + 20, label, true, false);
            y += 64;
        }

        // Right column: consumption side. "Vehicle" and "KeepOn" have no
        // source on this unit yet; kept so the layout reads the same as the
        // vendor panel rather than looking broken.
        let right = [("Vehicle", 0.0f64), ("KeepOn", 0.0), ("Addition", st.grid.net_w)];
        let mut y = h / 4;
        for (label, watts) in right {
            let txt = format!("{:.1} kW", (watts / 1000.0).abs());
            let tw = txt.len() as i32 * 16; // 8 px cell at scale 2
            cv.text(w - m - tw, y, &txt, true, true);
            let lw = label.len() as i32 * 8; // one 8 px cell per scale-1 char
            cv.text(w - m - lw, y + 20, label, true, false);
            y += 64;
        }

        // Top: connectivity / fault strip, and the clock bottom-left, as on
        // the vendor panel where the status row sits above the centre block.
        let status = if st.faults.is_empty() { "OK" } else { st.faults[0].as_str() };
        let sw = status.len() as i32 * 8;
        cv.text((w - sw) / 2, 6, status, true, false);

        let secs = st.updated_at % 86400;
        cv.text(
            m,
            h - 16,
            &format!("{:02}:{:02}", secs / 3600, (secs / 60) % 60),
            true,
            false,
        );
    }
}

/// Forced full-inversion cycle: drive the whole panel black, and let the
/// caller's next repaint (paper background + ink content) be a full-frame
/// write in the opposite direction — so the controller sees the entire
/// sheet change in both directions and must run full-update waveforms.
/// That re-erases accumulated particle charge (ghosting) and alternates
/// the drive polarity across the sheet (VCOM balance, the banding).
///
/// Deliberately one phase, not three: full-screen waveforms take on the
/// order of a second and the closed vendor module merges submissions
/// while the panel is busy. The live panel dropped the trailing white
/// phase of the old black-white sequence (800 ms apart), stayed dark,
/// and every content update after it was dark-on-dark — visible only as
/// black bars. One long black phase followed by the full content frame
/// cannot land in the wrong half-cycle.
fn epd_flash(
    fb0: &mut [u8],
    black: u8,
    fd: Option<std::os::unix::io::RawFd>,
    mode: FlushMode,
) {
    for b in fb0.iter_mut() {
        *b = black;
    }
    refresh(fb0, fd, mode);
    if mode == FlushMode::Msync {
        // Outlast the full-screen waveform before submitting the content.
        std::thread::sleep(Duration::from_millis(1500));
    }
}

/// Writes only changed shadow bytes to the panel and, on a live fb char
/// device, asks the kernel to push them to the controller with
/// msync(MS_SYNC) — the same thing the vendor app's framebuffer Sync does
/// (see `refresh`). Returns whether anything changed.
fn flush_diff(
    fb0: &mut [u8],
    shadow: &[u8],
    fd: Option<std::os::unix::io::RawFd>,
    mode: FlushMode,
) -> bool {
    let mut dirty = false;
    let n = shadow.len().min(fb0.len());
    for i in 0..n {
        if shadow[i] != fb0[i] {
            fb0[i] = shadow[i];
            dirty = true;
        }
    }
    if dirty {
        refresh(fb0, fd, mode);
    }
    dirty
}

/// Trigger the panel update for an mmapped framebuffer.
///
/// RE evidence (app.bin internal/display/abi):
///   renderer.flushFrame  = writeScreenData + sync
///   renderer.sync        calls *(fwbuf+0x1c)+0x14 == mappedFramebuffer.Sync
///   mappedFramebuffer.Sync = os.(*File).Sync   (i.e. fsync, no ioctl)
/// On the live /dev/fb0 char device that fsync reaches the e-ink driver's
/// fb_ops fsync hook (if present), which schedules the deferred screen
/// update; msync on the shared mapping is the equivalent from our side. A
/// regular-file backend (emulator) just keeps the written bytes.
fn refresh(fb0: &[u8], fd: Option<std::os::unix::io::RawFd>, mode: FlushMode) {
    match mode {
        FlushMode::Msync => unsafe {
            libc::msync(
                fb0.as_ptr() as *mut libc::c_void,
                fb0.len(),
                libc::MS_SYNC,
            );
            // The vendor's own trigger, verbatim: fsync of the fb fd.
            if let Some(fd) = fd {
                let _ = libc::fsync(fd);
            }
        },
        FlushMode::File => {
            // No controller behind a regular file; keep the fd argument for
            // API symmetry with the char-device path.
            let _ = fd;
        }
    }
}

struct Canvas<'a> {
    shadow: &'a mut [u8],
    xres: usize,
    yres: usize,
    bpp: usize,
    line_len: usize,
    white: u8,
    black: u8,
}

impl<'a> Canvas<'a> {
    fn set_ink(&mut self, x: i32, y: i32, ink: bool) {
        if x < 0 || y < 0 || x >= self.xres as i32 || y >= self.yres as i32 {
            return;
        }
        let bpp = self.bpp.min(8);
        let bit = x as usize * bpp;
        let o = y as usize * self.line_len + bit / 8;
        if o >= self.shadow.len() {
            return;
        }
        let val = if ink { self.black } else { self.white };
        match bpp {
            1 => {
                // Honour the panel polarity: which bit means ink comes from
                // `white`/`black`, not from a hard assumption. On this panel
                // paper is the set bit; writing ink as the set bit (the old
                // behaviour) produced light text on a dark field.
                let mask = 0x80u8 >> (bit % 8);
                if val != 0 {
                    self.shadow[o] |= mask;
                } else {
                    self.shadow[o] &= !mask;
                }
            }
            8 => self.shadow[o] = val,
            _ => {
                let shift = 8 - bpp - (bit % 8);
                let mask = ((1u16 << bpp) - 1) as u8;
                self.shadow[o] = (self.shadow[o] & !(mask << shift)) | ((val & mask) << shift);
            }
        }
    }

    fn text(&mut self, x: i32, y: i32, s: &str, _ink: bool, big: bool) {
        let scale = if big { 2 } else { 1 };
        let mut cx = x;
        let mut cy = y;
        for ch in s.chars() {
            if ch == '\n' {
                cy += 9 * scale;
                cx = x;
                continue;
            }
            let g = font::glyph(ch);
            for (row, &bits) in g.iter().enumerate() {
                for col in 0..8 {
                    let on = bits & (1 << (7 - col)) != 0;
                    for sy in 0..scale {
                        for sx in 0..scale {
                            // Every pixel of the cell is written, set or not:
                            // a scaled glyph must clear its own background,
                            // otherwise the gaps between strokes keep whatever
                            // was underneath and the character reads as a blob.
                            self.set_ink(
                                cx + col as i32 * scale + sx,
                                cy + row as i32 * scale + sy,
                                on,
                            );
                        }
                    }
                }
            }
            // Advance a full cell. Glyphs occupy columns 0..6 with column 7
            // as the inter-character gap; the old 6 px pitch made the next
            // character's cell clear the previous glyph's rightmost columns,
            // cutting 1-2 px off capitals' right edges.
            cx += 8 * scale;
        }
    }

    /// Battery outline with fill level at (x,y), 24x10 logical pixels.
    fn battery_glyph(&mut self, x: i32, y: i32, pct: f64) {
        let w = 22;
        let h = 10;
        for i in 0..w {
            self.set_ink(x + i, y, true);
            self.set_ink(x + i, y + h, true);
        }
        for j in 0..=h {
            self.set_ink(x, y + j, true);
            self.set_ink(x + w, y + j, true);
        }
        for j in (2..h - 1).step_by(2) {
            self.set_ink(x + w + 1, y + j, true);
            self.set_ink(x + w + 2, y + j, true);
        }
        let fill = ((w - 2) as f64 * pct.clamp(0.0, 100.0) / 100.0) as i32;
        for i in 1..=fill {
            for j in 1..h {
                self.set_ink(x + i, y + j, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ink_honours_the_1bpp_panel_polarity() {
        // On the live panel paper is the SET bit (white = maxv at 1 bpp).
        // Ink must therefore clear the bit; the old path ignored the
        // constants and painted light text on a dark field.
        let mut buf = vec![0u8; 50];
        let mut cv = Canvas {
            shadow: &mut buf,
            xres: 400,
            yres: 1,
            bpp: 1,
            line_len: 50,
            white: 0xFF >> 7,
            black: 0,
        };
        cv.set_ink(0, 0, true); // ink
        assert_eq!(cv.shadow[0] & 0x80, 0, "ink must clear the bit on this panel");
        cv.set_ink(1, 0, false); // paper
        assert_eq!(cv.shadow[0] & 0x40, 0x40, "paper must set the bit on this panel");
    }

    #[test]
    fn canvas_1bpp() {
        let mut buf = vec![0u8; 50 * 4];
        let mut cv = Canvas {
            shadow: &mut buf,
            xres: 400,
            yres: 4,
            bpp: 1,
            line_len: 50,
            white: 0,
            black: 0xFF,
        };
        cv.set_ink(0, 0, true);
        assert_eq!(cv.shadow[0], 0x80);
        cv.set_ink(7, 0, true);
        assert_eq!(cv.shadow[0], 0x81);
        cv.set_ink(8, 0, true);
        assert_eq!(cv.shadow[1], 0x80);
        cv.set_ink(0, 1, true);
        assert_eq!(cv.shadow[50], 0x80);
        // out of bounds: no panic
        cv.set_ink(-1, -1, true);
        cv.set_ink(400, 0, true);
    }

    #[test]
    fn a_boot_clear_repaints_the_whole_buffer() {
        // The leftover-pixels bug: a previous renderer's content outside the
        // visible rectangle must not survive the clear.
        let mut fb = vec![0xFFu8; 15001];
        let white = 0u8;
        let shadow = vec![white; 15001];
        assert!(flush_diff(&mut fb, &shadow, None, FlushMode::File));
        assert!(fb.iter().all(|b| *b == white), "stale bytes survived the clear");
    }

    #[test]
    fn flush_diff_copies_only_changes() {
        let mut fb = vec![0u8; 8];
        let shadow = vec![1u8, 0, 2, 0, 0, 5, 0, 0];
        // File backend: no controller, no fd.
        let dirty = flush_diff(&mut fb, &shadow, None, FlushMode::File);
        assert!(dirty);
        assert_eq!(fb, shadow);
        // Second flush with identical content is a no-op.
        assert!(!flush_diff(&mut fb, &shadow, None, FlushMode::File));
    }

    #[test]
    fn flush_diff_handles_short_shadow() {
        let mut fb = vec![0u8; 4];
        let shadow = vec![7u8, 7];
        assert!(flush_diff(&mut fb, &shadow, None, FlushMode::File));
        assert_eq!(fb, vec![7, 7, 0, 0]);
    }
}
