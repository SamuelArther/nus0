//! The texture unit: TMEM, the three load commands, and turning a texture
//! coordinate into a filtered texel.
//!
//! Sources:
//! - N64 Programming Manual 13.4 (tile attributes: shift table, mask, mirror,
//!   clamp, SL/TL), 13.8 (TMEM layout figures 13-11..13-17: 4/8/16-bit texels
//!   in 64-bit words, odd rows with their 32-bit halves swapped, 32-bit RGBA
//!   split into R,G in the low half and B,A in the high half, YUV with U,V low
//!   and Y high, TLUT entries repeated in all four banks of the high half) and
//!   table 13-9 (how each texel format becomes 8-bit RGBA).
//! - n64brew "Reality Display Processor/Commands": Load Block's dxt line
//!   counter (a 1.11 counter added once per 64-bit word; odd lines are word
//!   swapped), the 2048-texel limit, loads wrapping around TMEM, Load TLUT
//!   writing every entry four times.
//! - Manual 12.5 / 13.7 and n64brew Pipeline: the filter blends the three
//!   nearest texels of the 2x2 (not a true bilinear), "average" mode, and the
//!   YUV conversion step that uses K0..K3.

use super::state::{Image, Tile};

pub const TMEM_SIZE: usize = 4096;

/// An RGBA texel as the filter and combiner see it. Channels are 9-bit signed
/// (YUV conversion can go negative or above 255).
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Texel {
    pub r: i32,
    pub g: i32,
    pub b: i32,
    pub a: i32,
}

/// Expand an n-bit value to 8 bits by repeating its bits (table 13-9's
/// "{[15:11],[15:13]}" style rules).
#[inline]
pub fn widen5(v: u32) -> i32 {
    ((v << 3) | (v >> 2)) as i32
}
#[inline]
fn widen4(v: u32) -> i32 {
    (v * 0x11) as i32
}
#[inline]
fn widen3(v: u32) -> i32 {
    ((v << 5) | (v << 2) | (v >> 1)) as i32
}

/// Decode a 16-bit color the way an RGBA16 texel or TLUT entry is decoded.
#[inline]
pub fn rgba16(c: u16, ia: bool) -> Texel {
    let c = c as u32;
    if ia {
        let i = (c >> 8) as i32;
        Texel { r: i, g: i, b: i, a: (c & 0xFF) as i32 }
    } else {
        Texel {
            r: widen5(c >> 11),
            g: widen5((c >> 6) & 31),
            b: widen5((c >> 1) & 31),
            a: if c & 1 != 0 { 255 } else { 0 },
        }
    }
}

/// What the loader knows about the texture image (Set Texture Image).
pub struct Loader<'a> {
    pub tmem: &'a mut [u8; TMEM_SIZE],
    pub img: Image,
    pub ram: &'a [u8],
}

