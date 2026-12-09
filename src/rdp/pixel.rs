//! What happens to one pixel after the rasterizer has made it: texturing,
//! the color combiner, alpha/coverage handling, the depth test, the blender,
//! dithering and the write to the color and depth images.
//!
//! Sources (see each function for the details):
//! - n64brew "Reality Display Processor/Pipeline" (the order of the stages) and
//!   "Commands" (combiner inputs and their 9-bit sign rules, overflow rule
//!   256..383 -> 255 and 384..511 -> 0, blender inputs, dither matrices).
//! - N64 Programming Manual 15.3-15.5 and 15.7: coverage (4x4 subpixels thinned
//!   to 8 by the 0xA5A5 mask, stored as coverage-1), the alpha/coverage muxes of
//!   figure 15-9, the depth compare equations 15-6..15-9, the 14-bit depth
//!   format and its decode table, DeltaZ as a 4-bit log2, the hidden bits, the
//!   blender's 5-bit alphas, color-on-coverage, the coverage destinations.

use super::painter::{Mem, Painter};
use super::state::{CombineCycle, Tile};
use super::texture::{self, Sampler, Texel};

/// 4x4 dither matrices, indexed [y & 3][x & 3] (n64brew Set Other Modes).
const MAGIC_SQUARE: [[u8; 4]; 4] = [[0, 6, 1, 7], [4, 2, 5, 3], [3, 5, 2, 4], [7, 1, 6, 0]];
const BAYER: [[u8; 4]; 4] = [[0, 4, 1, 5], [4, 0, 5, 1], [3, 7, 2, 6], [7, 3, 6, 2]];

/// Everything the rasterizer knows about one pixel.
#[derive(Clone, Copy, Default)]
pub struct Frag {
    pub x: i32,
    pub y: i32,
    /// shade color, clamped to 0..255
    pub shade: [i32; 4],
    /// texture coordinates (s10.5, perspective already divided)
    pub s: i32,
    pub t: i32,
    /// the next pixel's (x + 1) s, t: the last combiner cycle's TEX1 comes
    /// from there (see shade_pixel)
    pub s_next: i32,
    pub t_next: i32,
    /// level of detail input (s10.5 texels per pixel), when LOD is on
    pub lod: i32,
    /// depth, 18 bits (15.3)
    pub z: u32,
    /// coverage, 0..8 (8 of the 16 subsamples)
    pub cvg: u32,
}

/// What a primitive brings to its pixels.
#[derive(Clone, Copy, Default)]
pub struct PrimInfo {
    pub tile: u8,
    pub level: u8,
    /// 4-bit log2 of DeltaZ (manual equation 15-10)
    pub dz_enc: u32,
    /// DeltaZ itself (integer z units)
    pub dz: u32,
    pub textured: bool,
}

/// The 9-bit sign rule of the combiner's A, B and D inputs: negative only when
/// both top bits are set (n64brew Set Combine Mode).
#[inline]
fn sx_abd(v: i32) -> i32 {
    let v = v & 0x1FF;
    if v & 0x180 == 0x180 { v - 0x200 } else { v }
}
/// The C input: plain 9-bit two's complement.
#[inline]
fn sx_c(v: i32) -> i32 {
    let v = v & 0x1FF;
    if v & 0x100 != 0 { v - 0x200 } else { v }
}

/// The last combiner cycle's output clamp: 256..383 saturate to 255, 384..511
/// (negative) give 0 (n64brew Set Combine Mode hazards).
#[inline]
pub fn cc_clamp(v: i32) -> i32 {
    let v = v & 0x1FF;
    if v & 0x100 != 0 {
        if v & 0x80 != 0 { 0 } else { 255 }
    } else {
        v
    }
}

/// Inputs available to the combiner for one pixel.
#[derive(Clone, Copy)]
pub struct CcIn {
    pub tex0: Texel,
    pub tex1: Texel,
    pub shade: [i32; 4],
    pub noise: i32,
    pub lod_frac: i32,
}

