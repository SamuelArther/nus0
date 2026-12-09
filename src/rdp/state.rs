//! The RDP's settings, decoded from the commands that set them.
//!
//! Every field layout here comes from the n64brew "Reality Display Processor/Commands"
//! page (bit positions of Set Other Modes, Set Combine Mode, Set Tile, the image
//! commands...) and the N64 Programming Manual, chapters 12 and 13.

/// Set Other Modes (0x2F), split into its fields.
#[derive(Clone, Copy, Default, Debug)]
pub struct Modes {
    pub raw: u64,
    /// 0 = 1-cycle, 1 = 2-cycle, 2 = copy, 3 = fill
    pub cycle: u8,
    pub persp: bool,
    pub detail: bool,
    pub sharpen: bool,
    pub lod: bool,
    pub tlut: bool,
    /// TLUT entries are IA16 (else RGBA16)
    pub tlut_ia: bool,
    /// 2x2 filtering (else point sampling)
    pub bilinear: bool,
    pub mid_texel: bool,
    /// per texture filter stage: true = filter, false = YUV convert
    pub bi_lerp: [bool; 2],
    pub convert_one: bool,
    pub key: bool,
    /// 0 magic square, 1 bayer, 2 noise, 3 off
    pub rgb_dither: u8,
    /// 0 same pattern, 1 inverted pattern, 2 noise, 3 off
    pub alpha_dither: u8,
    /// blender selects per cycle: [p, a, m, b]
    pub blend: [[u8; 4]; 2],
    pub force_blend: bool,
    pub alpha_cvg_sel: bool,
    pub cvg_x_alpha: bool,
    pub z_mode: u8,
    pub cvg_dest: u8,
    pub color_on_cvg: bool,
    pub image_read: bool,
    pub z_update: bool,
    pub z_compare: bool,
    pub antialias: bool,
    pub z_prim: bool,
    pub dither_alpha: bool,
    pub alpha_compare: bool,
}

impl Modes {
    pub fn decode(w: u64) -> Modes {
        let b = |n: u32| (w >> n) & 1 != 0;
        let f = |n: u32, bits: u32| ((w >> n) & ((1 << bits) - 1)) as u8;
        Modes {
            raw: w,
            cycle: f(52, 2),
            persp: b(51),
            detail: b(50),
            sharpen: b(49),
            lod: b(48),
            tlut: b(47),
            tlut_ia: b(46),
            bilinear: b(45),
            mid_texel: b(44),
            bi_lerp: [b(43), b(42)],
            convert_one: b(41),
            key: b(40),
            rgb_dither: f(38, 2),
            alpha_dither: f(36, 2),
            blend: [[f(30, 2), f(26, 2), f(22, 2), f(18, 2)], [f(28, 2), f(24, 2), f(20, 2), f(16, 2)]],
            force_blend: b(14),
            alpha_cvg_sel: b(13),
            cvg_x_alpha: b(12),
            z_mode: f(10, 2),
            cvg_dest: f(8, 2),
            color_on_cvg: b(7),
            image_read: b(6),
            z_update: b(5),
            z_compare: b(4),
            antialias: b(3),
            z_prim: b(2),
            dither_alpha: b(1),
            alpha_compare: b(0),
        }
    }
}

/// One combiner cycle's input selects (Set Combine Mode, 0x3C).
#[derive(Clone, Copy, Default, Debug)]
pub struct CombineCycle {
    pub rgb: [u8; 4],
    pub alpha: [u8; 4],
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Combine {
    pub raw: u64,
    pub cyc: [CombineCycle; 2],
}

impl Combine {
    pub fn decode(w: u64) -> Combine {
        let f = |n: u32, bits: u32| ((w >> n) & ((1 << bits) - 1)) as u8;
        Combine {
            // (without the command byte, which can come with any of its top
            // bits set; save states store just the settings)
            raw: w & 0x00FF_FFFF_FFFF_FFFF,
            cyc: [
                CombineCycle { rgb: [f(52, 4), f(28, 4), f(47, 5), f(15, 3)], alpha: [f(44, 3), f(12, 3), f(41, 3), f(9, 3)] },
                CombineCycle { rgb: [f(37, 4), f(24, 4), f(32, 5), f(6, 3)], alpha: [f(21, 3), f(3, 3), f(18, 3), f(0, 3)] },
            ],
        }
    }
}

/// A tile descriptor (Set Tile 0x35 plus the coordinates from Set Tile Size and the loads).
#[derive(Clone, Copy, Default, Debug)]
pub struct Tile {
    pub format: u8,
    pub size: u8,
    /// row length in 64-bit TMEM words
    pub line: u16,
    /// TMEM address in 64-bit words
    pub tmem: u16,
    pub palette: u8,
    /// [s, t] axis settings
    pub clamp: [bool; 2],
    pub mirror: [bool; 2],
    pub mask: [u8; 2],
    pub shift: [u8; 2],
    /// sl, tl, sh, th (10.2)
    pub sl: u16,
    pub tl: u16,
    pub sh: u16,
    pub th: u16,
}

impl Tile {
    pub fn set(&mut self, w: u64) {
        let f = |n: u32, bits: u32| ((w >> n) & ((1u64 << bits) - 1)) as u16;
        self.format = f(53, 3) as u8;
        self.size = f(51, 2) as u8;
        self.line = f(41, 9);
        self.tmem = f(32, 9);
        self.palette = f(20, 4) as u8;
        self.clamp = [f(9, 1) != 0, f(19, 1) != 0];
        self.mirror = [f(8, 1) != 0, f(18, 1) != 0];
        self.mask = [f(4, 4) as u8, f(14, 4) as u8];
        self.shift = [f(0, 4) as u8, f(10, 4) as u8];
    }
    pub fn set_size(&mut self, w: u64) {
        let f = |n: u32| ((w >> n) & 0xFFF) as u16;
        self.sl = f(44);
        self.tl = f(32);
        self.sh = f(12);
        self.th = f(0);
    }
}

/// Where an image is in RDRAM (Set Color Image / Set Texture Image).
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Image {
    pub format: u8,
    /// 0 = 4 bits per pixel, 1 = 8, 2 = 16, 3 = 32
    pub size: u8,
    /// width in pixels
    pub width: u32,
    pub addr: u32,
}

impl Image {
    pub fn decode(w: u64) -> Image {
        Image {
            format: ((w >> 53) & 7) as u8,
            size: ((w >> 51) & 3) as u8,
            width: ((w >> 32) & 0x3FF) as u32 + 1,
            addr: (w & 0xFF_FFFF) as u32,
        }
    }
}

/// The scissor box, in quarter pixels (10.2), with the interlace bits.
#[derive(Clone, Copy, Default, Debug)]
pub struct Scissor {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub field: bool,
    pub odd: bool,
}

impl Scissor {
    pub fn decode(w: u64) -> Scissor {
        let f = |n: u32| ((w >> n) & 0xFFF) as i32;
        Scissor { x0: f(44), y0: f(32), x1: f(12), y1: f(0), field: (w >> 25) & 1 != 0, odd: (w >> 24) & 1 != 0 }
    }
}

/// Length in 64-bit words of the command with this id (n64brew Commands: a triangle
/// is 4 words plus 8 for shade, 8 for texture and 2 for depth; texture rectangles are 2).
pub fn command_words(id: u32) -> usize {
    match id {
        0x08..=0x0F => 4 + if id & 4 != 0 { 8 } else { 0 } + if id & 2 != 0 { 8 } else { 0 } + if id & 1 != 0 { 2 } else { 0 },
        0x24 | 0x25 => 2,
        _ => 1,
    }
}