impl Loader<'_> {
    #[inline]
    fn ram_byte(&self, addr: u32) -> u8 {
        // RDRAM addresses are 24 bits (n64brew: Set Texture Image dramAddress[23:0]).
        *self.ram.get((addr & 0xFF_FFFF) as usize).unwrap_or(&0)
    }

    /// Store one 16-bit unit of a split format (32-bit RGBA / YUV) into a half.
    #[inline]
    fn put(&mut self, addr: u32, v: u8) {
        self.tmem[(addr & 0xFFF) as usize] = v;
    }

    /// Load Tile (0x34): the rectangle sl..=sh, tl..=th of the texture image
    /// goes to the tile's TMEM address, one TMEM row (line words) per texel row.
    pub fn load_tile(&mut self, tile: &Tile, sl: u32, tl: u32, sh: u32, th: u32) {
        let (s0, t0, s1, t1) = (sl >> 2, tl >> 2, sh >> 2, th >> 2);
        if s1 < s0 || t1 < t0 {
            return;
        }
        let isize = self.img.size as u32;
        let width = self.img.width;
        let base = tile.tmem as u32 * 8;
        let line = tile.line as u32 * 8;
        let texels = s1 - s0 + 1;
        for (row, t) in (t0..=t1).enumerate() {
            let row = row as u32;
            let swap = if row & 1 != 0 { 4 } else { 0 };
            let dst = base + row * line;
            match (tile.format, isize) {
                // 32-bit RGBA: red/green to the low half, blue/alpha to the high half,
                // each as a 16-bit unit at the texel's 16-bit position (figure 13-15).
                (_, 3) => {
                    let src = self.img.addr + (t * width + s0) * 4;
                    for i in 0..texels {
                        let a = dst + i * 2;
                        let lo = ((a & 0x7FF) ^ swap) & 0x7FF;
                        let hi = lo | 0x800;
                        let b = |k: u32| self.ram_byte(src + i * 4 + k);
                        let (r, g, bl, al) = (b(0), b(1), b(2), b(3));
                        self.put(lo, r);
                        self.put(lo + 1, g);
                        self.put(hi, bl);
                        self.put(hi + 1, al);
                    }
                }
                // YUV (16-bit, format 1): UYVY pairs. U,V of each pair go to the low half
                // as one 16-bit unit, the two Ys to the high half as bytes (figure 13-14).
                (1, 2) => {
                    let src = self.img.addr + (t * width + s0) * 2;
                    for i in 0..texels {
                        let y = self.ram_byte(src + i * 2 + 1);
                        let c = self.ram_byte(src + i * 2);
                        let ya = (((dst + i) & 0x7FF) ^ swap) | 0x800;
                        self.put(ya, y);
                        let ca = ((dst + (i & !1)) & 0x7FF) ^ swap;
                        self.put(ca + (i & 1), c);
                    }
                }
                _ => {
                    let bits = 4u32 << isize;
                    let src = self.img.addr + ((t * width + s0) * bits) / 8;
                    let bytes = (texels * bits).div_ceil(8);
                    for i in 0..bytes {
                        let v = self.ram_byte(src + i);
                        self.put((dst + i) ^ swap, v);
                    }
                }
            }
        }
    }

    /// Load Block (0x33): `count` texels in one run from (sl, tl), written as
    /// consecutive 64-bit words. A 1.11 counter gains `dxt` per word; while its
    /// integer bit is odd the word belongs to an odd line and is stored with its
    /// two 32-bit halves swapped (n64brew, Load Block).
    pub fn load_block(&mut self, tile: &Tile, sl: u32, tl: u32, sh: u32, dxt: u32) {
        if sh < sl {
            return;
        }
        let count = sh - sl + 1;
        // More than 2048 texels: nothing is loaded (n64brew, Load Block).
        if count > 2048 {
            return;
        }
        let isize = self.img.size as u32;
        let base = tile.tmem as u32 * 8;
        let start_texel = tl * self.img.width + sl;
        if isize == 3 {
            // 32-bit: the counter still counts 64-bit words of the image (2
            // texels), as dxt is 2048 / (line bytes / 8) for every size (manual,
            // Load Block); in TMEM each half gets 2 bytes a texel. (Wave Race
            // 64's title sign, 84-texel RGBA32 lines with dxt 49, shows it.)
            let src = self.img.addr + start_texel * 4;
            for i in 0..count {
                let word = i / 2;
                let swap = if ((word * dxt) >> 11) & 1 != 0 { 4 } else { 0 };
                let lo = ((base + i * 2) & 0x7FF) ^ swap;
                let b = |k: u32| self.ram_byte(src + i * 4 + k);
                let (r, g, bl, al) = (b(0), b(1), b(2), b(3));
                self.put(lo, r);
                self.put(lo + 1, g);
                self.put(lo | 0x800, bl);
                self.put((lo | 0x800) + 1, al);
            }
            return;
        }
        let bits = 4u32 << isize;
        let src = self.img.addr + (start_texel * bits) / 8;
        let bytes = (count * bits).div_ceil(8);
        let words = bytes.div_ceil(8);
        if tile.format == 1 && isize == 2 {
            // YUV split like Load Tile does it.
            for i in 0..count {
                let word = (i * 2) / 8;
                let swap = if ((word * dxt) >> 11) & 1 != 0 { 4 } else { 0 };
                let y = self.ram_byte(src + i * 2 + 1);
                let c = self.ram_byte(src + i * 2);
                self.put((((base + i) & 0x7FF) ^ swap) | 0x800, y);
                self.put((((base + (i & !1)) & 0x7FF) ^ swap) + (i & 1), c);
            }
            return;
        }
        for w in 0..words {
            let swap = if ((w * dxt) >> 11) & 1 != 0 { 4 } else { 0 };
            for k in 0..8 {
                let v = self.ram_byte(src + w * 8 + k);
                self.put((base + w * 8 + k) ^ swap, v);
            }
        }
    }

    /// Load TLUT (0x30): entries sl..=sh of row tl (16-bit each); every entry is
    /// written four times side by side, one 64-bit word per entry.
    /// Load TLUT (0x30): each 16-bit entry is written to TMEM four times (one
    /// 64-bit word; n64brew Load TLUT). The documented use is a 16-bit image and
    /// a 4-bit tile. Other sizes were fitted to Lemmy's LoadTLUT hardware
    /// screenshots (tests/roms/N64/RDP/LoadTLUT, read back texel by texel):
    /// - TMEM words advance per entry by 1, 2, 4 for a 4/8/16-bit tile; a 32-bit
    ///   tile advances 4 like 16-bit but writes only 2 copies, into the first
    ///   32 bits of the word, and the same 2 copies into the high TMEM half.
    /// - an 8-bit or 32-bit image uses only the first entry of each 64-bit
    ///   RDRAM word; per RDRAM word TMEM advances twice (8-bit) or half (32-bit)
    ///   one entry's step (b8_b4: words 0,2,4..; b32_b4: half a word, so every
    ///   other entry is overwritten and entries 4, 12, 20.. are left).
    /// (4-bit images weren't tested; they're treated like 8-bit.)
    pub fn load_tlut(&mut self, tile: &Tile, sl: u32, tl: u32, sh: u32, _th: u32) {
        let (s0, t0, s1) = (sl >> 2, tl >> 2, sh >> 2);
        if s1 < s0 {
            return;
        }
        // TMEM advance per entry, in half words (units of 4 bytes)
        let k2: u32 = match tile.size {
            0 => 2,
            1 => 4,
            _ => 8,
        };
        let bits = 4u32 << self.img.size;
        let base_w = tile.tmem as u32;
        let row = self.img.addr + (t0 * self.img.width * bits) / 8;
        let write = |me: &mut Self, half_words: u32, e: [u8; 2]| {
            let w = base_w + half_words / 2;
            if tile.size == 3 {
                // 32-bit tile: two copies into the first 32 bits, low and high TMEM
                for hi_half in [0u32, 2048] {
                    let a = (w * 8 + hi_half) & 0xFFF;
                    for j in 0..2 {
                        me.put(a + j * 2, e[0]);
                        me.put(a + j * 2 + 1, e[1]);
                    }
                }
            } else {
                let a = (w * 8) & 0xFFF;
                for j in 0..4 {
                    me.put(a + j * 2, e[0]);
                    me.put(a + j * 2 + 1, e[1]);
                }
            }
        };
        if self.img.size == 2 {
            for (k, s) in (s0..=s1).enumerate() {
                let src = row + s * 2;
                let e = [self.ram_byte(src), self.ram_byte(src + 1)];
                write(self, k as u32 * k2, e);
            }
        } else {
            let first = row + (s0 * bits) / 8;
            let bytes = ((s1 - s0 + 1) * bits + 7) / 8;
            let words = (bytes + 7) / 8;
            for j in 0..words {
                let src = (first & !7) + j * 8;
                let e = [self.ram_byte(src), self.ram_byte(src + 1)];
                let adv = if self.img.size == 3 { k2 / 2 } else { 2 * k2 };
                write(self, j * adv, e);
            }
        }
    }
}