/// 14-bit floating depth -> 18-bit 15.3 (manual 15.5.9, the z_format table:
/// exponent e keeps e leading one bits and the 11-bit mantissa below them).
pub fn z_decode(z14: u32) -> u32 {
    let e = (z14 >> 11) & 7;
    let m = z14 & 0x7FF;
    let (shift, add) = match e {
        0 => (6, 0x00000),
        1 => (5, 0x20000),
        2 => (4, 0x30000),
        3 => (3, 0x38000),
        4 => (2, 0x3C000),
        5 => (1, 0x3E000),
        6 => (0, 0x3F000),
        _ => (0, 0x3F800),
    };
    (m << shift) + add
}

/// 18-bit depth -> 14-bit floating (the inverse of `z_decode`: count the
/// leading ones, up to 7, and keep the 11 bits after the first zero).
pub fn z_encode(z: u32) -> u32 {
    let z = z & 0x3FFFF;
    let mut e = 0;
    while e < 7 && (z >> (17 - e)) & 1 != 0 {
        e += 1;
    }
    let m = match e {
        0..=6 => (z >> (6 - e.min(6))) & 0x7FF,
        _ => z & 0x7FF,
    };
    // exponents 6 and 7 both keep the low 11 bits (shift 0)
    let m = if e == 6 { z & 0x7FF } else { m };
    (e << 11) | m
}

/// Priority encode (the number of the highest set bit), for DeltaZ (eq. 15-10).
#[inline]
pub fn log2_floor(v: u32) -> u32 {
    if v == 0 { 0 } else { 31 - v.leading_zeros() }
}

impl Painter {
    /// A random number from the RDP's noise source (deterministic, kept in save states).
    #[inline]
    pub fn rand(&mut self) -> u32 {
        // xorshift32
        let mut x = self.noise;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.noise = x;
        x
    }

    /// Sample one tile at (s, t) with the current filter settings. `copy` (and a
    /// filter stage set to YUV convert, which then doesn't bilerp: n64brew Set
    /// Other Modes, bi_lerp "either YUV to RGB conversion or bilinear filter")
    /// takes the single texel.
    pub fn sample(&self, tile: &Tile, s: i32, t: i32, copy: bool, point: bool) -> Texel {
        let s = texture::shift_coord(s, tile.shift[0]);
        let t = texture::shift_coord(t, tile.shift[1]);
        let ax = texture::axis(s, tile.sl, tile.sh, tile.clamp[0], tile.mirror[0], tile.mask[0], !copy);
        let ay = texture::axis(t, tile.tl, tile.th, tile.clamp[1], tile.mirror[1], tile.mask[1], !copy);
        let smp = Sampler { tmem: &self.tmem, tlut: self.modes.tlut, tlut_ia: self.modes.tlut_ia };
        if !self.modes.bilinear || copy || point {
            return smp.fetch(tile, ax.i0, ay.i0);
        }
        let t00 = smp.fetch(tile, ax.i0, ay.i0);
        let t10 = smp.fetch(tile, ax.i1, ay.i0);
        let t01 = smp.fetch(tile, ax.i0, ay.i1);
        let t11 = smp.fetch(tile, ax.i1, ay.i1);
        texture::filter(t00, t10, t01, t11, ax.frac, ay.frac, self.modes.mid_texel)
    }

    /// Apply a texture filter stage's YUV conversion if that stage converts.
    #[inline]
    fn filter_stage(&self, t: Texel, stage: usize) -> Texel {
        if self.modes.bi_lerp[stage] { t } else { texture::yuv_to_rgb(t, &self.convert) }
    }

