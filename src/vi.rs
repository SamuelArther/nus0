//! VI: the Video Interface. It reads the picture (the "framebuffer") out of
//! RDRAM line by line and sends it to the TV.
//!
//! The VI counts "half-lines" (NTSC has 525 of them per frame: 262.5 lines).
//! When its counter reaches VI_V_INTR it interrupts the CPU, which is how games
//! know a frame has gone by.
//!
//! The framebuffer can be 16 bits per pixel (5 bits red, 5 green, 5 blue, 1 alpha)
//! or 32 bits per pixel (8 bits each of red, green, blue, alpha).

/// The VI's clock (NTSC): 48.681812 MHz. The CPU runs at 93.75 MHz.
const VI_CLOCK_HZ: f64 = 48_681_812.0;
const CPU_HZ: f64 = 93_750_000.0;

pub struct Vi {
    pub ctrl: u32,
    pub origin: u32,
    pub width: u32,
    pub v_intr: u32,
    /// The current half-line (bits 9:1) and field (bit 0).
    pub v_current: u32,
    pub burst: u32,
    pub v_total: u32,
    pub h_total: u32,
    pub h_total_leap: u32,
    pub h_video: u32,
    pub v_video: u32,
    pub v_burst: u32,
    pub x_scale: u32,
    pub y_scale: u32,
    pub test_addr: u32,
    pub staged_data: u32,
    /// CPU cycles until the next line starts.
    pub line_countdown: f64,
    /// Number of whole frames (fields) shown so far.
    pub frames: u64,
    /// The real line counter: it keeps going even while the VI is switched off
    /// (V_CURRENT then reads 0).
    line: u32,
}

impl Default for Vi {
    fn default() -> Self {
        Self::new()
    }
}

impl Vi {
    pub fn new() -> Vi {
        Vi {
            ctrl: 0,
            origin: 0,
            width: 0,
            v_intr: 0x3FF,
            v_current: 0,
            burst: 0,
            v_total: 0,
            h_total: 0,
            h_total_leap: 0,
            h_video: 0,
            v_video: 0,
            v_burst: 0,
            x_scale: 0,
            y_scale: 0,
            test_addr: 0,
            staged_data: 0,
            line_countdown: 0.0,
            frames: 0,
            line: 0,
        }
    }

    pub fn read(&self, addr: u32) -> u32 {
        match (addr >> 2) & 0xF {
            0 => self.ctrl,
            1 => self.origin,
            2 => self.width,
            3 => self.v_intr,
            4 => self.v_current,
            5 => self.burst,
            6 => self.v_total,
            7 => self.h_total,
            8 => self.h_total_leap,
            9 => self.h_video,
            10 => self.v_video,
            11 => self.v_burst,
            12 => self.x_scale,
            13 => self.y_scale,
            14 => self.test_addr,
            _ => self.staged_data,
        }
    }

    /// Write a VI register. Returns true if the VI interrupt should be cleared.
    pub fn write(&mut self, addr: u32, v: u32) -> bool {
        match (addr >> 2) & 0xF {
            0 => self.ctrl = v & 0x1_FBFF,
            1 => self.origin = v & 0xFF_FFFF,
            2 => self.width = v & 0xFFF,
            3 => self.v_intr = v & 0x3FF,
            4 => return true, // writing V_CURRENT acknowledges the interrupt
            5 => self.burst = v & 0x3FFF_FFFF,
            6 => self.v_total = v & 0x3FF,
            7 => self.h_total = v & 0x1F_0FFF,
            8 => self.h_total_leap = v & 0xFFF_0FFF,
            9 => self.h_video = v & 0x03FF_03FF,
            10 => self.v_video = v & 0x03FF_03FF,
            11 => self.v_burst = v & 0x03FF_03FF,
            12 => self.x_scale = v & 0x0FFF_0FFF,
            13 => self.y_scale = v & 0x0FFF_0FFF,
            14 => self.test_addr = v & 0x7F,
            _ => self.staged_data = v,
        }
        false
    }