/// A texture coordinate on one axis after the tile's shift/clamp/mirror/mask:
/// the two texel indices to filter between and the fraction (0..31).
#[derive(Clone, Copy, Debug, Default)]
pub struct Axis {
    pub i0: i32,
    pub i1: i32,
    pub frac: i32,
}

/// Shift (manual table 13-3: 1..10 shift right, 11..15 shift left by 16-shift).
#[inline]
pub fn shift_coord(c: i32, shift: u8) -> i32 {
    match shift {
        0 => c,
        1..=10 => c >> shift,
        _ => c << (16 - shift),
    }
}

/// One axis: `c` is the s10.5 coordinate (already shifted). `lo`/`hi` are the
/// tile's SL/SH (10.2). `clamp_ok` is false in copy mode (no clamping there,
/// n64brew Pipeline: Copy).
pub fn axis(c: i32, lo: u16, hi: u16, clamp: bool, mirror: bool, mask: u8, clamp_ok: bool) -> Axis {
    // Tile space: subtract SL (10.2 -> 10.5 is << 3). Manual 13.3.
    let rel = c - ((lo as i32) << 3);
    let mut i0 = rel >> 5;
    let mut frac = rel & 31;
    let mut i1 = i0 + 1;
    // Clamp when asked, or always when there's no mask (manual 13.4.7/13.4.11).
    // The high clamp is checked first, as a signed compare. Fitted to Lemmy's
    // TexturesMaskCMShiftT*_3/_4 hardware screenshots: a flipped tile (TH < TL)
    // gives max < 0; there t >= TH shows texel row max (unloaded TMEM, black;
    // with mask 1, row max & 1), and only t < TH clamps to row 0.
    if clamp_ok && (clamp || mask == 0) {
        let max = ((hi as i32) - (lo as i32)) >> 2;
        if i0 >= max {
            i0 = max;
            i1 = i0;
            frac = 0;
        } else if rel < 0 {
            i0 = 0;
            i1 = 0;
            frac = 0;
        } else if i1 > max {
            i1 = max;
        }
    }
    if mask != 0 {
        let m = mask.min(10) as u32;
        let wrap = |v: i32| -> i32 {
            let mut v = v;
            // Mirror: when the bit just above the mask is set, the coordinate runs
            // backwards (manual 13.4.6).
            if mirror && (v >> m) & 1 != 0 {
                v = !v;
            }
            v & ((1 << m) - 1)
        };
        i0 = wrap(i0);
        i1 = wrap(i1);
    }
    Axis { i0, i1, frac }
}