    /// The texture inputs of one pixel: (TEX0, TEX1, LOD fraction).
    pub fn textures(&self, f: &Frag, p: &PrimInfo) -> (Texel, Texel, i32) {
        let mut t0 = p.tile as usize & 7;
        let mut lod_frac = 0;
        let two = self.modes.cycle == 1;
        if self.modes.lod {
            // Level of detail (n64brew Set Primitive Color: tile N is picked when
            // L = 32 * 2^(N - base)); the fraction is how far between levels.
            let lod = f.lod.max(0);
            let mut level = 0i32;
            let max_level = p.level as i32;
            if lod < 32 {
                lod_frac = if self.modes.sharpen || self.modes.detail { (lod << 3) & 0xFF } else { 0 };
                if self.modes.sharpen {
                    lod_frac |= 0x100;
                }
            } else {
                level = 31 - (lod as u32 >> 5).leading_zeros() as i32;
                if level > max_level {
                    level = max_level;
                    lod_frac = 0xFF;
                } else {
                    lod_frac = (((lod >> level) - 32) << 3) & 0xFF;
                }
            }
            if lod < (self.min_level as i32) {
                lod_frac = self.min_level as i32;
            }
            if self.modes.detail {
                level += 1;
            }
            t0 = (t0 + level as usize) & 7;
        }
        let tile0 = self.tiles[t0];
        let tex0 = self.filter_stage(self.sample(&tile0, f.s, f.t, false, !self.modes.bi_lerp[0]), 0);
        let tex1 = if two {
            let tile1 = self.tiles[(t0 + 1) & 7];
            if self.modes.convert_one {
                self.filter_stage(tex0, 1)
            } else {
                self.filter_stage(self.sample(&tile1, f.s, f.t, false, !self.modes.bi_lerp[1]), 1)
            }
        } else {
            tex0
        };
        // 1-cycle mode has no valid LOD fraction (n64brew Set Combine Mode
        // hazards). Fitted to hardware: PeterLemon's Cycle1TextureRectangle*
        // screenshots use alpha = TEX0 alpha * LOD_FRACTION and show each texel's
        // own alpha, so it reads as 255 there.
        if self.modes.cycle == 0 {
            lod_frac = 255;
        }
        (tex0, tex1, lod_frac)
    }

    /// Whether a combiner cycle reads TEX1 (color or alpha) anywhere.
    fn uses_tex1(c: &CombineCycle) -> bool {
        c.rgb.iter().any(|&n| n == 2) || c.rgb[2] == 9 || c.alpha.iter().any(|&n| n == 2)
    }

    /// One combiner cycle: (A - B) * C + D per channel. Results keep 9 bits.
    pub fn combine(&self, c: &CombineCycle, inp: &CcIn, combined: [i32; 4]) -> [i32; 4] {
        let prim = [self.prim[0] as i32, self.prim[1] as i32, self.prim[2] as i32, self.prim[3] as i32];
        let env = [self.env[0] as i32, self.env[1] as i32, self.env[2] as i32, self.env[3] as i32];
        let t0 = [inp.tex0.r, inp.tex0.g, inp.tex0.b, inp.tex0.a];
        let t1 = [inp.tex1.r, inp.tex1.g, inp.tex1.b, inp.tex1.a];
        let sh = inp.shade;
        let mut out = [0i32; 4];
        for ch in 0..3 {
            let common = |n: u8| -> Option<i32> {
                Some(match n {
                    0 => combined[ch],
                    1 => t0[ch],
                    2 => t1[ch],
                    3 => prim[ch],
                    4 => sh[ch],
                    5 => env[ch],
                    _ => return None,
                })
            };
            let a = common(c.rgb[0]).unwrap_or(match c.rgb[0] {
                6 => 256,
                7 => inp.noise,
                _ => 0,
            });
            let b = common(c.rgb[1]).unwrap_or(match c.rgb[1] {
                6 => self.key_center[ch] as i32,
                7 => self.convert[4],
                _ => 0,
            });
            let cc = common(c.rgb[2]).unwrap_or(match c.rgb[2] {
                6 => self.key_scale[ch] as i32,
                7 => combined[3],
                8 => t0[3],
                9 => t1[3],
                10 => prim[3],
                11 => sh[3],
                12 => env[3],
                13 => inp.lod_frac,
                14 => self.prim_lod_frac as i32,
                15 => self.convert[5],
                _ => 0,
            });
            let d = common(c.rgb[3]).unwrap_or(if c.rgb[3] == 6 { 256 } else { 0 });
            out[ch] = Self::cc_math(a, b, cc, d);
        }
        let alpha_abd = |n: u8| -> i32 {
            match n {
                0 => combined[3],
                1 => t0[3],
                2 => t1[3],
                3 => prim[3],
                4 => sh[3],
                5 => env[3],
                6 => 256,
                _ => 0,
            }
        };
        let ac = match c.alpha[2] {
            0 => inp.lod_frac,
            1 => t0[3],
            2 => t1[3],
            3 => prim[3],
            4 => sh[3],
            5 => env[3],
            6 => self.prim_lod_frac as i32,
            _ => 0,
        };
        out[3] = Self::cc_math(alpha_abd(c.alpha[0]), alpha_abd(c.alpha[1]), ac, alpha_abd(c.alpha[3]));
        out
    }

