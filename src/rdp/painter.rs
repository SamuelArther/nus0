//! The Painter: holds every RDP setting and draws commands into RDRAM.
//!
//! It knows nothing about the DP registers, timing or threads (that's mod.rs):
//! give it whole commands and the memory, and it draws them.
//!
//! Primitive geometry follows the n64brew "Reality Display Processor/Commands"
//! page: a triangle is three edges given as x at a y plus a slope (s11.16 x,
//! s13.16 dx/dy per scanline), split at YM, with YH/YM/YL in quarter
//! scanlines (s11.2). The attributes (shade, texture, depth) are given at
//! (XH, floor(YH)) with a per-pixel x slope and a slope along the major edge.
//! Rectangles are, internally, left-major triangles with flat edges (same page,
//! Fill Rectangle / Texture Rectangle).

use super::state::{command_words, Combine, Image, Modes, Scissor, Tile};
use super::texture::{Loader, Sampler, TMEM_SIZE};
use super::pixel::{log2_floor, Frag, PrimInfo};

/// Hidden-bit value meaning "written by someone other than the RDP: take it from
/// the LSB of the 16-bit word" (manual 15.5.6: other masters write the hidden bits
/// from the data LSB).
pub const HIDDEN_FROM_LSB: u8 = 4;

/// RDRAM as the painter sees it: the bytes plus the hidden bits (one entry per
/// 16-bit word: 0..3, or HIDDEN_FROM_LSB).
pub struct Mem<'a> {
    pub ram: &'a mut [u8],
    pub hidden: &'a mut [u8],
}

impl Mem<'_> {
    #[inline]
    pub fn hidden_bits(&self, a: usize) -> u32 {
        match self.hidden.get(a >> 1) {
            Some(&h) if h < 4 => h as u32,
            _ => {
                if self.ram.get(a | 1).is_some_and(|b| b & 1 != 0) {
                    3
                } else {
                    0
                }
            }
        }
    }
    #[inline]
    pub fn set_hidden(&mut self, a: usize, v: u32) {
        if let Some(h) = self.hidden.get_mut(a >> 1) {
            *h = v as u8 & 3;
        }
    }
}

/// One interpolated attribute: its value at (XH, floor(YH)), its change per
/// pixel in x, and its change per scanline along the major edge. All in the
/// command's own fixed point (16 fractional bits for shade/depth, 21 for s,t,w).
#[derive(Clone, Copy, Default)]
struct Attr {
    v: i64,
    dx: i64,
    de: i64,
    /// change per scanline at a fixed x
    dy: i64,
}

/// Where a pixel row's attributes are taken from: `rows` whole scanlines down
/// the major edge from floor(yh), then `fq` more quarter scanlines.
#[derive(Clone, Copy)]
struct RowPos {
    rows: i64,
    fq: i64,
}

impl Attr {
    /// The value at a pixel: down the major edge (DE) to the row's sample
    /// subscanline, back up to the top of the row at a fixed x (DY), then across
    /// (DX). `dx16` = pixel x - the major edge's x at that subscanline (16.16).
    ///
    /// Fitted to hardware: PeterLemon's Cycle1ShadeTriangle16BPP screenshot.
    /// Its triangles give DE and DY that don't agree with each other, and the
    /// screenshot only matches when the row's values come from subscanline 3 of
    /// the major edge (corrected back with DY) when that edge's x there is at
    /// least as far out as on subscanline 0, else from subscanline 0.
    #[inline]
    fn at(&self, r: RowPos, dx16: i64) -> i64 {
        self.v + self.de * r.rows + (((self.de - self.dy) * r.fq) >> 2) + ((self.dx * dx16) >> 16)
    }
}

/// A primitive, ready to rasterize.
struct Prim {
    /// major edge on the left
    left_major: bool,
    yh: i32,
    ym: i32,
    yl: i32,
    /// x (16.16 pixels) and slope (per scanline) of the three edges
    xh: i64,
    xm: i64,
    xl: i64,
    dh: i64,
    dm: i64,
    dl: i64,
    shade: Option<[Attr; 4]>,
    tex: Option<[Attr; 3]>,
    z: Option<Attr>,
    info: PrimInfo,
    /// texture rectangles: (s, t) per pixel come straight from these, no perspective
    rect_tex: bool,
    flip: bool,
}