/// TMEM access for sampling.
pub struct Sampler<'a> {
    pub tmem: &'a [u8; TMEM_SIZE],
    pub tlut: bool,
    pub tlut_ia: bool,
}

impl Sampler<'_> {
    #[inline]
    fn byte(&self, a: u32) -> u32 {
        self.tmem[(a & 0xFFF) as usize] as u32
    }
    #[inline]
    fn half(&self, a: u32) -> u32 {
        (self.byte(a) << 8) | self.byte(a + 1)
    }

    /// Palette lookup in the high half (manual 13.8.1): entry `index`, read from
    /// the bank the texel came from.
    #[inline]
    fn palette(&self, index: u32, bank: u32) -> Texel {
        let a = 0x800 + ((index & 0xFF) << 3) + ((bank & 3) << 1);
        rgba16(self.half(a) as u16, self.tlut_ia)
    }

    /// Raw palette entry.
    #[inline]
    fn palette_raw(&self, index: u32, bank: u32) -> u16 {
        self.half(0x800 + ((index & 0xFF) << 3) + ((bank & 3) << 1)) as u16
    }

    /// COPY mode, 16-bit color image: the texel's bits as they are (or the
    /// palette entry's, with a TLUT). Copy mode moves data, it doesn't convert it
    /// (manual 14.1: copy mode bypasses the pipeline).
    pub fn raw16(&self, tile: &Tile, s: i32, t: i32) -> u16 {
        let s = s as u32;
        let t = t as u32;
        let row = tile.tmem as u32 * 8 + t.wrapping_mul(tile.line as u32 * 8);
        let swap = if t & 1 != 0 { 4 } else { 0 };
        match tile.size {
            0 => {
                let a = row.wrapping_add(s >> 1) ^ swap;
                let b = self.byte(a);
                let v = if s & 1 == 0 { b >> 4 } else { b & 0xF };
                if self.tlut {
                    self.palette_raw(((tile.palette as u32) << 4) | v, (a >> 1) & 3)
                } else {
                    (v * 0x1111) as u16
                }
            }
            1 => {
                let a = row.wrapping_add(s) ^ swap;
                let v = self.byte(a);
                if self.tlut {
                    self.palette_raw(v, (a >> 1) & 3)
                } else {
                    (v * 0x101) as u16
                }
            }
            _ => {
                let a = (row.wrapping_add(s * 2) & 0xFFF) ^ swap;
                let v = self.half(a);
                if self.tlut {
                    self.palette_raw(v >> 8, (a >> 1) & 3)
                } else {
                    v as u16
                }
            }
        }
    }

    /// COPY mode, 8-bit color image: one byte of texel data.
    pub fn raw8(&self, tile: &Tile, s: i32, t: i32) -> u8 {
        let s = s as u32;
        let t = t as u32;
        let row = tile.tmem as u32 * 8 + t.wrapping_mul(tile.line as u32 * 8);
        let swap = if t & 1 != 0 { 4 } else { 0 };
        match tile.size {
            0 => {
                let b = self.byte(row.wrapping_add(s >> 1) ^ swap);
                let v = if s & 1 == 0 { b >> 4 } else { b & 0xF };
                (v * 0x11) as u8
            }
            1 => self.byte(row.wrapping_add(s) ^ swap) as u8,
            _ => (self.half((row.wrapping_add(s * 2) & 0xFFF) ^ swap) >> 8) as u8,
        }
    }

    /// The texel at (s, t) of a tile (indices already wrapped to the tile).
    pub fn fetch(&self, tile: &Tile, s: i32, t: i32) -> Texel {
        let s = s as u32;
        let t = t as u32;
        let row = tile.tmem as u32 * 8 + t.wrapping_mul(tile.line as u32 * 8);
        let swap = if t & 1 != 0 { 4 } else { 0 };
        match tile.size {
            0 => {
                let a = (row.wrapping_add(s >> 1)) ^ swap;
                let b = self.byte(a);
                let v = if s & 1 == 0 { b >> 4 } else { b & 0xF };
                if self.tlut {
                    return self.palette(((tile.palette as u32) << 4) | v, (a >> 1) & 3);
                }
                match tile.format {
                    3 => {
                        let i = widen3(v >> 1);
                        Texel { r: i, g: i, b: i, a: if v & 1 != 0 { 255 } else { 0 } }
                    }
                    _ => {
                        let i = widen4(v);
                        Texel { r: i, g: i, b: i, a: i }
                    }
                }
            }
            1 => {
                let a = row.wrapping_add(s) ^ swap;
                let v = self.byte(a);
                if self.tlut {
                    return self.palette(v, (a >> 1) & 3);
                }
                match tile.format {
                    3 => {
                        let i = widen4(v >> 4);
                        Texel { r: i, g: i, b: i, a: widen4(v & 0xF) }
                    }
                    _ => {
                        let i = v as i32;
                        Texel { r: i, g: i, b: i, a: i }
                    }
                }
            }
            2 => {
                if tile.format == 1 && !self.tlut {
                    // YUV: Y bytes in the high half, the pair's U,V in the low half.
                    let ya = ((row.wrapping_add(s) & 0x7FF) ^ swap) | 0x800;
                    let ca = (row.wrapping_add(s & !1) & 0x7FF) ^ swap;
                    let y = self.byte(ya) as i32;
                    let u = self.byte(ca) as i32;
                    let v = self.byte(ca + 1) as i32;
                    // Carried as (r, g, b, a) = (U, V, Y, Y); see `yuv_to_rgb`.
                    return Texel { r: u, g: v, b: y, a: y };
                }
                let a = (row.wrapping_add(s * 2) & 0xFFF) ^ swap;
                let v = self.half(a);
                if self.tlut {
                    return self.palette(v >> 8, (a >> 1) & 3);
                }
                rgba16(v as u16, tile.format == 3)
            }
            _ => {
                let lo = (row.wrapping_add(s * 2) & 0x7FF) ^ swap;
                let hi = lo | 0x800;
                if self.tlut {
                    return self.palette(self.byte(lo), (lo >> 1) & 3);
                }
                Texel { r: self.byte(lo) as i32, g: self.byte(lo + 1) as i32, b: self.byte(hi) as i32, a: self.byte(hi + 1) as i32 }
            }
        }
    }
}

