//! The VI's "video filter": what the Video Interface does to the picture on its
//! way to the TV, using the coverage the RDP stored with each pixel.
//!
//! The RDP only blends a little at the edges of shapes; the rest of the
//! anti-aliasing happens here. For each pixel the VI knows its coverage (0-7,
//! 7 = fully covered). Then:
//!
//! - Anti-aliasing (AA): an edge pixel (coverage below 7) is mixed with a guess
//!   of the color behind it. The guess comes from 6 nearby pixels that ARE fully
//!   covered: it takes the second-biggest and second-smallest of their values
//!   (ignoring the most extreme ones makes it robust), per color channel.
//! - Divot filter: AA can leave single-pixel "divots" where three edges meet.
//!   If any of a pixel and its left/right neighbors is an edge pixel, the pixel
//!   becomes the median of the three.
//! - Dither filter: 16-bit pictures are dithered by the RDP (see blender.rs).
//!   For fully covered pixels the VI undoes that: it compares the pixel with its
//!   8 neighbors and nudges it up or down by one 8-bit step for each neighbor
//!   that's brighter or darker, getting back some of the lost bits.
//! - Gamma: optional square-root brightness curve.
//!
//! This works at the framebuffer's own resolution (one output pixel for each
//! picture pixel); scaling to the TV's size is left to whoever shows it.
//! vi.rs belongs to the CPU/VI code; it can call `filtered_frame` to get the
//! filtered picture.
//!
//! Approximate: the gamma curve (and its dither) is a plain square root here,
//! and the AA "background" uses the clean second-biggest/second-smallest rule.

/// The VI registers the filter needs.
#[derive(Clone, Copy, Debug, Default)]
pub struct ViFilterRegs {
    pub ctrl: u32,
    pub origin: u32,
    /// Framebuffer width in pixels (the line stride).
    pub width: u32,
    pub h_video: u32,
    pub v_video: u32,
    pub x_scale: u32,
    pub y_scale: u32,
}

impl ViFilterRegs {
    pub fn from_vi(vi: &crate::vi::Vi) -> ViFilterRegs {
        ViFilterRegs {
            ctrl: vi.ctrl,
            origin: vi.origin,
            width: vi.width,
            h_video: vi.h_video,
            v_video: vi.v_video,
            x_scale: vi.x_scale,
            y_scale: vi.y_scale,
        }
    }

    /// How many framebuffer pixels are visible: (width, height).
    pub fn visible_size(&self) -> (usize, usize) {
        let h = ((self.h_video & 0x3FF).saturating_sub((self.h_video >> 16) & 0x3FF)) as usize;
        let v = ((self.v_video & 0x3FF).saturating_sub((self.v_video >> 16) & 0x3FF)) as usize >> 1;
        let w = (h * (self.x_scale & 0xFFF) as usize) >> 10;
        let hh = (v * (self.y_scale & 0xFFF) as usize) >> 10;
        let w = if w == 0 { self.width as usize } else { w };
        let hh = if hh == 0 { w * 3 / 4 } else { hh };
        (w.min(self.width.max(1) as usize).min(1024), hh.min(1024))
    }
}

/// One pixel as the VI reads it: 8-bit color and 3-bit coverage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViPixel {
    pub rgb: [i32; 3],
    pub cvg: u32,
}

/// Read framebuffer pixel (x, y). 16-bit pixels give 5-bit colors (shifted to 8 bits).
fn fetch(r: &ViFilterRegs, rdram: &[u8], hidden: &[u8], x: i64, y: i64) -> Option<ViPixel> {
    if x < 0 || y < 0 || x >= r.width as i64 {
        return None;
    }
    let idx = y as usize * r.width as usize + x as usize;
    if r.ctrl & 3 == 3 {
        let a = (r.origin as usize + idx * 4) & 0xFF_FFFC;
        let p = rdram.get(a..a + 4)?;
        Some(ViPixel { rgb: [p[0] as i32, p[1] as i32, p[2] as i32], cvg: (p[3] as u32 >> 5) & 7 })
    } else {
        let a = (r.origin as usize + idx * 2) & 0xFF_FFFE;
        let p = rdram.get(a..a + 2)?;
        let v = u16::from_be_bytes([p[0], p[1]]) as u32;
        let h = *hidden.get(a >> 1).unwrap_or(&3) as u32 & 3;
        Some(ViPixel {
            rgb: [((v >> 11) & 31) as i32 * 8, ((v >> 6) & 31) as i32 * 8, ((v >> 1) & 31) as i32 * 8],
            cvg: ((v & 1) << 2) | h,
        })
    }
}

/// The second-biggest and second-smallest of some numbers (or the only one).
pub fn penultimate(v: &[i32]) -> (i32, i32) {
    let mut s = v.to_vec();
    s.sort_unstable();
    match s.len() {
        0 => (0, 0),
        1 => (s[0], s[0]),
        n => (s[n - 2], s[1]),
    }
}

/// Anti-alias one edge pixel: mix it with the background guessed from its
/// fully covered neighbors, by how much of the pixel is NOT covered.
pub fn aa_pixel(center: ViPixel, neighbors: &[ViPixel]) -> [i32; 3] {
    let coeff = 7 - center.cvg as i32;
    let mut out = center.rgb;
    for ch in 0..3 {
        let mut vals = vec![center.rgb[ch]];
        vals.extend(neighbors.iter().filter(|n| n.cvg == 7).map(|n| n.rgb[ch]));
        let (pmax, pmin) = penultimate(&vals);
        let c = center.rgb[ch];
        out[ch] = (c + (((pmax + pmin - 2 * c) * coeff + 4) >> 3)).clamp(0, 255);
    }
    out
}