/// The painter. Field meanings follow the commands that set them.
pub struct Painter {
    pub tmem: Box<[u8; TMEM_SIZE]>,
    pub modes: Modes,
    pub combine: Combine,
    pub tiles: [Tile; 8],
    pub color_img: Image,
    pub z_addr: u32,
    pub tex_img: Image,
    pub scissor: Scissor,
    pub fill: u32,
    pub prim: [u8; 4],
    pub env: [u8; 4],
    pub blend: [u8; 4],
    pub fog: [u8; 4],
    pub prim_lod_frac: u8,
    pub min_level: u8,
    pub prim_z: u32,
    pub prim_dz: u32,
    pub key_center: [u8; 3],
    pub key_scale: [u8; 3],
    pub key_width: [u16; 3],
    /// K0..K5 (9-bit signed, sign-extended)
    pub convert: [i32; 6],
    /// noise generator state
    pub noise: u32,
    /// pipeline leftovers between pixels (combined color, memory color)
    pub last_combined: [i32; 4],
    pub last_mem: [i32; 3],
    /// derived from `combine`
    pub cc_uses_texture: bool,
    pub cc_uses_noise: bool,
}

impl Default for Painter {
    fn default() -> Self {
        Painter {
            tmem: Box::new([0; TMEM_SIZE]),
            modes: Modes::default(),
            combine: Combine::default(),
            tiles: [Tile::default(); 8],
            color_img: Image { size: 2, width: 320, ..Image::default() },
            z_addr: 0,
            tex_img: Image::default(),
            scissor: Scissor::default(),
            fill: 0,
            prim: [0; 4],
            env: [0; 4],
            blend: [0; 4],
            fog: [0; 4],
            prim_lod_frac: 0,
            min_level: 0,
            prim_z: 0,
            prim_dz: 0,
            key_center: [0; 3],
            key_scale: [0; 3],
            key_width: [0; 3],
            convert: [0; 6],
            noise: 0x1234_5678,
            last_combined: [0; 4],
            last_mem: [0; 3],
            cc_uses_texture: false,
            cc_uses_noise: false,
        }
    }
}

#[inline]
fn sx(v: u64, bits: u32) -> i64 {
    let s = 64 - bits;
    ((v << s) as i64) >> s
}
#[inline]
fn bits(w: u64, at: u32, n: u32) -> u64 {
    (w >> at) & ((1u64 << n) - 1)
}

impl Painter {
    /// Draw (or apply) one whole command (`cmd.len() == command_words(id)`).
    pub fn run(&mut self, cmd: &[u64], mem: &mut Mem) {
        let w = cmd[0];
        let id = bits(w, 56, 6) as u32;
        debug_assert!(cmd.len() >= command_words(id));
        match id {
            0x08..=0x0F => self.triangle(cmd, mem),
            0x24 | 0x25 => self.texture_rect(cmd, id == 0x25, mem),
            0x26..=0x29 => {}
            0x2A => {
                self.key_width[1] = bits(w, 44, 12) as u16;
                self.key_width[2] = bits(w, 32, 12) as u16;
                self.key_center[1] = bits(w, 24, 8) as u8;
                self.key_scale[1] = bits(w, 16, 8) as u8;
                self.key_center[2] = bits(w, 8, 8) as u8;
                self.key_scale[2] = bits(w, 0, 8) as u8;
            }
            0x2B => {
                self.key_width[0] = bits(w, 16, 12) as u16;
                self.key_center[0] = bits(w, 8, 8) as u8;
                self.key_scale[0] = bits(w, 0, 8) as u8;
            }
            0x2C => {
                for (i, k) in self.convert.iter_mut().enumerate() {
                    *k = sx(bits(w, 45 - 9 * i as u32, 9), 9) as i32;
                }
            }
            0x2D => self.scissor = Scissor::decode(w),
            0x2E => {
                self.prim_z = bits(w, 16, 16) as u32;
                self.prim_dz = bits(w, 0, 16) as u32;
            }
            0x2F => self.modes = Modes::decode(w),
            0x30 | 0x33 | 0x34 => self.load(id, w, mem),
            0x32 => self.tiles[bits(w, 24, 3) as usize].set_size(w),
            0x35 => self.tiles[bits(w, 24, 3) as usize].set(w),
            0x36 => self.fill_rect(w, mem),
            0x37 => self.fill = w as u32,
            0x38 => self.fog = (w as u32).to_be_bytes(),
            0x39 => self.blend = (w as u32).to_be_bytes(),
            0x3A => {
                self.min_level = bits(w, 40, 5) as u8;
                self.prim_lod_frac = bits(w, 32, 8) as u8;
                self.prim = (w as u32).to_be_bytes();
            }
            0x3B => self.env = (w as u32).to_be_bytes(),
            0x3C => {
                self.combine = Combine::decode(w);
                self.update_cc_flags();
            }
            0x3D => self.tex_img = Image::decode(w),
            0x3E => self.z_addr = (w & 0xFF_FFFF) as u32,
            0x3F => self.color_img = Image::decode(w),
            _ => {}
        }
    }