    #[inline]
    fn cc_math(a: i32, b: i32, c: i32, d: i32) -> i32 {
        let v = (sx_abd(a) - sx_abd(b)) * sx_c(c) + (sx_abd(d) << 8) + 0x80;
        (v >> 8) & 0x1FF
    }

    /// The dither value (0..7) for a pixel from a pattern select:
    /// 0 magic square, 1 bayer, 2 noise, 3 none.
    #[inline]
    fn dither_value(&mut self, sel: u8, x: i32, y: i32) -> u32 {
        let y = if self.scissor.field { y >> 1 } else { y };
        let (xi, yi) = ((x & 3) as usize, (y & 3) as usize);
        match sel {
            0 => MAGIC_SQUARE[yi][xi] as u32,
            1 => BAYER[yi][xi] as u32,
            2 => self.rand() & 7,
            // No dither: a threshold nothing passes, so the low bits are just
            // dropped (TextureCoordinates2: 5-bit 7 gray stays 57, not 66).
            _ => 7,
        }
    }

    /// The alpha dither (n64brew: 0 = the RGB pattern, 1 = its inverse, 2 = noise,
    /// 3 = off; with RGB noise the "pattern" is the magic square, with RGB off it's bayer).
    #[inline]
    fn alpha_dither_value(&mut self, x: i32, y: i32) -> u32 {
        let pat = match self.modes.rgb_dither {
            2 => 0,
            3 => 1,
            s => s,
        };
        match self.modes.alpha_dither {
            0 => self.dither_value(pat, x, y),
            1 => 7 - self.dither_value(pat, x, y),
            2 => self.rand() & 7,
            _ => 0,
        }
    }

    // ---------------------------------------------------------------
    // Framebuffer access (the color image may be 8, 16 or 32 bits; the
    // hidden bits sit under every 16-bit unit, manual 15.5.6)
    // ---------------------------------------------------------------

    /// Read the color image at pixel index `i`: (rgb, coverage 0..7 as stored).
    pub fn read_color(&self, mem: &Mem, i: u32) -> ([i32; 3], u32) {
        let img = self.color_img;
        match img.size {
            3 => {
                let a = ((img.addr + i * 4) & 0xFF_FFFC) as usize;
                if a + 3 < mem.ram.len() {
                    let r = &mem.ram[a..a + 4];
                    ([r[0] as i32, r[1] as i32, r[2] as i32], (r[3] >> 5) as u32)
                } else {
                    ([0; 3], 7)
                }
            }
            2 => {
                let a = ((img.addr + i * 2) & 0xFF_FFFE) as usize;
                if a + 1 < mem.ram.len() {
                    let p = u16::from_be_bytes([mem.ram[a], mem.ram[a + 1]]) as u32;
                    let h = mem.hidden_bits(a);
                    (
                        // 5-bit memory color reaches the blender as v << 3, no
                        // low-bit fill (fitted: SetPrimColor16BPP's yellow 28
                        // under alpha-0 texels stays 28 through the dither, which
                        // a replicated 231 would round up to 29).
                        [((p >> 11) << 3) as i32, (((p >> 6) & 31) << 3) as i32, (((p >> 1) & 31) << 3) as i32],
                        ((p & 1) << 2) | h,
                    )
                } else {
                    ([0; 3], 7)
                }
            }
            1 => {
                let a = ((img.addr + i) & 0xFF_FFFF) as usize;
                let v = *mem.ram.get(a).unwrap_or(&0) as i32;
                ([v, v, v], 7)
            }
            _ => ([0; 3], 7),
        }
    }