    /// How many CPU cycles one scanline lasts, from VI_H_TOTAL (in VI clocks).
    pub fn cycles_per_line(&self) -> f64 {
        let h = self.h_total & 0xFFF;
        let h = if h == 0 { 3093 } else { h }; // NTSC default
        (h as f64 + 1.0) * (CPU_HZ / VI_CLOCK_HZ)
    }

    /// Half-lines per field.
    fn total_halflines(&self) -> u32 {
        let t = self.v_total & 0x3FF;
        if t == 0 { 525 } else { t + 1 }
    }

    /// Move to the next scanline. Returns (interrupt?, new frame started?).
    pub fn next_line(&mut self) -> (bool, bool) {
        let total = self.total_halflines();
        let interlaced = self.v_total & 1 == 0 && self.v_total != 0;
        let mut line = self.line >> 1;
        let mut field = self.line & 1;
        let mut new_frame = false;
        line += 1;
        // The last line of the field: an even field is one line longer if the total is odd.
        let lines = if interlaced && field == 0 { (total + 1) / 2 } else { total / 2 };
        if line >= lines.max(1) {
            line = 0;
            new_frame = true;
            self.frames += 1;
            if interlaced {
                field ^= 1;
            }
        }
        self.line = (line << 1) | field;
        self.v_current = self.line;
        if self.ctrl & 3 == 0 {
            // VI off: no counting, no interrupts (but frames still go by, so --frames works).
            self.v_current = 0;
            return (false, new_frame);
        }
        let irq = (self.v_current >> 1) == (self.v_intr >> 1);
        (irq, new_frame)
    }

    /// Size of the part of the framebuffer that the VI is showing: (width,
    /// height) in framebuffer pixels. The VI's scale registers say how many
    /// framebuffer pixels fit across the visible screen area (1.0 = 0x400).
    pub fn output_size(&self) -> (u32, u32) {
        let h_start = (self.h_video >> 16) & 0x3FF;
        let h_end = self.h_video & 0x3FF;
        let v_start = (self.v_video >> 16) & 0x3FF;
        let v_end = self.v_video & 0x3FF;
        let xs = self.x_scale & 0xFFF;
        let ys = self.y_scale & 0xFFF;
        let w = (h_end.saturating_sub(h_start) * xs) >> 10;
        // V_VIDEO counts half-lines, so the screen has half that many lines.
        let h = ((v_end.saturating_sub(v_start) >> 1) * ys) >> 10;
        (w.min(self.width.max(1)), h)
    }

    /// True when the VI shows no picture: the active area (H_VIDEO / V_VIDEO)
    /// is empty, so every line is just blanking (black).
    pub fn blanked(&self) -> bool {
        let h_start = (self.h_video >> 16) & 0x3FF;
        let h_end = self.h_video & 0x3FF;
        let v_start = (self.v_video >> 16) & 0x3FF;
        let v_end = self.v_video & 0x3FF;
        h_end <= h_start || v_end <= v_start
    }

    /// The part of RDRAM `framebuffer_rgb` reads (address, length), if any.
    pub fn framebuffer_range(&self) -> Option<(u32, usize)> {
        let ty = self.ctrl & 3;
        if ty < 2 || self.width == 0 || self.blanked() {
            return None;
        }
        let (w, h) = self.output_size();
        let (w, h) = if w == 0 || h == 0 { (self.width, self.width * 3 / 4) } else { (w, h) };
        let (w, h) = (w.min(1024), h.min(1024));
        let bpp = if ty == 2 { 2 } else { 4 };
        Some((self.origin & 0xFF_FFFF, (h.saturating_sub(1) * self.width + w) as usize * bpp + 4))
    }