    fn update_cc_flags(&mut self) {
        let mut tex = false;
        let mut noise = false;
        for c in &self.combine.cyc {
            for (i, &s) in c.rgb.iter().enumerate() {
                tex |= matches!(s, 1 | 2) || (i == 2 && matches!(s, 8 | 9 | 13));
                noise |= i == 0 && s == 7;
            }
            for (i, &s) in c.alpha.iter().enumerate() {
                tex |= matches!(s, 1 | 2) || (i == 2 && s == 0);
            }
        }
        self.cc_uses_texture = tex;
        self.cc_uses_noise = noise;
    }

    fn load(&mut self, id: u32, w: u64, mem: &mut Mem) {
        let tile_i = bits(w, 24, 3) as usize;
        let sl = bits(w, 44, 12) as u32;
        let tl = bits(w, 32, 12) as u32;
        let sh = bits(w, 12, 12) as u32;
        let th = bits(w, 0, 12) as u32;
        let tile = self.tiles[tile_i];
        let mut ld = Loader { tmem: &mut self.tmem, img: self.tex_img, ram: mem.ram };
        match id {
            0x30 => ld.load_tlut(&tile, sl, tl, sh, th),
            // Load Block: sl, tl are whole texels and the low 12 bits are SH (the
            // last texel) and DXT (n64brew Load Block).
            0x33 => ld.load_block(&tile, sl, tl, sh, th),
            _ => ld.load_tile(&tile, sl, tl, sh, th),
        }
        // Loads leave the tile's coordinates set to what was loaded
        // (n64brew: Load Tile/Load Block update the tile descriptor's SL..TH).
        let t = &mut self.tiles[tile_i];
        t.sl = sl as u16;
        t.tl = tl as u16;
        t.sh = sh as u16;
        t.th = th as u16;
    }

    // -------------------------------------------------------------------
    // Fill and copy
    // -------------------------------------------------------------------

    /// The pixel rows/columns a FILL/COPY primitive may touch: the scissor's
    /// top/left round up to a whole pixel, its right/bottom edges are
    /// subpixel exact (n64-systemtest filled_triangle's hardware model), so a
    /// pixel is in when its first subpixel is.
    fn scissor_px(&self) -> (i32, i32, i32, i32) {
        let s = self.scissor;
        ((s.x0 + 3) >> 2, (s.y0 + 3) >> 2, (s.x1 + 3) >> 2, (s.y1 + 3) >> 2)
    }

    /// Interlaced scissor: skip the rows of the other field (n64brew Set Scissor).
    #[inline]
    fn row_skipped(&self, y: i32) -> bool {
        self.scissor.field && ((y & 1) != 0) != self.scissor.odd
    }

    /// Write the fill color to one pixel (manual 12.3: FILL repeats the 32-bit
    /// register across memory; figure 12-16: the hidden bits come from fill
    /// color bits 16 and 0).
    fn fill_pixel(&self, mem: &mut Mem, x: i32, y: i32) {
        let img = self.color_img;
        let i = y as u32 * img.width + x as u32;
        let f = self.fill;
        match img.size {
            3 => {
                let a = ((img.addr + i * 4) & 0xFF_FFFC) as usize;
                if a + 3 < mem.ram.len() {
                    mem.ram[a..a + 4].copy_from_slice(&f.to_be_bytes());
                    mem.set_hidden(a, if f & 0x1_0000 != 0 { 3 } else { 0 });
                    mem.set_hidden(a + 2, if f & 1 != 0 { 3 } else { 0 });
                }
            }
            2 => {
                let a = ((img.addr + i * 2) & 0xFF_FFFE) as usize;
                if a + 1 < mem.ram.len() {
                    let v = if a & 2 == 0 { f >> 16 } else { f } as u16;
                    mem.ram[a..a + 2].copy_from_slice(&v.to_be_bytes());
                    mem.set_hidden(a, if v & 1 != 0 { 3 } else { 0 });
                }
            }
            1 => {
                let a = ((img.addr + i) & 0xFF_FFFF) as usize;
                if a < mem.ram.len() {
                    mem.ram[a] = (f >> (24 - 8 * (a as u32 & 3))) as u8;
                }
            }
            _ => {}
        }
    }