/// The texture filter (manual 12.5.1): point sampling, or the three nearest
/// texels of the 2x2 blended by the fractions (the RDP's cheap "bilinear"), or
/// the plain average of all four at the exact middle (mid_texel).
pub fn filter(t00: Texel, t10: Texel, t01: Texel, t11: Texel, fs: i32, ft: i32, mid: bool) -> Texel {
    if mid && fs == 16 && ft == 16 {
        let avg = |a: i32, b: i32, c: i32, d: i32| (a + b + c + d + 2) >> 2;
        return Texel {
            r: avg(t00.r, t10.r, t01.r, t11.r),
            g: avg(t00.g, t10.g, t01.g, t11.g),
            b: avg(t00.b, t10.b, t01.b, t11.b),
            a: avg(t00.a, t10.a, t01.a, t11.a),
        };
    }
    // Upper-left triangle of the square when fs + ft < 1.0, else the lower-right one.
    let (base, ds, dt, fs, ft) = if fs + ft < 32 { (t00, t10, t01, fs, ft) } else { (t11, t01, t10, 32 - fs, 32 - ft) };
    let ch = |b: i32, s: i32, t: i32| b + (((s - b) * fs + (t - b) * ft + 16) >> 5);
    Texel { r: ch(base.r, ds.r, dt.r), g: ch(base.g, ds.g, dt.g), b: ch(base.b, ds.b, dt.b), a: ch(base.a, ds.a, dt.a) }
}