    /// Write the color image at pixel index `i`, with its stored coverage.
    pub fn write_color(&self, mem: &mut Mem, i: u32, c: [i32; 3], cvg: u32) {
        let img = self.color_img;
        match img.size {
            3 => {
                let a = ((img.addr + i * 4) & 0xFF_FFFC) as usize;
                if a + 3 < mem.ram.len() {
                    mem.ram[a] = c[0] as u8;
                    mem.ram[a + 1] = c[1] as u8;
                    mem.ram[a + 2] = c[2] as u8;
                    mem.ram[a + 3] = (cvg << 5) as u8;
                }
            }
            2 => {
                let a = ((img.addr + i * 2) & 0xFF_FFFE) as usize;
                if a + 1 < mem.ram.len() {
                    let p = ((c[0] as u32 >> 3) << 11) | ((c[1] as u32 >> 3) << 6) | ((c[2] as u32 >> 3) << 1) | (cvg >> 2);
                    mem.ram[a] = (p >> 8) as u8;
                    mem.ram[a + 1] = p as u8;
                    mem.set_hidden(a, cvg & 3);
                }
            }
            1 => {
                let a = ((img.addr + i) & 0xFF_FFFF) as usize;
                if a < mem.ram.len() {
                    mem.ram[a] = c[0] as u8;
                }
            }
            // 4-bit color images only ever get zeros (n64brew Set Color Image).
            _ => {
                let a = ((img.addr + i / 2) & 0xFF_FFFF) as usize;
                if a < mem.ram.len() {
                    mem.ram[a] = 0;
                }
            }
        }
    }

    /// Depth at pixel index `i`: (18-bit z, 4-bit encoded DeltaZ). Layout per
    /// manual figure 15-13: z exponent(3) mantissa(11) dz[3:2] in the 16-bit word,
    /// dz[1:0] in its hidden bits.
    pub fn read_z(&self, mem: &Mem, i: u32) -> (u32, u32) {
        let a = ((self.z_addr + i * 2) & 0xFF_FFFE) as usize;
        if a + 1 >= mem.ram.len() {
            return (0x3FFFF, 0);
        }
        let w = u16::from_be_bytes([mem.ram[a], mem.ram[a + 1]]) as u32;
        let h = mem.hidden_bits(a);
        (z_decode(w >> 2), ((w & 3) << 2) | h)
    }

    pub fn write_z(&self, mem: &mut Mem, i: u32, z: u32, dz_enc: u32) {
        let a = ((self.z_addr + i * 2) & 0xFF_FFFE) as usize;
        if a + 1 >= mem.ram.len() {
            return;
        }
        let w = (z_encode(z) << 2) | (dz_enc >> 2);
        mem.ram[a] = (w >> 8) as u8;
        mem.ram[a + 1] = w as u8;
        mem.set_hidden(a, dz_enc & 3);
    }

    // ---------------------------------------------------------------
    // The 1-cycle / 2-cycle pixel
    // ---------------------------------------------------------------