    fn fill_rect(&mut self, w: u64, mem: &mut Mem) {
        let xl = bits(w, 44, 12) as i32;
        let yl = bits(w, 32, 12) as i32;
        let xh = bits(w, 12, 12) as i32;
        let yh = bits(w, 0, 12) as i32;
        match self.modes.cycle {
            3 => {
                // FILL: whole pixels, lower-right inclusive (n64brew Fill Rectangle).
                let (sx0, sy0, sx1, sy1) = self.scissor_px();
                for y in (yh >> 2).max(sy0)..=(yl >> 2).min(sy1 - 1) {
                    if self.row_skipped(y) {
                        continue;
                    }
                    for x in (xh >> 2).max(sx0)..=(xl >> 2).min(sx1 - 1) {
                        self.fill_pixel(mem, x, y);
                    }
                }
            }
            // COPY: a texture rectangle with every texture attribute 0 (n64brew).
            2 => self.copy_rect(xh, yh, xl, yl, 0, 0, 0, 0, 0, false, mem),
            _ => {
                let p = self.rect_prim(xh, yh, xl, yl, None, 0, false);
                self.raster(&p, mem);
            }
        }
    }

    fn texture_rect(&mut self, cmd: &[u64], flip: bool, mem: &mut Mem) {
        let w = cmd[0];
        let xl = bits(w, 44, 12) as i32;
        let yl = bits(w, 32, 12) as i32;
        let tile = bits(w, 24, 3) as u8;
        let xh = bits(w, 12, 12) as i32;
        let yh = bits(w, 0, 12) as i32;
        let w1 = cmd[1];
        let s = sx(bits(w1, 48, 16), 16) as i32;
        let t = sx(bits(w1, 32, 16), 16) as i32;
        let dsdx = sx(bits(w1, 16, 16), 16) as i32;
        let dtdy = sx(bits(w1, 0, 16), 16) as i32;
        match self.modes.cycle {
            3 => self.fill_rect((0x36u64 << 56) | (w & 0x00FF_FFFF_00FF_FFFF & !(7u64 << 24)), mem),
            2 => self.copy_rect(xh, yh, xl, yl, tile, s, t, dsdx, dtdy, flip, mem),
            _ => {
                let p = self.rect_prim(xh, yh, xl, yl, Some((s, t, dsdx, dtdy)), tile, flip);
                self.raster(&p, mem);
            }
        }
    }

    /// A 1/2-cycle rectangle as a flat-edged left-major triangle. Its texture
    /// coordinates: s10.5 start (-> s10.21: << 16), s5.10 steps (-> << 11).
    fn rect_prim(&self, xh: i32, yh: i32, xl: i32, yl: i32, tex: Option<(i32, i32, i32, i32)>, tile: u8, flip: bool) -> Prim {
        let tex_attrs = tex.map(|(s, t, dsdx, dtdy)| {
            let (sdx, sde, tdx, tde) = if flip {
                (0, (dsdx as i64) << 11, (dtdy as i64) << 11, 0)
            } else {
                ((dsdx as i64) << 11, 0, 0, (dtdy as i64) << 11)
            };
            [Attr { v: (s as i64) << 16, dx: sdx, de: sde, dy: sde }, Attr { v: (t as i64) << 16, dx: tdx, de: tde, dy: tde }, Attr::default()]
        });
        Prim {
            left_major: true,
            yh,
            ym: yl,
            yl,
            xh: (xh as i64) << 14,
            xm: (xl as i64) << 14,
            xl: (xl as i64) << 14,
            dh: 0,
            dm: 0,
            dl: 0,
            shade: None,
            tex: tex_attrs,
            z: None,
            info: PrimInfo { tile, level: 0, dz_enc: log2_floor(self.prim_dz), dz: self.prim_dz, textured: tex.is_some() },
            rect_tex: true,
            flip,
        }
    }