/// First step of YUV -> RGB (n64brew Set Convert): R = Y + K0*V, G = Y + K1*U + K2*V,
/// B = Y + K3*U, A = Y, with U and V centered on 128 and K in 1/128ths.
/// Fitted to PeterLemon's Cycle1TextureRectangle/Triangle 32BPP YUV16B
/// screenshots (K = 175,-43,-89,222): each nonzero K acts as K + 1/2 and each
/// channel's sum is rounded to nearest. That gives UVY 16,146,210 -> 235,235,15,
/// 90,240,81 -> red 235, 72,137,210 -> 222,222,113, 72,137,16 -> 28,28,0, where
/// plain K with any one rounding misses at least one. A zero K adds nothing:
/// Cycle1ShadeTriangle16BPP (convert mode, K all 0, TMEM zero) needs G = Y.
pub fn yuv_to_rgb(t: Texel, k: &[i32; 6]) -> Texel {
    let u = t.r - 128;
    let v = t.g - 128;
    let y = t.b;
    let kh = |i: usize| if k[i] == 0 { 0 } else { 2 * k[i] + 1 };
    let r = y + ((kh(0) * v + 128) >> 8);
    let g = y + ((kh(1) * u + kh(2) * v + 128) >> 8);
    let b = y + ((kh(3) * u + 128) >> 8);
    let m = |c: i32| c & 0x1FF;
    Texel { r: m(r), g: m(g), b: m(b), a: m(y) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(r: i32, g: i32, b: i32, a: i32) -> Texel {
        Texel { r, g, b, a }
    }

    /// Set Convert with every K 0: R = G = B = Y (Cycle1ShadeTriangle16BPP).
    #[test]
    fn yuv_with_zero_k_is_y() {
        assert_eq!(yuv_to_rgb(t(16, 240, 81, 0), &[0; 6]), t(81, 81, 81, 81));
    }

    /// PeterLemon's 32BPP YUV16B screenshots, K = 175, -43, -89, 222.
    #[test]
    fn yuv_matches_hardware_screenshots() {
        let k = [175, -43, -89, 222, 114, 42];
        assert_eq!(yuv_to_rgb(t(16, 146, 210, 0), &k), t(235, 235, 15, 210));
        let x = yuv_to_rgb(t(72, 137, 16, 0), &k);
        assert_eq!((x.r, x.g), (28, 28));
    }

    /// A flipped tile (TH < TL) clamps high first: t >= TH reads row TH - TL,
    /// t < TH row 0 (TexturesMaskCMShiftT*_3).
    #[test]
    fn flipped_tile_clamps_high_first() {
        // TL = 7, TH = 0 (10.2); t = 0.0 and t = -1.0 (10.5)
        let hi = axis(0, 7 << 2, 0, true, false, 0, true);
        assert_eq!(hi.i0, -7);
        let lo = axis(-32, 7 << 2, 0, true, false, 0, true);
        assert_eq!(lo.i0, 0);
    }

    /// Halfway between red 255 and gray 57 in t gives 156 (TextureCoordinates2).
    #[test]
    fn filter_half_step() {
        let red = t(255, 0, 0, 255);
        let gray = t(57, 57, 57, 255);
        let f = filter(red, red, gray, gray, 0, 16, false);
        assert_eq!((f.r, f.g), (156, 29));
    }
}