    /// Run one pixel through the whole pipeline and write it.
    pub fn shade_pixel(&mut self, mem: &mut Mem, f: &Frag, p: &PrimInfo) {
        let m = self.modes;
        let two = m.cycle == 1;
        let width = self.color_img.width;
        let index = f.y as u32 * width + f.x as u32;

        // Texture and combiner.
        let (tex0, tex1, lod_frac) = if p.textured || self.cc_uses_texture {
            self.textures(f, p)
        } else {
            (Texel::default(), Texel::default(), 0)
        };
        let noise = if self.cc_uses_noise { (((self.rand() & 7) << 6) | 0x20) as i32 } else { 0 };
        let inp = CcIn { tex0, tex1, shade: f.shade, noise, lod_frac };
        // The last combiner cycle's TEX1 is the next pixel's TEX0, in 1-cycle
        // mode and in a 2-cycle pixel's second cycle. (n64brew Hazards RH#002
        // says the second cycle sees TEX1 as TEX0 and the next pixel's TEX0 as
        // TEX1. Lemmy's RDPTex0And1 screenshot shows the same in 1-cycle mode:
        // lerp(TEX0, TEX1, prim LOD frac) over a texture rectangle draws the
        // texture one pixel further left the more TEX1 weighs.)
        let next = if p.textured && Self::uses_tex1(&self.combine.cyc[1]) {
            let g = Frag { s: f.s_next, t: f.t_next, ..*f };
            self.textures(&g, p).0
        } else {
            tex0
        };
        let cc = if two {
            let first = self.combine(&self.combine.cyc[0], &inp, self.last_combined);
            let inp2 = CcIn { tex0: tex1, tex1: next, ..inp };
            let second = self.combine(&self.combine.cyc[1], &inp2, first);
            self.last_combined = first;
            second
        } else {
            // Fitted, no documented mechanism found: in 1-cycle mode with the
            // first filter stage filtering and the second set to convert
            // (bi_lerp_0 = 1, bi_lerp_1 = 0), hardware shows each texel color
            // multiplied by itself. PeterLemon's Cycle1TextureRectangle 32BPP
            // screenshots (I8/IA8/IA16/RGBA16/RGBA32, combine (1 - 0) * TEX0)
            // show a 0x80 texel with full alpha written as 64, 0x88 as 72, 0xE0
            // as 196 (before blending): T*T/256, and white as 254, not 255.
            // It needs A = 1 and C = TEX0: SetPrimColor16BPP (A = PRIM, same
            // modes) shows a 0xF0 red texel unsquared, and the YUV texrect (A = 1,
            // both stages converting) isn't squared either.
            // libultra's normal G_TC_FILT sets both bits, so games don't hit this.
            let c = &self.combine.cyc[1];
            let sq = m.bi_lerp[0] && !m.bi_lerp[1] && c.rgb[0] == 6 && c.rgb[2] == 1;
            let inp = CcIn { tex1: next, ..inp };
            let inp = if sq { square_tex0(inp) } else { inp };
            let out = self.combine(c, &inp, self.last_combined);
            self.last_combined = out;
            out
        };
        let mut color = [cc_clamp(cc[0]), cc_clamp(cc[1]), cc_clamp(cc[2])];
        let mut alpha = cc_clamp(cc[3]);

        // Chroma key (manual 12.6.6): per channel clamp(width - |combined|, 0, 1).
        let mut key_alpha = 255;
        if m.key {
            for ch in 0..3 {
                let d = sx_abd(cc[ch]).abs();
                let k = ((self.key_width[ch] as i32) - (d << 4)).clamp(0, 0xFF0) >> 4;
                key_alpha = key_alpha.min(k);
            }
            alpha = key_alpha;
        }

        // Coverage and alpha (manual figure 15-9).
        let mut cvg = f.cvg;
        if m.cvg_x_alpha {
            cvg = ((cvg as i32 * alpha + 0x80) >> 8) as u32;
        }
        // Alpha dither (manual 15.5: noise or the pattern, added to alpha).
        let d = self.alpha_dither_value(f.x, f.y) as i32;
        let shade_alpha_dith = (f.shade[3] + d).min(255);
        // ALPHA_CVG_SEL: the pixel alpha is the coverage (or coverage * alpha).
        // With CVG_TIMES_ALPHA too, the alpha is the product itself, not the
        // product rounded to a coverage (fitted: AlphaCoverage's
        // ALPHA_CVG_SELECT | CVG_TIMES_ALPHA tiles match only this way; the
        // rounded coverage leaves 946 pixels off).
        alpha = if m.alpha_cvg_sel {
            if m.cvg_x_alpha {
                ((f.cvg as i32 * alpha) >> 3).min(255)
            } else {
                ((cvg << 5) as i32).min(255)
            }
        } else {
            (alpha + d).min(255)
        };
        let cmp_alpha = alpha;

        // Alpha compare (manual 15.5.4).
        if m.alpha_compare {
            let threshold = if m.dither_alpha { (self.rand() & 0xFF) as i32 } else { self.blend[3] as i32 };
            if cmp_alpha < threshold {
                return;
            }
        }
        // Coverage rejection (n64brew Pipeline): in AA mode a pixel with no coverage
        // is dropped. (Outside AA mode the rasterizer already decided.)
        if m.antialias && cvg == 0 {
            return;
        }

        // Memory color and coverage.
        let prev_mem = self.last_mem;
        let (mem_color, mem_cvg_stored) = if m.image_read { self.read_color(mem, index) } else { (self.last_mem, 7) };
        if m.image_read {
            self.last_mem = mem_color;
        }
        let mem_cvg = mem_cvg_stored + 1;
        let overflow = cvg + mem_cvg > 8;

        // Depth test (manual 15.5.8 and 15.7).
        let mut blend_ok = !overflow;
        if m.z_compare {
            let (mz, mdz) = self.read_z(mem, index);
            let dz_max = (1u32 << p.dz_enc.max(mdz)) << 3;
            let pz = f.z;
            let max_z = mz == 0x3FFFF;
            let in_front = pz < mz;
            let farther = pz + dz_max >= mz;
            let nearer = pz.saturating_sub(dz_max) <= mz || pz < dz_max;
            let pass = match m.z_mode {
                0 | 1 => {
                    if overflow {
                        in_front
                    } else {
                        nearer
                    }
                }
                2 => in_front,
                _ => farther && nearer,
            };
            if !(pass || max_z) {
                return;
            }
            if (m.z_mode == 0 || m.z_mode == 1) && !overflow && !farther {
                // clearly in front: overwrite, don't blend
                blend_ok = false;
            }
        }
        let blend_en = m.force_blend || (m.antialias && blend_ok);

        // Blender.
        let sel = if two { m.blend } else { [m.blend[0], m.blend[0]] };
        let a8 = |s: u8, alpha: i32| -> i32 {
            match s {
                0 => alpha,
                1 => self.fog[3] as i32,
                2 => shade_alpha_dith,
                _ => 0,
            }
        };
        let rgb_of = |s: u8, prev: [i32; 3]| -> [i32; 3] {
            match s {
                0 => prev,
                1 => mem_color,
                2 => [self.blend[0] as i32, self.blend[1] as i32, self.blend[2] as i32],
                _ => [self.fog[0] as i32, self.fog[1] as i32, self.fog[2] as i32],
            }
        };
        let mut out = color;
        if two {
            // First blender cycle: always the plain weighted sum (it's what feeds fog).
            let s = sel[0];
            // The first cycle's memory input is one pixel behind (fitted:
            // CombinerLongTailConstants' very first 2-cycle pixel shows nothing
            // of the background there, while every later one shows the 1/32
            // that A = 31 leaves; before any pixel the value is 0).
            let first_in = |n: u8| if n == 1 { prev_mem } else { rgb_of(n, color) };
            let pc = first_in(s[0]);
            let mc = first_in(s[2]);
            let a = a8(s[1], alpha) >> 3; // no full-weight 255 here: see blend_weight
            let b = self.blend_b(s[3], a, mem_cvg_stored);
            for ch in 0..3 {
                out[ch] = blend_sum(pc[ch], a, mc[ch], b, false);
            }
        }
        let s = sel[1];
        let pc = rgb_of(s[0], out);
        let mc = rgb_of(s[2], out);
        let final_color = if blend_en {
            let a = if s[3] != 1 {
                blend_weight(a8(s[1], alpha))
            } else {
                // With B = memory alpha (a 3-bit coverage), A is cut to 3 bits
                // too: (alpha >> 5) << 2. Fitted, no documented reason found:
                // in AlphaCoverage's force-blended rows with B = memory alpha
                // (full, 32), alpha 159/191/223 weigh 16/20/24 while 160-166 weigh
                // 20, and 255 weighs 28 (red 247 + 247 wraps to 214).
                (a8(s[1], alpha) >> 5) << 2
            };
            let b = self.blend_b(s[3], a, mem_cvg_stored);
            let divide = !m.force_blend;
            [
                blend_sum(pc[0], a, mc[0], b, divide),
                blend_sum(pc[1], a, mc[1], b, divide),
                blend_sum(pc[2], a, mc[2], b, divide),
            ]
        } else {
            pc
        };
        color = final_color;
        // Color on coverage: without a coverage wrap the color isn't changed
        // (manual 15.7.2; n64brew: the 2B (memory) input is written instead).
        if m.color_on_cvg && !overflow {
            color = mc;
        }

        // Coverage to write (manual 15.7.9 CVG_DST; stored as coverage - 1).
        let cvg_out = match m.cvg_dest {
            0 => {
                if blend_en {
                    (cvg + mem_cvg).min(8).wrapping_sub(1) & 7
                } else {
                    cvg.wrapping_sub(1) & 7
                }
            }
            1 => (cvg + mem_cvg).wrapping_sub(1) & 7,
            2 => 7,
            _ => mem_cvg_stored,
        };

        // RGB dither, then the write. The matrix value works as a threshold on
        // the 3 bits the 5-bit framebuffer drops: the channel rounds up when
        // they're greater than it. (Fitted to hardware: PeterLemon's
        // Cycle1ShadeTriangle16BPP and Cycle1TextureRectangle16BPP* screenshots
        // match this, and not "add the matrix value then truncate", which is
        // the same as the matrix flipped upside down.)
        if self.color_img.size == 3 && m.rgb_dither != 3 {
            // 32-bit: the same threshold decides a round-up to the next multiple
            // of 8, but a channel that isn't rounded keeps its low bits. (Fitted:
            // the 32BPP Cycle1TextureRectangle screenshots show white blended to
            // 246 as 248 where the matrix value is below 6 and 246 elsewhere,
            // 165 as 168 below 5, 62 as 64, 69 as 72.)
            let d = self.dither_value(m.rgb_dither, f.x, f.y) as i32;
            for c in color.iter_mut() {
                if (*c & 7) > d {
                    *c = ((*c & 0xF8) + 8).min(255);
                }
            }
        }
        if self.color_img.size == 2 {
            let d = self.dither_value(m.rgb_dither, f.x, f.y) as i32;
            for c in color.iter_mut() {
                if (*c & 7) > d {
                    *c = (*c + 8).min(255);
                }
                *c &= 0xF8;
            }
        }
        self.write_color(mem, index, color, cvg_out);
        if m.z_update {
            self.write_z(mem, index, f.z, p.dz_enc);
        }
    }