    /// COPY mode rectangle: texels go straight to memory, several per clock
    /// (n64brew Texture Rectangle: dsdx steps 64 bits of texels per clock,
    /// e.g. 4.0 for 16-bit). Coordinates are whole pixels, lower-right inclusive.
    #[allow(clippy::too_many_arguments)]
    fn copy_rect(&mut self, xh: i32, yh: i32, xl: i32, yl: i32, tile: u8, s: i32, t: i32, dsdx: i32, dtdy: i32, flip: bool, mem: &mut Mem) {
        let (sx0, sy0, sx1, sy1) = self.scissor_px();
        let x0 = xh >> 2;
        let y0 = yh >> 2;
        let tile = self.tiles[tile as usize & 7];
        // Texels per 64-bit word written to memory.
        let per = match self.color_img.size {
            1 => 8,
            2 => 4,
            3 => 2,
            _ => 16,
        };
        // Fitted to Lemmy's TextureCoordinates1b screenshot (copy mode, tops
        // and heights in quarter pixels): every row from YH's to YL's is drawn,
        // except that a rectangle with YH = YL on the last quarter of a row
        // (y.75) draws nothing; YH = YL at y.0, y.25 or y.5 draws row y.
        if yh == yl && yh & 3 == 3 {
            return;
        }
        for y in y0.max(sy0)..=(yl >> 2).min(sy1 - 1) {
            if self.row_skipped(y) {
                continue;
            }
            for x in x0.max(sx0)..=(xl >> 2).min(sx1 - 1) {
                let (dx, dy) = if flip { (y - y0, x - x0) } else { (x - x0, y - y0) };
                // s: dsdx counts per clock (per 64-bit group of `per` pixels), so
                // one pixel is dsdx / per. t: dtdy per row. (s5.10 -> s10.5: >> 5.)
                let ss = s + ((dsdx * dx / per as i32) >> 5);
                let tt = t + ((dtdy * dy) >> 5);
                self.copy_pixel(mem, x, y, &tile, ss, tt);
            }
        }
    }

    /// One COPY mode pixel from texel (s, t) (s10.5) of `tile`.
    fn copy_pixel(&mut self, mem: &mut Mem, x: i32, y: i32, tile: &Tile, ss: i32, tt: i32) {
        let img = self.color_img;
        let tlut = self.modes.tlut;
        let si = super::texture::shift_coord(ss, tile.shift[0]);
        let ti = super::texture::shift_coord(tt, tile.shift[1]);
        let ax = super::texture::axis(si, tile.sl, tile.sh, tile.clamp[0], tile.mirror[0], tile.mask[0], false);
        let ay = super::texture::axis(ti, tile.tl, tile.th, tile.clamp[1], tile.mirror[1], tile.mask[1], false);
        let smp = Sampler { tmem: &self.tmem, tlut, tlut_ia: self.modes.tlut_ia };
        let i = y as u32 * img.width + x as u32;
        match img.size {
            2 => {
                let v = smp.raw16(tile, ax.i0, ay.i0);
                // Alpha compare in copy mode: a 16-bit texel's alpha bit is the
                // write enable (manual 15.5.4).
                if self.modes.alpha_compare && v & 1 == 0 {
                    return;
                }
                let a = ((img.addr + i * 2) & 0xFF_FFFE) as usize;
                if a + 1 < mem.ram.len() {
                    mem.ram[a..a + 2].copy_from_slice(&v.to_be_bytes());
                    mem.set_hidden(a, if v & 1 != 0 { 3 } else { 0 });
                }
            }
            1 => {
                let v = smp.raw8(tile, ax.i0, ay.i0);
                // 8-bit: written when the texel >= blend alpha (or a random
                // number), manual 15.5.4 / figure 15-8.
                if self.modes.alpha_compare {
                    let threshold = if self.modes.dither_alpha { (self.rand() & 0xFF) as u8 } else { self.blend[3] };
                    if v < threshold {
                        return;
                    }
                }
                let a = ((img.addr + i) & 0xFF_FFFF) as usize;
                if a < mem.ram.len() {
                    mem.ram[a] = v;
                }
            }
            3 => {
                let tx = smp.fetch(tile, ax.i0, ay.i0);
                let a = ((img.addr + i * 4) & 0xFF_FFFC) as usize;
                if a + 3 < mem.ram.len() {
                    mem.ram[a..a + 4].copy_from_slice(&[tx.r as u8, tx.g as u8, tx.b as u8, tx.a as u8]);
                }
            }
            _ => {}
        }
    }

    // -------------------------------------------------------------------
    // Triangles
    // -------------------------------------------------------------------