/// The dither filter for a fully covered 16-bit pixel: one 8-bit step up for
/// every brighter neighbor (in 5-bit terms), one down for every darker one.
pub fn restore_pixel(center: ViPixel, neighbors: &[ViPixel]) -> [i32; 3] {
    let mut out = center.rgb;
    for ch in 0..3 {
        let c5 = center.rgb[ch] >> 3;
        let mut v = center.rgb[ch];
        for n in neighbors {
            let n5 = n.rgb[ch] >> 3;
            v += (n5 > c5) as i32 - (n5 < c5) as i32;
        }
        out[ch] = v.clamp(0, 255);
    }
    out
}

/// The median of three numbers.
pub fn median3(a: i32, b: i32, c: i32) -> i32 {
    a.max(b).min(a.min(b).max(c))
}

/// The picture as the VI would send it: plain RGB, 3 bytes per pixel, at the
/// framebuffer's resolution. `hidden` is the RDP's hidden-bit memory (coverage
/// for 16-bit pictures); pass an empty slice if there isn't one.
pub fn filtered_frame(r: &ViFilterRegs, rdram: &[u8], hidden: &[u8]) -> (usize, usize, Vec<u8>) {
    let ty = r.ctrl & 3;
    if ty < 2 || r.width == 0 {
        return (320, 240, vec![0; 320 * 240 * 3]);
    }
    let (w, h) = r.visible_size();
    let aa = (r.ctrl >> 8) & 3 < 2;
    let divot = r.ctrl & (1 << 4) != 0;
    let dither_filter = r.ctrl & (1 << 16) != 0 && ty == 2;
    let gamma = r.ctrl & (1 << 3) != 0;
    let get = |x: i64, y: i64| fetch(r, rdram, hidden, x, y);

    // Pass 1: anti-aliasing / dither filter, keeping each pixel's coverage.
    let mut pass1: Vec<ViPixel> = Vec::with_capacity(w * h);
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let c = get(x, y).unwrap_or_default();
            let rgb = if aa && c.cvg != 7 {
                let n: Vec<ViPixel> = [(-1, -1), (1, -1), (-2, 0), (2, 0), (-1, 1), (1, 1)]
                    .iter()
                    .filter_map(|&(dx, dy)| if y + dy < h as i64 { get(x + dx, y + dy) } else { None })
                    .collect();
                aa_pixel(c, &n)
            } else if dither_filter && c.cvg == 7 {
                let n: Vec<ViPixel> = [(-1, -1), (0, -1), (1, -1), (-1, 0), (1, 0), (-1, 1), (0, 1), (1, 1)]
                    .iter()
                    .filter_map(|&(dx, dy)| if y + dy < h as i64 { get(x + dx, y + dy) } else { None })
                    .collect();
                restore_pixel(c, &n)
            } else {
                c.rgb
            };
            pass1.push(ViPixel { rgb, cvg: c.cvg });
        }
    }

    // Pass 2: divot filter, then gamma.
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let c = pass1[y * w + x];
            let mut rgb = c.rgb;
            if divot && x > 0 && x + 1 < w {
                let l = pass1[y * w + x - 1];
                let rr = pass1[y * w + x + 1];
                if (l.cvg & c.cvg & rr.cvg) != 7 {
                    for ch in 0..3 {
                        rgb[ch] = median3(l.rgb[ch], c.rgb[ch], rr.rgb[ch]);
                    }
                }
            }
            for v in rgb.iter_mut() {
                if gamma {
                    *v = ((*v as f64 * 255.0).sqrt()).round() as i32;
                }
                out.push((*v).clamp(0, 255) as u8);
            }
        }
    }
    (w, h, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(v: i32, cvg: u32) -> ViPixel {
        ViPixel { rgb: [v, v, v], cvg }
    }

    #[test]
    fn median_and_penultimate() {
        assert_eq!(median3(1, 9, 5), 5);
        assert_eq!(median3(9, 1, 5), 5);
        assert_eq!(median3(5, 5, 1), 5);
        assert_eq!(penultimate(&[3, 9, 1, 7]), (7, 3));
        assert_eq!(penultimate(&[4]), (4, 4));
    }

    #[test]
    fn aa_mixes_edge_with_background() {
        // A half-covered white edge pixel on black: it moves toward black.
        let center = px(248, 3);
        let n = [px(0, 7), px(0, 7), px(0, 7), px(0, 7), px(248, 7), px(248, 7)];
        let out = aa_pixel(center, &n);
        // Background = (second max 0... values sorted [0,0,0,0,248,248,248]): pmax 248, pmin 0.
        // 248 + ((248 + 0 - 496) * 4 + 4) >> 3 = 248 - 124 = 124.
        assert_eq!(out, [124, 124, 124]);
        // A fully covered pixel's AA formula would not change it.
        assert_eq!(aa_pixel(px(100, 7), &n), [100, 100, 100]);
    }

    #[test]
    fn restore_nudges_toward_neighbors() {
        let center = px(80, 7); // 5-bit 10
        let n = [px(88, 7), px(88, 7), px(88, 7), px(80, 7), px(80, 7), px(72, 7), px(80, 7), px(88, 7)];
        // 4 brighter, 1 darker: +3.
        assert_eq!(restore_pixel(center, &n), [83, 83, 83]);
    }
}