    /// Turn the visible part of the framebuffer into plain RGB pixels (3 bytes
    /// each), one per framebuffer pixel (like an emulator screenshot). Simple
    /// version: no anti-aliasing or filtering.
    pub fn framebuffer_rgb(&self, rdram: &[u8]) -> (u32, u32, Vec<u8>) {
        let ty = self.ctrl & 3;
        let (mut w, mut h) = self.output_size();
        if ty < 2 || self.width == 0 {
            return (320, 240, vec![0; 320 * 240 * 3]);
        }
        if self.blanked() {
            // The VI only sends pixels between H_VIDEO's start and end (and
            // V_VIDEO's). With start == end (games do this with osViBlack while
            // they set things up), nothing is shown at all: the TV is black, no
            // matter what is in memory at VI_ORIGIN.
            let w = self.width.min(1024);
            let h = if h == 0 { w * 3 / 4 } else { h.min(1024) };
            return (w, h, vec![0; (w * h * 3) as usize]);
        }
        if w == 0 || h == 0 {
            // A scale of 0: show the framebuffer 1:1 (4:3) rather than nothing.
            w = self.width;
            h = self.width * 3 / 4;
        }
        let w = w.min(1024);
        let h = h.min(1024);
        let mut out = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let idx = y * self.width + x;
                let (r, g, b) = if ty == 2 {
                    let a = (self.origin + idx * 2) as usize & 0xFF_FFFE;
                    let p = if a + 1 < rdram.len() { u16::from_be_bytes([rdram[a], rdram[a + 1]]) } else { 0 };
                    // 5 bits -> 8 bits by repeating the top bits (31 -> 255, 0 -> 0).
                    let c5 = |v: u16| {
                        let v = (v & 31) as u8;
                        (v << 3) | (v >> 2)
                    };
                    (c5(p >> 11), c5(p >> 6), c5(p >> 1))
                } else {
                    let a = (self.origin + idx * 4) as usize & 0xFF_FFFC;
                    if a + 3 < rdram.len() { (rdram[a], rdram[a + 1], rdram[a + 2]) } else { (0, 0, 0) }
                };
                out.extend_from_slice(&[r, g, b]);
            }
        }
        (w, h, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 320x240 16-bit picture, set up the way libultra's NTSC mode does it.
    fn vi_showing_red(rdram: &mut [u8]) -> Vi {
        let mut vi = Vi::default();
        vi.write(0x00, 0x311E); // 16-bit colour
        vi.write(0x04, 0x1000); // framebuffer at 0x1000
        vi.write(0x08, 320);
        vi.write(0x24, (108 << 16) | 748);
        vi.write(0x28, (37 << 16) | 511);
        vi.write(0x30, 0x200);
        vi.write(0x34, 0x400);
        for i in 0..320 * 240 {
            rdram[0x1000 + i * 2] = 0xF8; // red, 5 bits all on
            rdram[0x1001 + i * 2] = 0x01;
        }
        vi
    }

    #[test]
    fn shows_the_framebuffer() {
        let mut ram = vec![0u8; 0x40000];
        let vi = vi_showing_red(&mut ram);
        assert!(!vi.blanked());
        let (w, h, rgb) = vi.framebuffer_rgb(&ram);
        assert_eq!((w, h), (320, 237));
        assert_eq!(&rgb[..3], &[255, 0, 0]);
    }

    #[test]
    fn empty_active_area_is_black() {
        // GoldenEye's first frames: colour on and VI_ORIGIN pointing at
        // leftover memory, but H_VIDEO = 0 (start == end), so the TV is black.
        let mut ram = vec![0u8; 0x40000];
        let mut vi = vi_showing_red(&mut ram);
        vi.write(0x24, 0);
        assert!(vi.blanked());
        let (w, h, rgb) = vi.framebuffer_rgb(&ram);
        assert_eq!((w, h), (320, 237));
        assert!(rgb.iter().all(|&b| b == 0));
        // Same when only the vertical range is empty.
        let mut vi = vi_showing_red(&mut ram);
        vi.write(0x28, (37 << 16) | 37);
        assert!(vi.blanked());
        assert!(vi.framebuffer_rgb(&ram).2.iter().all(|&b| b == 0));
    }
}

crate::snap!(Vi { ctrl, origin, width, v_intr, v_current, burst, v_total, h_total, h_total_leap, h_video, v_video, v_burst,
    x_scale, y_scale, test_addr, staged_data, line_countdown, frames, line });