    fn triangle(&mut self, cmd: &[u64], mem: &mut Mem) {
        let w0 = cmd[0];
        let id = bits(w0, 56, 6);
        // Slopes lose their low 3 fraction bits (fitted: PeterLemon's
        // RotateLeftMajorTriangle, RotateRightMajorTriangle and RotateFillLine
        // screenshots, whose unrounded edges use all 16 fraction bits: only
        // dropping exactly 3 matches all three; 0-2 and 5+ don't, 4 misses the
        // right-major one by 2 pixels).
        let edge = |w: u64| (sx(w >> 32, 32), sx(w & 0xFFFF_FFFF, 30) & !0x7);
        let (xl, dl) = edge(cmd[1]);
        let (xh, dh) = edge(cmd[2]);
        let (xm, dm) = edge(cmd[3]);
        // x is s11.16 in 28 bits (n64brew: xh.i[11:0])
        let x28 = |v: i64| sx(v as u64, 28);
        let mut at = 4;
        let shade = if id & 4 != 0 {
            let s = &cmd[at..at + 8];
            at += 8;
            let field = |hi: u64, lo: u64, ch: usize| -> i64 {
                let sh = 48 - 16 * ch as u32;
                (sx(bits(hi, sh, 16), 16) << 16) | bits(lo, sh, 16) as i64
            };
            let mut a = [Attr::default(); 4];
            for (ch, attr) in a.iter_mut().enumerate() {
                *attr = Attr { v: field(s[0], s[2], ch), dx: field(s[1], s[3], ch), de: field(s[4], s[6], ch), dy: field(s[5], s[7], ch) };
            }
            Some(a)
        } else {
            None
        };
        let tex = if id & 2 != 0 {
            let s = &cmd[at..at + 8];
            at += 8;
            let field = |hi: u64, lo: u64, ch: usize| -> i64 {
                let sh = 48 - 16 * ch as u32;
                (sx(bits(hi, sh, 16), 16) << 16) | bits(lo, sh, 16) as i64
            };
            let mut a = [Attr::default(); 3];
            for (ch, attr) in a.iter_mut().enumerate() {
                *attr = Attr { v: field(s[0], s[2], ch), dx: field(s[1], s[3], ch), de: field(s[4], s[6], ch), dy: field(s[5], s[7], ch) };
            }
            Some(a)
        } else {
            None
        };
        let z = if id & 1 != 0 {
            let s = &cmd[at..at + 2];
            Some(Attr { v: sx(s[0] >> 32, 32), dx: sx(s[0] & 0xFFFF_FFFF, 32), de: sx(s[1] >> 32, 32), dy: sx(s[1] & 0xFFFF_FFFF, 32) })
        } else {
            None
        };
        // DeltaZ: |dz/dx| + |dz/dy| as a whole number of z units, kept as its
        // highest set bit (manual 15.5.8, equation 15-10).
        let (dz, dz_enc) = if self.modes.z_prim {
            (self.prim_dz, log2_floor(self.prim_dz))
        } else if id & 1 != 0 {
            let s = &cmd[at..at + 2];
            let dzdx = sx(s[0] & 0xFFFF_FFFF, 32).unsigned_abs();
            let dzdy = sx(s[1] & 0xFFFF_FFFF, 32).unsigned_abs();
            let d = (((dzdx + dzdy) >> 16) as u32).min(0xFFFF);
            (d, log2_floor(d))
        } else {
            (0, 0)
        };
        let p = Prim {
            left_major: (w0 >> 55) & 1 != 0,
            yl: sx(bits(w0, 32, 14), 14) as i32,
            ym: sx(bits(w0, 16, 14), 14) as i32,
            yh: sx(bits(w0, 0, 14), 14) as i32,
            xh: x28(xh),
            xm: x28(xm),
            xl: x28(xl),
            dh,
            dm,
            dl,
            shade,
            tex,
            z,
            info: PrimInfo { tile: bits(w0, 48, 3) as u8, level: bits(w0, 51, 3) as u8, dz_enc, dz, textured: id & 2 != 0 },
            rect_tex: false,
            flip: false,
        };
        self.raster(&p, mem);
    }