    /// The blender's B input as a 5-bit alpha (manual table 15-3).
    #[inline]
    fn blend_b(&self, sel: u8, a: i32, mem_cvg_stored: u32) -> i32 {
        match sel {
            // 1 - A counts one step more than the inverted bits, so A + B = 32
            // (fitted: 32BPP Cycle1TextureRectangle screenshots: alpha 0xFF over
            // yellow adds 255/32 of the memory color, alpha 0xDF adds 5/32).
            0 => 32 - a,
            // memory alpha: the stored coverage (0..7 meaning 1..8) as (cvg) * 4,
            // so full coverage weighs 32 (fitted: AlphaCoverage, force-blended
            // alpha-0 texels with B = memory alpha come out at full color).
            1 => ((mem_cvg_stored + 1) << 2) as i32,
            // "1": a full 32 (fitted: RDPModeInput adds three passes with B = 1;
            // the memory color comes through whole)
            2 => 32,
            _ => 0,
        }
    }
}

/// p*a + m*b with 5-bit weights. With `divide` (anti-aliasing blends) the sum is
/// divided by a + b, otherwise by 32 (manual equation 15-1).
#[inline]
fn blend_sum(p: i32, a: i32, m: i32, b: i32, divide: bool) -> i32 {
    if divide {
        let w = a + b;
        if w == 0 {
            return p;
        }
        ((p * a + m * b) / w).clamp(0, 255)
    } else {
        // Truncating sum over 32 (fitted: the screenshots above show white at
        // alpha 31 blended to 246 from 254, i.e. 254 * 31 / 32 rounded down).
        // A sum past 255 wraps, it doesn't saturate (fitted: AlphaCoverage's
        // rows with B = memory alpha show red 255 + 33 as 33).
        ((p * a + m * b) >> 5) & 0xFF
    }
}

/// The blender's 5-bit A weight from an 8-bit alpha: alpha >> 3, except that
/// 255 counts as a full 32 (so with B = 32 - A nothing of M is left). Fitted:
/// Lemmy's AlphaCompare and RDPTex0And1 screenshots show RGBA16 texels (alpha
/// 255) blended over the background come out as the texel exactly, while the
/// 32BPP Cycle1TextureRectangleI4/I8 ones (alpha 255 * LOD fraction 255 = 254)
/// still add 1/32 of the memory color, and alphas 8n+7 weigh n, not n+1.
/// Only the last blender cycle does this: RDPTex0And1's 2-cycle rows (alpha
/// 1.0) still show 1/32 of the background through black and red texels.
#[inline]
fn blend_weight(alpha: i32) -> i32 {
    if alpha >= 255 { 32 } else { alpha >> 3 }
}

fn square_tex0(i: CcIn) -> CcIn {
    let sq = |v: i32| (v * v + 0x80) >> 8;
    CcIn { tex0: Texel { r: sq(i.tex0.r), g: sq(i.tex0.g), b: sq(i.tex0.b), a: i.tex0.a }, ..i }
}