    /// Walk a primitive a scanline at a time, 4 subscanlines per pixel row,
    /// and hand every covered pixel to the pipeline.
    ///
    /// Coverage: each pixel has 4x4 subsample positions; on subscanline k the
    /// edges cover the subsample columns c with floor(left) <= c <= (right - 8) >> 16
    /// (quarter-pixel units, 16.16) - the hardware model in n64-systemtest's
    /// filled_triangle tests. Only the 8 positions of the 0xA5A5 checkerboard
    /// count (manual 15.3, figure 15-4), giving a coverage of 0..8.
    fn raster(&mut self, p: &Prim, mem: &mut Mem) {
        let sc = self.scissor;
        let (sx0, sy0, _, _) = self.scissor_px();
        let top = p.yh;
        let bottom = p.yl;
        if bottom <= top {
            return;
        }
        // Rows: floor(yh) .. the row holding yl - 1.
        let y_first = (top >> 2).max(sy0);
        let y_last = ((bottom - 1) >> 2).min((sc.y1 - 1) >> 2);
        let y_origin = top & !3; // floor(yh), in quarter lines
        let left_clip = sx0 << 2; // first subsample column allowed
        let right_clip = sc.x1; // subsample columns must be < this
        let fill = self.modes.cycle == 3;
        let copy = self.modes.cycle == 2;
        for y in y_first..=y_last {
            if self.row_skipped(y) {
                continue;
            }
            // Per subscanline: covered subsample column range [lo, hi].
            let mut lo = [i32::MAX; 4];
            let mut hi = [i32::MIN; 4];
            let mut any = false;
            for k in 0..4 {
                let sy = y * 4 + k;
                if sy < top || sy >= bottom || sy >= sc.y1 {
                    continue;
                }
                let n = (sy - y_origin) as i64;
                let major = (p.xh << 2) + p.dh * n;
                let minor = if sy < p.ym { (p.xm << 2) + p.dm * n } else { (p.xl << 2) + p.dl * (sy - p.ym) as i64 };
                let (l, r) = if p.left_major { (major, minor) } else { (minor, major) };
                if r < l {
                    continue;
                }
                // A subsample column counts when it's at or right of the left
                // edge: the edge rounds up (fitted to the same screenshot; FILL
                // and COPY keep the column the edge is in).
                let a_edge = if fill || copy { l >> 16 } else { -((-l) >> 16) };
                let a = (a_edge as i32).max(left_clip);
                // FILL and COPY take the right edge inclusively (fitted to the PeterLemon
                // FillTriangle16BPP screenshot: its triangles are one pixel wider there).
                let r_end = if fill || copy { r >> 16 } else { (r - 8) >> 16 };
                let b = (r_end as i32).min(right_clip - 1);
                if a <= b {
                    lo[k as usize] = a;
                    hi[k as usize] = b;
                    any = true;
                }
            }
            if !any {
                continue;
            }
            let px0 = lo.iter().min().unwrap() >> 2;
            let px1 = hi.iter().max().unwrap() >> 2;
            // Attribute rows count from floor(yh); x offsets from the major edge
            // at the top of this row.
            let rows = (y - (top >> 2)) as i64;
            // the row's sample subscanline: 3 when the major edge is at least as
            // far out there as on subscanline 0 (see Attr::at)
            let out_at_3 = if p.left_major { p.dh < 0 } else { p.dh >= 0 };
            let rp = RowPos { rows, fq: if out_at_3 { 3 } else { 0 } };
            let major_x = p.xh + ((p.dh * ((y * 4 - y_origin) as i64 + rp.fq)) >> 2);
            let xs: Box<dyn Iterator<Item = i32>> = if p.left_major { Box::new(px0..=px1) } else { Box::new((px0..=px1).rev()) };
            for x in xs {
                let mut cvg = 0;
                for k in 0..4 {
                    let (a, b) = (lo[k], hi[k]);
                    if a > b {
                        continue;
                    }
                    // checkerboard: rows 0 and 2 sample columns 0 and 2, rows 1 and 3 columns 1 and 3
                    let off = (k & 1) as i32;
                    for j in [off, off + 2] {
                        let c = x * 4 + j;
                        if c >= a && c <= b {
                            cvg += 1;
                        }
                    }
                }
                // Which pixels are drawn: with anti-aliasing, any coverage; without,
                // only when the pixel's top-left subsample (subscanline 0, column 0)
                // is covered. (n64brew Pipeline: "if antialias_en unset and LSB of
                // coverage is 0, discard"; which subsample that is was fitted to the
                // PeterLemon Cycle1ShadeTriangle16BPP screenshot's diagonal edges.)
                let drawn = if fill || copy {
                    // FILL/COPY: any subsample of the pixel (same screenshot)
                    (0..4).any(|k| lo[k] <= x * 4 + 3 && hi[k] >= x * 4)
                } else if self.modes.antialias {
                    cvg > 0
                } else {
                    lo[0] <= x * 4 && x * 4 <= hi[0]
                };
                if !drawn {
                    continue;
                }
                if fill {
                    self.fill_pixel(mem, x, y);
                    continue;
                }
                let dx16 = ((x as i64) << 16) - major_x;
                let mut f = Frag { x, y, cvg, ..Frag::default() };
                if let Some(sh) = &p.shade {
                    for ch in 0..4 {
                        f.shade[ch] = super::pixel::cc_clamp((sh[ch].at(rp, dx16) >> 16) as i32);
                    }
                }
                if let Some(t) = &p.tex {
                    let (s, tt) = if p.rect_tex {
                        let rect_dx = (x - (p.xh >> 16) as i32) as i64;
                        let s = t[0].v + t[0].dx * rect_dx + t[0].de * rows;
                        let tt = t[1].v + t[1].dx * rect_dx + t[1].de * rows;
                        f.s_next = ((s + t[0].dx) >> 16) as i32;
                        f.t_next = ((tt + t[1].dx) >> 16) as i32;
                        ((s >> 16) as i32, (tt >> 16) as i32)
                    } else {
                        (f.s_next, f.t_next) = self.persp(t, rp, dx16 + 0x10000);
                        self.persp(t, rp, dx16)
                    };
                    f.s = s;
                    f.t = tt;
                    if self.modes.lod {
                        f.lod = if p.rect_tex {
                            let d = if p.flip { t[1].dx.abs().max(t[0].de.abs()) } else { t[0].dx.abs().max(t[1].de.abs()) };
                            (d >> 16) as i32
                        } else {
                            let (s1, t1) = self.persp(t, rp, dx16 + 0x10000);
                            // one row down the major edge has moved by dh
                            let (s2, t2) = self.persp(t, RowPos { rows: rows + 1, ..rp }, dx16 - p.dh);
                            ((s1 - s).abs().max((t1 - tt).abs()).max((s2 - s).abs()).max((t2 - tt).abs())).min(0x7FFF)
                        };
                    }
                }
                f.z = match &p.z {
                    _ if self.modes.z_prim => (self.prim_z & 0x7FFF) << 3,
                    Some(z) => (z.at(rp, dx16) >> 13).clamp(0, 0x3FFFF) as u32,
                    None => 0,
                };
                if copy {
                    // COPY triangles: texels straight from the attributes, no
                    // perspective. As in a COPY rectangle, DsDx and DtDx count per
                    // clock, i.e. per 64-bit group of pixels (4 at 16 bits), so
                    // one pixel moves a quarter of them (fitted: PeterLemon's
                    // CopyTextureTriangle screenshots draw an 8x8 texture over 8x8
                    // pixels with DsDx = 4.0).
                    if let Some(t) = &p.tex {
                        let tile = self.tiles[p.info.tile as usize & 7];
                        let per: i64 = match self.color_img.size {
                            1 => 8,
                            2 => 4,
                            3 => 2,
                            _ => 16,
                        };
                        let ss = (t[0].at(rp, dx16 / per) >> 16) as i32;
                        let tt = (t[1].at(rp, dx16 / per) >> 16) as i32;
                        self.copy_pixel(mem, x, y, &tile, ss, tt);
                    }
                    continue;
                }
                self.shade_pixel(mem, &f, &p.info);
            }
        }
    }

    /// s, t (s10.5) at a pixel. With perspective on, s/w and t/w are divided by
    /// 1/w: all three are s10.21 with w in 0..1 as a 0.31 fraction of its top bits,
    /// so s = S * 2^15 / W keeps s10.5 (manual 12.1: the rasterizer makes S/W, T/W
    /// and 1/W; n64brew Pipeline: perspective correction divides by w).
    #[inline]
    fn persp(&self, t: &[Attr; 3], rp: RowPos, dx16: i64) -> (i32, i32) {
        let s = t[0].at(rp, dx16);
        let tt = t[1].at(rp, dx16);
        if !self.modes.persp {
            return ((s >> 16) as i32, (tt >> 16) as i32);
        }
        let w = t[2].at(rp, dx16) & 0x7FFF_FFFF;
        if w <= 0 {
            return (0x7FFF, 0x7FFF);
        }
        let d = |v: i64| ((v << 15) / w).clamp(-0x10000, 0xFFFF) as i32;
        (d(s), d(tt))
    }
}
