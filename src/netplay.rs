//! Netplay "own view": in split-screen multiplayer, each player sees only
//! their own part of the screen, blown up to fill the whole screen and drawn
//! again at the higher resolution (not just stretched).
//!
//! The game itself is NEVER changed. Every player's N64 runs exactly the same
//! program on exactly the same input, so their memory and CPUs stay identical
//! (`state_hash` proves it). The own view comes from a second, private RDP
//! (the "shadow") that sees every command the real RDP runs:
//!
//! - commands that draw into the screen (a color image as wide as the screen)
//!   are scaled up `scale` times in each direction: the shadow's pictures are
//!   the whole screen at that size, so pictures that overlap in memory (like
//!   GoldenEye's and Perfect Dark's depth buffers) still overlap the same
//!   way. Triangles keep their slopes; their colors, texture coordinates and
//!   depth change half as fast per pixel (for scale 2), so textures get
//!   sharper, not blurrier.
//! - the scissor box is cut down to the player's view first, so the other
//!   players' views are never drawn (only clears, which use the whole
//!   screen), and the own view is cut out of the shadow's picture.
//! - textures are copied from the real RDRAM into the shadow's memory just
//!   before the shadow loads them into its TMEM.
//! - the shadow only ever gets to READ the real RDRAM, and its interrupts and
//!   busy timing are not connected to anything, so it can't change the game.
//!
//! Which views exist (and which player is where) comes from a small patch file
//! per game in `patches/`. A layout is "on" when the game set the scissor to
//! every one of its views during the last full display list; otherwise
//! (menus, 1 player) the normal picture is shown.

use crate::cart::Cart;
use crate::n64::N64;
use crate::pif::Pad;
use crate::rdp::Rdp;
use crate::vi::Vi;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Scripted controller input for several ports
// ---------------------------------------------------------------------------

/// One scripted press: hold these buttons (and push the stick) on `port`
/// from frame `from` to frame `to`.
#[derive(Clone, Debug)]
struct Press {
    port: usize,
    bits: u16,
    x: i8,
    y: i8,
    from: u64,
    to: u64,
}

/// A controller script like "start@300,2:a@400-405,4:sdown@500-510".
/// "2:" picks controller port 2 (ports 1-4; port 1 if left out).
#[derive(Clone, Debug, Default)]
pub struct PadScript {
    presses: Vec<Press>,
}

impl PadScript {
    pub fn parse(text: &str) -> Result<PadScript, String> {
        let mut presses = Vec::new();
        for item in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let bad = || format!("can't understand \"{item}\" (try start@300, a@400-405 or 2:a@400)");
            let (port, rest) = match item.split_once(':') {
                Some((p, rest)) => {
                    let p: usize = p.parse().map_err(|_| bad())?;
                    if !(1..=4).contains(&p) {
                        return Err(bad());
                    }
                    (p - 1, rest)
                }
                None => (0, item),
            };
            let (name, when) = rest.split_once('@').ok_or_else(bad)?;
            let (bits, x, y): (u16, i8, i8) = match name.to_ascii_lowercase().as_str() {
                "a" => (0x8000, 0, 0),
                "b" => (0x4000, 0, 0),
                "z" => (0x2000, 0, 0),
                "start" => (0x1000, 0, 0),
                "up" => (0x0800, 0, 0),
                "down" => (0x0400, 0, 0),
                "left" => (0x0200, 0, 0),
                "right" => (0x0100, 0, 0),
                "l" => (0x0020, 0, 0),
                "r" => (0x0010, 0, 0),
                "cu" => (0x0008, 0, 0),
                "cd" => (0x0004, 0, 0),
                "cl" => (0x0002, 0, 0),
                "cr" => (0x0001, 0, 0),
                "sup" => (0, 0, 80),
                "sdown" => (0, 0, -80),
                "sleft" => (0, -80, 0),
                "sright" => (0, 80, 0),
                _ => return Err(bad()),
            };
            let (from, to) = match when.split_once('-') {
                Some((a, b)) => (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?),
                None => {
                    let f: u64 = when.parse().map_err(|_| bad())?;
                    (f, f + 3) // a quick tap: held for 4 frames
                }
            };
            presses.push(Press { port, bits, x, y, from, to });
        }
        Ok(PadScript { presses })
    }

    /// Set all 4 controllers to what the script holds on frame `frame`.
    pub fn apply(&self, frame: u64, pads: &mut [Pad; 4]) {
        for (port, pad) in pads.iter_mut().enumerate() {
            let (mut buttons, mut x, mut y) = (0u16, 0i8, 0i8);
            for p in self.presses.iter().filter(|p| p.port == port && frame >= p.from && frame <= p.to) {
                buttons |= p.bits;
                x = x.saturating_add(p.x);
                y = y.saturating_add(p.y);
            }
            pad.buttons = buttons;
            pad.x = x;
            pad.y = y;
        }
    }
}

// ---------------------------------------------------------------------------
// The whole machine's state, hashed
// ---------------------------------------------------------------------------

/// A hash of everything that makes up the game's state: all of RDRAM, the
/// CPU's registers (integer, FPU, HI/LO, PC, cycle count), the RSP's memory
/// and registers, the RDP's registers and TMEM, and the bus clock. Two
/// machines that are in step give the same hash every frame.
pub fn state_hash(n64: &N64) -> u64 {
    let mut h = Hasher::default();
    h.bytes(&n64.bus.rdram);
    let c = &n64.cpu;
    h.words(&c.gpr);
    h.words(&c.fpu.regs);
    h.words(&[c.hi, c.lo, c.pc, c.next_pc, c.cycles, c.fpu.fcsr as u64]);
    let r = &n64.bus.rsp;
    h.bytes(&r.mem[..]);
    h.words(&r.gpr.map(|v| v as u64));
    h.words(&[r.pc as u64, r.cycles]);
    for v in &r.vu.vr {
        h.words(&v.map(|x| x as u64));
    }
    let d = &n64.bus.rdp;
    h.words(&[d.start as u64, d.end as u64, d.current as u64, d.status_value() as u64, d.clock as u64]);
    h.bytes(&d.tmem()[..]);
    h.words(&[n64.bus.now, n64.bus.vi.frames, n64.bus.vi.origin as u64]);
    h.0
}

/// A quick 64-bit hash (8 bytes at a time).
struct Hasher(u64);

impl Default for Hasher {
    fn default() -> Self {
        Hasher(0xCBF2_9CE4_8422_2325)
    }
}

impl Hasher {
    #[inline]
    fn word(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x5170_9A3D_1F23_5B6B);
    }
    fn words(&mut self, ws: &[u64]) {
        for &w in ws {
            self.word(w);
        }
    }
    fn bytes(&mut self, b: &[u8]) {
        let mut chunks = b.chunks_exact(8);
        for c in &mut chunks {
            self.word(u64::from_le_bytes(c.try_into().unwrap()));
        }
        for &x in chunks.remainder() {
            self.word(x as u64);
        }
        self.word(b.len() as u64);
    }
}

// ---------------------------------------------------------------------------
// Patch files
// ---------------------------------------------------------------------------

/// A rectangle in framebuffer pixels; x1 and y1 are just past the edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    pub fn w(&self) -> i32 {
        self.x1 - self.x0
    }
    pub fn h(&self) -> i32 {
        self.y1 - self.y0
    }
}

/// One split-screen layout: the view of each player, player 1 first.
#[derive(Clone, Debug)]
pub struct Layout {
    pub name: String,
    pub views: Vec<Rect>,
    /// How many times bigger the own view is drawn (2 = twice as wide and tall).
    pub scale: i32,
}

/// What the own-view renderer needs to know about one game.
#[derive(Clone, Debug)]
pub struct Patch {
    pub name: String,
    /// The 4-letter game code from the ROM header (like NGEE).
    pub code: String,
    /// The ROM header's two checksums, to be sure it's the right version.
    pub crc: (u32, u32),
    /// The size of the game's screen framebuffer.
    pub screen: (i32, i32),
    pub layouts: Vec<Layout>,
}

/// The patch files that come with nus0 (see `Patch::parse` for the format).
const BUILTIN: &[&str] = &[
    include_str!("../patches/goldeneye_usa.txt"),
    include_str!("../patches/perfect_dark_usa.txt"),
];

impl Patch {
    /// Read a patch file. Format, one setting per line (# starts a comment):
    ///
    /// ```text
    /// name   = GoldenEye 007 (USA)
    /// code   = NGEE
    /// crc    = DCBC50D1 09FD1AA3
    /// screen = 320 240
    /// layout = 4 players, scale 2: 0 0 160 120 | 160 0 320 120 | ...
    /// ```
    ///
    /// Each layout lists each player's view (x0 y0 x1 y1, framebuffer pixels,
    /// x1/y1 not included) in player order: exactly the scissor box the game
    /// sets when it draws that player's view.
    pub fn parse(text: &str) -> Result<Patch, String> {
        let mut p = Patch { name: String::new(), code: String::new(), crc: (0, 0), screen: (0, 0), layouts: Vec::new() };
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap().trim();
            if line.is_empty() {
                continue;
            }
            let bad = |what: &str| format!("line {}: {what}", n + 1);
            let (key, val) = line.split_once('=').ok_or_else(|| bad("expected key = value"))?;
            let val = val.trim();
            let nums = |s: &str| -> Result<Vec<i64>, String> {
                s.split_whitespace().map(|x| x.parse::<i64>().map_err(|_| bad("bad number"))).collect()
            };
            match key.trim() {
                "name" => p.name = val.to_string(),
                "code" => p.code = val.to_string(),
                "crc" => {
                    let v: Vec<u32> = val
                        .split_whitespace()
                        .map(|x| u32::from_str_radix(x, 16).map_err(|_| bad("bad crc")))
                        .collect::<Result<_, _>>()?;
                    if v.len() != 2 {
                        return Err(bad("crc needs two hex numbers"));
                    }
                    p.crc = (v[0], v[1]);
                }
                "screen" => {
                    let v = nums(val)?;
                    if v.len() != 2 {
                        return Err(bad("screen needs width and height"));
                    }
                    p.screen = (v[0] as i32, v[1] as i32);
                }
                "layout" => {
                    let (head, rects) = val.split_once(':').ok_or_else(|| bad("layout needs name: rects"))?;
                    let mut scale = 2;
                    let mut name = head.trim().to_string();
                    if let Some((nm, sc)) = head.split_once(", scale") {
                        name = nm.trim().to_string();
                        scale = sc.trim().parse().map_err(|_| bad("bad scale"))?;
                    }
                    let mut views = Vec::new();
                    for r in rects.split('|') {
                        let v = nums(r)?;
                        if v.len() != 4 || v[2] <= v[0] || v[3] <= v[1] {
                            return Err(bad("a view is x0 y0 x1 y1"));
                        }
                        views.push(Rect { x0: v[0] as i32, y0: v[1] as i32, x1: v[2] as i32, y1: v[3] as i32 });
                    }
                    if !(1..=8).contains(&scale) {
                        return Err(bad("scale must be 1-8"));
                    }
                    // The RDP's coordinates and image width stop at 1024 pixels.
                    if p.screen.0 * scale > 1024 || p.screen.1 * scale > 1024 {
                        return Err(bad("screen x scale must fit in 1024x1024 (put screen first)"));
                    }
                    p.layouts.push(Layout { name, views, scale });
                }
                _ => return Err(bad("unknown setting")),
            }
        }
        if p.code.is_empty() || p.screen.0 <= 0 || p.layouts.is_empty() {
            return Err("a patch needs code, screen and at least one layout".into());
        }
        Ok(p)
    }

    /// The built-in patch for this cartridge, if there is one.
    pub fn for_cart(cart: &Cart) -> Option<Patch> {
        let rom = &cart.rom;
        if rom.len() < 0x18 {
            return None;
        }
        let crc = (
            u32::from_be_bytes(rom[0x10..0x14].try_into().unwrap()),
            u32::from_be_bytes(rom[0x14..0x18].try_into().unwrap()),
        );
        BUILTIN.iter().map(|t| Patch::parse(t).expect("built-in patch file")).find(|p| p.code == cart.code && p.crc == crc)
    }
}

// ---------------------------------------------------------------------------
// The shadow renderer
// ---------------------------------------------------------------------------

/// Where the shadow keeps its own pictures (above any real RDRAM).
const SHADOW_BASE: u32 = 0x80_0000;
const SHADOW_MEM: usize = 0x100_0000;

/// A screen-sized picture the game draws into (as a color image).
#[derive(Clone, Debug)]
struct Base {
    real: u32,
    /// The display list count when the game last started drawing into it.
    pass: u64,
    /// The own view was on for that whole pass (so the picture is complete).
    pass_ok: bool,
}

/// A stretch of the game's memory holding screen-wide pictures (framebuffers,
/// depth buffers) and its big copy in the shadow's memory. Games point
/// different buffers at overlapping memory (GoldenEye's 4-player depth buffer
/// is used from two addresses 120 rows apart), so the copy keeps the real
/// layout: N rows further on in real memory is N * scale rows further on in
/// the shadow, and both addresses see the same pixels.
#[derive(Clone, Debug)]
struct Group {
    real: u32,
    /// Bytes per pixel (2 or 4).
    bpp: u32,
    /// Where the row at `real` starts in the shadow's memory.
    origin: u32,
}

/// How many real rows a group reaches before and after its first address.
const ROWS_BEFORE: i64 = 240;
const ROWS_AFTER: i64 = 480;

pub struct Shadow {
    rdp: Rdp,
    mem: Vec<u8>,
    patch: Patch,
    player: usize,
    /// The layout in use (index into patch.layouts), if any.
    active: Option<usize>,
    /// For each layout and view: the display list count when the game last set
    /// the scissor to that view (None = not yet).
    seen: Vec<Vec<Option<u64>>>,
    /// How many display lists (SYNC_FULLs) have finished.
    syncs: u64,
    bases: Vec<Base>,
    /// The memory groups for the layout in use (made again when it changes).
    groups: Vec<Group>,
    next_free: u32,
    /// The game is drawing into a screen-wide picture (and the view is on).
    target: bool,
    /// The game's own last words for the commands we change or replay.
    color_word: u64,
    z_word: u64,
    scissor_word: u64,
    other_word: u64,
    combine_word: u64,
    blend_word: u64,
    /// The game's scissor and the player's view have nothing in common.
    scissor_empty: bool,
    /// Drawing commands left out because they couldn't be scaled (too far off-screen).
    pub skipped: u64,
}

/// Start the own-view renderer for `player` (0-3) on this machine. Returns
/// the shadow, to get pictures from.
pub fn attach(n64: &mut N64, patch: Patch, player: usize) -> Arc<Mutex<Shadow>> {
    let shadow = Arc::new(Mutex::new(Shadow::new(patch, player)));
    let s = shadow.clone();
    // Several shadows can watch one machine (one per player, for tests):
    // each new one is added after the ones already there.
    let mut before = n64.bus.rdp.tap.take();
    n64.bus.rdp.tap = Some(Box::new(move |cmd: &[u64], rdram: &[u8]| {
        if let Some(t) = before.as_mut() {
            t(cmd, rdram);
        }
        s.lock().unwrap().feed(cmd, rdram)
    }));
    shadow
}

/// What to show this player: their own view when it's on, otherwise the
/// normal VI picture. (width, height, RGB bytes)
pub fn present(n64: &N64, shadow: Option<&Arc<Mutex<Shadow>>>) -> (usize, usize, Vec<u8>) {
    if let Some(s) = shadow {
        if let Some(p) = s.lock().unwrap().picture(&n64.bus.vi) {
            return p;
        }
    }
    let (w, h, rgb) = n64.bus.vi.framebuffer_rgb(&n64.bus.rdram);
    (w as usize, h as usize, rgb)
}

#[inline]
fn sext(v: i64, bits: u32) -> i64 {
    let s = 64 - bits;
    (v << s) >> s
}

/// Read an attribute split into a 16-bit integer word and a 16-bit fraction word.
fn get_attr(c: &[u64], iw: usize, fw: usize, k: usize) -> i64 {
    let sh = 48 - 16 * k as u32;
    let i = (c[iw] >> sh) & 0xFFFF;
    let f = (c[fw] >> sh) & 0xFFFF;
    ((i << 16) | f) as u32 as i32 as i64
}

fn put_attr(c: &mut [u64], iw: usize, fw: usize, k: usize, v: i64) {
    let sh = 48 - 16 * k as u32;
    let v = v.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32 as u64;
    c[iw] = (c[iw] & !(0xFFFF << sh)) | ((v >> 16) & 0xFFFF) << sh;
    c[fw] = (c[fw] & !(0xFFFF << sh)) | (v & 0xFFFF) << sh;
}

/// Replace `count` bits at `shift` in `w`.
#[inline]
fn set_bits(w: u64, shift: u32, count: u32, v: i64) -> u64 {
    let m = ((1u64 << count) - 1) << shift;
    (w & !m) | (((v as u64) << shift) & m)
}

impl Shadow {
    pub fn new(patch: Patch, player: usize) -> Shadow {
        let mut rdp = Rdp::new();
        rdp.log = false;
        let seen = patch.layouts.iter().map(|l| vec![None; l.views.len()]).collect();
        Shadow {
            rdp,
            mem: vec![0; SHADOW_MEM],
            patch,
            player,
            active: None,
            seen,
            syncs: 0,
            bases: Vec::new(),
            groups: Vec::new(),
            next_free: SHADOW_BASE,
            target: false,
            color_word: 0,
            z_word: 0,
            scissor_word: 0,
            other_word: 0,
            combine_word: 0,
            blend_word: 0,
            scissor_empty: true,
            skipped: 0,
        }
    }

    /// The layout in use, if any.
    pub fn active_layout(&self) -> Option<&Layout> {
        self.active.map(|i| &self.patch.layouts[i])
    }

    /// This player's view and scale in the layout in use.
    fn view(&self) -> Option<(Rect, i64)> {
        let l = self.active_layout()?;
        let r = *l.views.get(self.player)?;
        Some((r, l.scale as i64))
    }

    /// Row length of the shadow's pictures, in pixels: the whole screen's
    /// width, scaled. (Only the player's view gets drawn into it, but fills
    /// cover all of it: see `draw`.)
    fn pitch(&self) -> Option<i64> {
        let (_, s) = self.view()?;
        Some(self.patch.screen.0 as i64 * s)
    }

    /// Where a real screen-wide picture at `real` is in the shadow's memory,
    /// if it can be (made on first use). `bpp` = bytes per pixel.
    fn map(&mut self, real: u32, bpp: u32) -> Option<u32> {
        if let Some(a) = self.lookup(real, bpp) {
            return Some(a);
        }
        let (_, s) = self.view()?;
        let pitch = self.pitch()?;
        let shadow_row = (s * pitch * bpp as i64) as u32;
        let bytes = ((ROWS_BEFORE + ROWS_AFTER) as u32 * shadow_row + 63) & !63;
        if self.next_free as usize + bytes as usize > SHADOW_MEM {
            return None;
        }
        let origin = self.next_free + ROWS_BEFORE as u32 * shadow_row;
        self.next_free += bytes;
        self.groups.push(Group { real, bpp, origin });
        Some(origin)
    }

    /// `map` without making anything new.
    fn lookup(&self, real: u32, bpp: u32) -> Option<u32> {
        let (_, s) = self.view()?;
        let pitch = self.pitch()?;
        let row = (self.patch.screen.0 as u32 * bpp) as i64;
        self.groups.iter().filter(|g| g.bpp == bpp).find_map(|g| {
            let d = real as i64 - g.real as i64;
            let rows = d.div_euclid(row);
            (d.rem_euclid(row) == 0 && (-ROWS_BEFORE..ROWS_AFTER).contains(&rows))
                .then(|| (g.origin as i64 + rows * s * pitch * bpp as i64) as u32)
        })
    }

    fn exec(&mut self, cmd: &[u64]) {
        self.rdp.execute(cmd, &mut self.mem);
    }

    /// See one command the real RDP just ran.
    pub fn feed(&mut self, cmd: &[u64], rdram: &[u8]) {
        let w = cmd[0];
        let op = (w >> 56) as u32 & 0x3F;
        match op {
            0x3F => {
                self.color_word = w;
                self.set_color_image();
            }
            0x3E => {
                self.z_word = w;
                self.set_z_image();
            }
            0x2D => {
                self.scissor_word = w;
                self.note_scissor();
                self.set_scissor();
            }
            0x2F => {
                self.other_word = w;
                self.exec(cmd);
            }
            0x3C => {
                self.combine_word = w;
                self.exec(cmd);
            }
            0x39 => {
                self.blend_word = w;
                self.exec(cmd);
            }
            0x29 => {
                self.exec(cmd);
                self.syncs += 1;
                self.pick_layout();
            }
            0x30 | 0x33 | 0x34 => {
                self.copy_texture(op, w, rdram);
                self.exec(cmd);
            }
            0x08..=0x0F | 0x24 | 0x25 => {
                if self.drawing() {
                    self.draw(op, cmd);
                }
            }
            0x36 => {
                // Fill-mode rectangles (clearing the screen or a depth buffer)
                // are cheap, so they fill everywhere the game's scissor
                // allows, not just the player's view. That keeps the shadow's
                // memory a true (bigger) copy of the real one there, which
                // matters when a game clears memory through one address and
                // uses it through another (GoldenEye clears its 4-player depth
                // buffer 120 rows away from where the bottom views use it).
                let fill = (self.other_word >> 52) & 3 == 3;
                if fill && self.active.is_some() && self.target {
                    let (xh, yh, xl, yl) = self.real_scissor();
                    let s = self.view().unwrap().1;
                    self.exec_scissor(xh, yh, xl, yl, s);
                    self.draw(op, cmd);
                    self.set_scissor();
                } else if self.drawing() {
                    self.draw(op, cmd);
                }
            }
            _ => self.exec(cmd),
        }
    }

    fn drawing(&self) -> bool {
        self.active.is_some() && self.target && !self.scissor_empty
    }

    fn set_color_image(&mut self) {
        let w = self.color_word;
        let size = ((w >> 51) & 3) as u32;
        let width = ((w >> 32) & 0x3FF) as i32 + 1;
        let addr = (w & 0xFF_FFFF) as u32;
        self.target = false;
        if width != self.patch.screen.0 || size < 2 {
            return; // somewhere off-screen: the real RDP already drew it
        }
        let i = match self.bases.iter().position(|b| b.real == addr) {
            Some(i) => i,
            None => {
                self.bases.push(Base { real: addr, pass: u64::MAX, pass_ok: false });
                self.bases.len() - 1
            }
        };
        if self.bases[i].pass != self.syncs {
            self.bases[i].pass = self.syncs;
            self.bases[i].pass_ok = self.active.is_some();
        }
        let bpp = if size == 3 { 4 } else { 2 };
        let (Some(shadow), Some(pitch)) = (self.map(addr, bpp), self.pitch()) else { return };
        self.target = true;
        let mut nw = set_bits(w, 32, 10, pitch - 1);
        nw = set_bits(nw, 0, 26, shadow as i64);
        self.exec(&[nw]);
    }

    fn set_z_image(&mut self) {
        let addr = (self.z_word & 0xFF_FFFF) as u32;
        if let Some(shadow) = self.map(addr, 2) {
            let nw = set_bits(self.z_word, 0, 26, shadow as i64);
            self.exec(&[nw]);
        }
    }

    /// The game's scissor box, in quarter pixels: (xh, yh, xl, yl).
    fn real_scissor(&self) -> (i64, i64, i64, i64) {
        let w = self.scissor_word;
        let f = |n: u32| ((w >> n) & 0xFFF) as i64;
        (f(44), f(32), f(12), f(0))
    }

    fn note_scissor(&mut self) {
        // Only scissors for the screen count (not for off-screen pictures).
        let w = self.color_word;
        if ((w >> 32) & 0x3FF) as i32 + 1 != self.patch.screen.0 {
            return;
        }
        let (xh, yh, xl, yl) = self.real_scissor();
        let r = Rect { x0: (xh >> 2) as i32, y0: (yh >> 2) as i32, x1: (xl >> 2) as i32, y1: (yl >> 2) as i32 };
        for (l, layout) in self.patch.layouts.iter().enumerate() {
            for (v, view) in layout.views.iter().enumerate() {
                if *view == r {
                    self.seen[l][v] = Some(self.syncs);
                }
            }
        }
    }

    fn set_scissor(&mut self) {
        let Some((view, s)) = self.view() else {
            self.scissor_empty = true;
            return;
        };
        let (xh, yh, xl, yl) = self.real_scissor();
        let (vx0, vy0, vx1, vy1) = (view.x0 as i64 * 4, view.y0 as i64 * 4, view.x1 as i64 * 4, view.y1 as i64 * 4);
        let (x0, y0, x1, y1) = (xh.max(vx0), yh.max(vy0), xl.min(vx1), yl.min(vy1));
        self.scissor_empty = x1 <= x0 || y1 <= y0;
        if !self.scissor_empty {
            self.exec_scissor(x0, y0, x1, y1, s);
        }
    }

    /// Give the shadow a scissor box (real quarter pixels), scaled.
    fn exec_scissor(&mut self, x0: i64, y0: i64, x1: i64, y1: i64, s: i64) {
        let t = |v: i64| (s * v).clamp(0, 0xFFF);
        let mut w = self.scissor_word;
        w = set_bits(w, 44, 12, t(x0));
        w = set_bits(w, 32, 12, t(y0));
        w = set_bits(w, 12, 12, t(x1));
        w = set_bits(w, 0, 12, t(y1));
        self.exec(&[w]);
    }

    /// At the end of each display list: is a split-screen layout on? It is if
    /// the game set the scissor to every one of its views during this display
    /// list or the one before. The biggest such layout wins.
    fn pick_layout(&mut self) {
        let now = self.syncs;
        let mut best: Option<usize> = None;
        for (l, seen) in self.seen.iter().enumerate() {
            let all = seen.iter().all(|s| matches!(s, Some(n) if n + 2 >= now));
            if all && self.player < seen.len() && best.is_none_or(|b| self.patch.layouts[b].views.len() < seen.len()) {
                best = Some(l);
            }
        }
        if best != self.active {
            self.active = best;
            // The shadow's pictures change size: start them again.
            self.groups.clear();
            self.next_free = SHADOW_BASE;
            // Re-send the game's current settings with the new view.
            self.set_color_image();
            self.set_z_image();
            self.set_scissor();
        }
    }

    /// Copy the part of real RDRAM a texture load is about to read into the
    /// shadow's memory (at the same address).
    fn copy_texture(&mut self, op: u32, w: u64, rdram: &[u8]) {
        let ti = self.rdp.tex_image;
        let bits_per = 4u64 << ti.size;
        let row = (ti.width as u64 * bits_per).div_ceil(8);
        let f = |n: u32| (w >> n) & 0xFFF;
        let addr = ti.addr as u64;
        let (start, end) = if op == 0x33 {
            // LOAD_BLOCK: one long row of texels from (sl, tl), sh+1 - sl of them.
            let (sl, tl, sh) = (f(44), f(32), f(12));
            let start = addr + tl * row + (sl * bits_per) / 8;
            (start, start + ((sh + 1).saturating_sub(sl) * bits_per).div_ceil(8))
        } else {
            // LOAD_TILE / LOAD_TLUT: rows tl..th (10.2 fixed point).
            let (tl, th, sh) = (f(32) >> 2, f(0) >> 2, f(12) >> 2);
            (addr + tl * row, addr + (th + 1) * row + ((sh + 1) * bits_per).div_ceil(8))
        };
        let n = rdram.len().min(SHADOW_BASE as usize) as u64;
        let start = start.saturating_sub(64).min(n) as usize;
        let end = (end + 64).min(n) as usize;
        if start < end {
            self.mem[start..end].copy_from_slice(&rdram[start..end]);
        }
    }

    /// Draw a triangle or rectangle, moved and scaled into this player's view.
    fn draw(&mut self, op: u32, cmd: &[u64]) {
        let Some((_, s)) = self.view() else { return };
        // The shadow's pictures are the whole screen, scaled: nothing moves.
        let (ox, oy) = (0, 0);
        match op {
            0x08..=0x0F => match scale_triangle(cmd, ox, oy, s) {
                Some(c) => self.exec(&c),
                None => self.skipped += 1,
            },
            0x24 | 0x25 => {
                let copy = (self.other_word >> 52) & 3 == 2;
                let Some(c) = scale_tex_rect(cmd, op == 0x25, copy, ox, oy, s) else { return };
                if copy {
                    // Copy mode can't scale: draw it in 1-cycle mode with
                    // point sampling and nothing but the texel, which gives the
                    // same pixels, each one s x s.
                    let om = self.other_word;
                    let mut nom = 0x2Fu64 << 56;
                    nom |= om & ((1 << 47) | (1 << 46)); // TLUT on, TLUT type
                    nom |= 3 << 42; // texture filter on (no YUV conversion)
                    nom |= 3 << 38 | 3 << 36; // no dithering
                    nom |= om & 1; // alpha compare
                    // TEXEL0 for color and alpha, both cycles.
                    let comb: u64 = (0x3C << 56)
                        | 15 << 52
                        | 31 << 47
                        | 7 << 44
                        | 7 << 41
                        | 15 << 37
                        | 31 << 32
                        | 15 << 28
                        | 15 << 24
                        | 7 << 21
                        | 7 << 18
                        | 1 << 15
                        | 7 << 12
                        | 1 << 9
                        | 1 << 6
                        | 7 << 3
                        | 1;
                    self.exec(&[nom]);
                    self.exec(&[comb]);
                    // Copy mode's alpha compare keeps texels whose alpha bit is set.
                    self.exec(&[(0x39u64 << 56) | 1]);
                    self.exec(&c);
                    let (om, cb, bl) = (self.other_word, self.combine_word, self.blend_word);
                    self.exec(&[om]);
                    self.exec(&[cb]);
                    self.exec(&[bl]);
                } else {
                    self.exec(&c);
                }
            }
            _ => {
                let fill = (self.other_word >> 52) & 3 == 3;
                if let Some(c) = scale_fill_rect(cmd[0], fill, ox, oy, s) {
                    self.exec(&[c]);
                }
            }
        }
    }

    /// The screen picture the VI is showing (it may start a little way into
    /// it: Perfect Dark's starts one row down).
    fn shown(&self, vi: &Vi) -> Option<&Base> {
        let origin = vi.origin & 0xFF_FFFF;
        let bpp = if vi.ctrl & 3 == 3 { 4 } else { 2 };
        let (sw, sh) = (self.patch.screen.0 as u32, self.patch.screen.1 as u32);
        self.bases.iter().find(|b| origin >= b.real && origin < b.real + sw * sh * bpp)
    }

    /// Where in RDRAM the screen picture the VI is showing starts (its top
    /// left pixel, where the views' coordinates count from).
    pub fn shown_start(&self, vi: &Vi) -> Option<u32> {
        self.shown(vi).map(|b| b.real)
    }

    /// The own-view picture for what the VI is showing right now, or None
    /// when no split-screen layout is on (then show the normal picture).
    pub fn picture(&self, vi: &Vi) -> Option<(usize, usize, Vec<u8>)> {
        let (view, s) = self.view()?;
        let bpp = if vi.ctrl & 3 == 3 { 4 } else { 2 };
        let b = self.shown(vi)?;
        if !b.pass_ok {
            return None;
        }
        let pitch = self.pitch()? as usize;
        let (x0, y0) = ((view.x0 as i64 * s) as usize, (view.y0 as i64 * s) as usize);
        let start = self.lookup(b.real, bpp)? as usize + (y0 * pitch + x0) * bpp as usize;
        let (w, h) = ((view.w() as i64 * s) as usize, (view.h() as i64 * s) as usize);
        let mut out = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let a = start + (y * pitch + x) * bpp as usize;
                if bpp == 4 {
                    out.extend_from_slice(&self.mem[a..a + 3]);
                } else {
                    let p = u16::from_be_bytes([self.mem[a], self.mem[a + 1]]);
                    let c5 = |v: u16| {
                        let v = (v & 31) as u8;
                        (v << 3) | (v >> 2)
                    };
                    out.extend_from_slice(&[c5(p >> 11), c5(p >> 6), c5(p >> 1)]);
                }
            }
        }
        Some((w, h, out))
    }
}

/// Move a triangle command by (-ox, -oy) pixels and scale it by `s`.
/// None if it would land too far off-screen for the command's number ranges.
pub fn scale_triangle(cmd: &[u64], ox: i64, oy: i64, s: i64) -> Option<Vec<u64>> {
    let mut c = cmd.to_vec();
    let w0 = c[0];
    let op = (w0 >> 56) & 0x3F;
    let y = |n: u32| sext(((w0 >> n) & 0x3FFF) as i64, 14);
    let (yl, ym, yh) = (y(32), y(16), y(0));
    let ty = |v: i64| s * (v - oy * 4);
    let (yl2, ym2, yh2) = (ty(yl), ty(ym), ty(yh));
    let fits14 = |v: i64| (-0x2000..0x2000).contains(&v);
    if !fits14(yl2) || !fits14(ym2) || !fits14(yh2) {
        return None;
    }
    let mut nw = set_bits(w0, 32, 14, yl2);
    nw = set_bits(nw, 16, 14, ym2);
    nw = set_bits(nw, 0, 14, yh2);
    c[0] = nw;
    // The edges' x: XH and XM are at the top of yh's row, XL at ym exactly.
    // The scaled top row can be a few rows below `s` times the old one.
    let delta = (yh2 >> 2) - s * ((yh >> 2) - oy);
    let x = |w: u64| sext((w >> 32) as i64, 28);
    let slope = |w: u64| sext((w & 0xFFFF_FFFF) as i64, 30);
    let tx = |v: i64| s * (v - (ox << 16));
    let xl2 = tx(x(c[1]));
    let xh2 = tx(x(c[2])) + delta * slope(c[2]);
    let xm2 = tx(x(c[3])) + delta * slope(c[3]);
    let fits28 = |v: i64| (-(1 << 27)..(1 << 27)).contains(&v);
    if !fits28(xl2) || !fits28(xh2) || !fits28(xm2) {
        return None;
    }
    c[1] = set_bits(c[1], 32, 32, xl2);
    c[2] = set_bits(c[2], 32, 32, xh2);
    c[3] = set_bits(c[3], 32, 32, xm2);
    // Attributes: the start value moves along the major edge by `delta` rows
    // (each row now 1/s of an old one); every rate of change is divided by s.
    let scale_block = |c: &mut [u64], n: usize| {
        for k in 0..n {
            let base = get_attr(c, 0, 2, k);
            let dx = get_attr(c, 1, 3, k);
            let de = get_attr(c, 4, 6, k);
            let dy = get_attr(c, 5, 7, k);
            put_attr(c, 0, 2, k, base + (delta * de).div_euclid(s));
            put_attr(c, 1, 3, k, dx.div_euclid(s));
            put_attr(c, 4, 6, k, de.div_euclid(s));
            put_attr(c, 5, 7, k, dy.div_euclid(s));
        }
    };
    let mut i = 4;
    if op & 4 != 0 {
        scale_block(&mut c[i..i + 8], 4);
        i += 8;
    }
    if op & 2 != 0 {
        scale_block(&mut c[i..i + 8], 3);
        i += 8;
    }
    if op & 1 != 0 {
        let z = (c[i] >> 32) as i32 as i64;
        let dzdx = c[i] as i32 as i64;
        let dzde = (c[i + 1] >> 32) as i32 as i64;
        let dzdy = c[i + 1] as i32 as i64;
        let cl = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32 as u64;
        c[i] = cl(z + (delta * dzde).div_euclid(s)) << 32 | cl(dzdx.div_euclid(s));
        c[i + 1] = cl(dzde.div_euclid(s)) << 32 | cl(dzdy.div_euclid(s));
    }
    Some(c)
}

/// Move and scale a TEXTURE_RECTANGLE (flip = 0x25). Copy-mode rectangles come
/// back as the same picture for 1-cycle mode (right column and bottom row
/// included, one texel per pixel). None if nothing of it is left on-screen.
pub fn scale_tex_rect(cmd: &[u64], flip: bool, copy: bool, ox: i64, oy: i64, s: i64) -> Option<Vec<u64>> {
    let (w0, w1) = (cmd[0], cmd[1]);
    let f = |n: u32| ((w0 >> n) & 0xFFF) as i64;
    let (mut xl, mut yl, xh, yh) = (f(44), f(32), f(12), f(0));
    let h16 = |n: u32| ((w1 >> n) & 0xFFFF) as u16 as i16 as i64;
    let (mut sv, mut tv, mut dsdx, dtdy) = (h16(48), h16(32), h16(16), h16(0));
    if copy {
        xl = ((xl >> 2) + 1) << 2;
        yl = ((yl >> 2) + 1) << 2;
        dsdx /= 4; // copy mode's dsdx is for 4 pixels at a time
    }
    let (dsdx2, dtdy2) = (dsdx.div_euclid(s), dtdy.div_euclid(s));
    let mut x0 = s * (xh - ox * 4);
    let mut y0 = s * (yh - oy * 4);
    let x1 = (s * (xl - ox * 4)).min(0xFFF);
    let y1 = (s * (yl - oy * 4)).min(0xFFF);
    // Across goes with s (t when flipped), down with t (s when flipped); the
    // amounts are s10.5 texels and s5.10 texels per pixel.
    let (across, down): (&mut i64, &mut i64) = if flip { (&mut tv, &mut sv) } else { (&mut sv, &mut tv) };
    let (d_across, d_down) = if flip { (dtdy2, dsdx2) } else { (dsdx2, dtdy2) };
    // The scaled top row can be a few rows below `s` times the old one.
    let delta = (y0 >> 2) - s * ((yh >> 2) - oy);
    *down += delta * d_down / 32;
    if x0 < 0 {
        *across += -x0 * d_across / 128;
        x0 = 0;
    }
    if y0 < 0 {
        *down += -y0 * d_down / 128;
        y0 = 0;
    }
    if x1 <= x0 || y1 <= y0 || x0 > 0xFFF || y0 > 0xFFF {
        return None;
    }
    let mut n0 = set_bits(w0, 44, 12, x1);
    n0 = set_bits(n0, 32, 12, y1);
    n0 = set_bits(n0, 12, 12, x0);
    n0 = set_bits(n0, 0, 12, y0);
    let mut n1 = set_bits(w1, 48, 16, sv);
    n1 = set_bits(n1, 32, 16, tv);
    n1 = set_bits(n1, 16, 16, dsdx2);
    n1 = set_bits(n1, 0, 16, dtdy2);
    Some(vec![n0, n1])
}

/// Move and scale a FILL_RECTANGLE. In fill mode the right column and bottom
/// row are included, so the scaled one ends on the last pixel of the scaled
/// last row and column.
pub fn scale_fill_rect(w: u64, fill: bool, ox: i64, oy: i64, s: i64) -> Option<u64> {
    let f = |n: u32| ((w >> n) & 0xFFF) as i64;
    let (xl, yl, xh, yh) = (f(44), f(32), f(12), f(0));
    let x0 = (s * (xh - ox * 4)).max(0);
    let y0 = (s * (yh - oy * 4)).max(0);
    let (x1, y1) = if fill {
        (s * ((((xl >> 2) + 1) << 2) - ox * 4) - 4, s * ((((yl >> 2) + 1) << 2) - oy * 4) - 4)
    } else {
        (s * (xl - ox * 4), s * (yl - oy * 4))
    };
    let (x1, y1) = (x1.min(0xFFF), y1.min(0xFFF));
    if x1 < x0 || y1 < y0 || x0 > 0xFFF || y0 > 0xFFF {
        return None;
    }
    let mut n = set_bits(w, 44, 12, x1);
    n = set_bits(n, 32, 12, y1);
    n = set_bits(n, 12, 12, x0);
    n = set_bits(n, 0, 12, y0);
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: i64 = 320;

    /// 1-cycle, no dithering, blender passes the pixel through.
    const OTHER_1CYCLE: u64 = (0x2F << 56) | 3 << 38 | 3 << 36;
    /// The combiner gives the shade color (or the texel, with `add` = 1).
    fn combine(add: u64) -> u64 {
        (0x3C << 56)
            | 15 << 52
            | 31 << 47
            | 7 << 44
            | 7 << 41
            | 15 << 37
            | 31 << 32
            | 15 << 28
            | 15 << 24
            | 7 << 21
            | 7 << 18
            | add << 15
            | 7 << 12
            | add << 9
            | add << 6
            | 7 << 3
            | add
    }

    /// A 32-bit color image `width` wide at 0x100000, scissor over all of it.
    fn setup(rdp: &mut Rdp, ram: &mut Vec<u8>, width: i64, height: i64) {
        rdp.log = false;
        rdp.execute(&[(0x3F << 56) | 3 << 51 | ((width - 1) as u64) << 32 | 0x10_0000], ram);
        rdp.execute(&[(0x2D << 56) | ((width * 4) as u64) << 12 | (height * 4) as u64], ram);
    }

    fn px(ram: &[u8], width: i64, x: i64, y: i64) -> [u8; 3] {
        let a = 0x10_0000 + ((y * width + x) * 4) as usize;
        [ram[a], ram[a + 1], ram[a + 2]]
    }

    /// Triangle setup the way the RSP microcode does it, for vertices (x, y)
    /// with an RGBA color each. Returns a shaded triangle command (0x0C).
    fn shaded_triangle(v: [(f64, f64, [f64; 4]); 3]) -> Vec<u64> {
        let mut v = v;
        v.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        let [(x0, y0, c0), (x1, y1, c1), (x2, y2, c2)] = v;
        let fx = |f: f64| (f * 65536.0).round() as i64;
        let dxhdy = (x2 - x0) / (y2 - y0);
        let dxmdy = if y1 > y0 { (x1 - x0) / (y1 - y0) } else { 0.0 };
        let dxldy = if y2 > y1 { (x2 - x1) / (y2 - y1) } else { 0.0 };
        let top = y0.floor();
        let xh = x0 + (top - y0) * dxhdy;
        let xm = x0 + (top - y0) * dxmdy;
        let left_major = x1 > x0 + (y1 - y0) * dxhdy;
        let q = |y: f64| ((y * 4.0).round() as i64 & 0x3FFF) as u64;
        let mut c = vec![
            (0x0C << 56) | (left_major as u64) << 55 | q(y2) << 32 | q(y1) << 16 | q(y0),
            (fx(x1) as u64 & 0xFFFF_FFFF) << 32 | (fx(dxldy) as u64 & 0xFFFF_FFFF),
            (fx(xh) as u64 & 0xFFFF_FFFF) << 32 | (fx(dxhdy) as u64 & 0xFFFF_FFFF),
            (fx(xm) as u64 & 0xFFFF_FFFF) << 32 | (fx(dxmdy) as u64 & 0xFFFF_FFFF),
        ];
        let mut sh = [0u64; 8];
        let det = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
        for k in 0..4 {
            // The plane through the three colors.
            let dcdx = ((c1[k] - c0[k]) * (y2 - y0) - (c2[k] - c0[k]) * (y1 - y0)) / det;
            let dcdy = ((c2[k] - c0[k]) * (x1 - x0) - (c1[k] - c0[k]) * (x2 - x0)) / det;
            let base = c0[k] + (xh - x0) * dcdx + (top - y0) * dcdy;
            let de = dcdy + dxhdy * dcdx;
            put_attr(&mut sh, 0, 2, k, fx(base));
            put_attr(&mut sh, 1, 3, k, fx(dcdx));
            put_attr(&mut sh, 4, 6, k, fx(de));
            put_attr(&mut sh, 5, 7, k, fx(dcdy));
        }
        c.extend_from_slice(&sh);
        c
    }

    #[test]
    fn identity_changes_nothing() {
        let t = shaded_triangle([(20.25, 10.5, [255.0, 0.0, 0.0, 255.0]), (60.0, 30.0, [0.0; 4]), (30.0, 70.75, [0.0; 4])]);
        assert_eq!(scale_triangle(&t, 0, 0, 1).unwrap(), t);
        let r = [(0x24u64 << 56) | 100 << 44 | 80 << 32 | 40 << 12 | 20, 0x0020_0040_0400_0400];
        assert_eq!(scale_tex_rect(&r, false, false, 0, 0, 1).unwrap(), r.to_vec());
    }

    /// A shaded triangle drawn 2x bigger (and moved) has the same colors in the
    /// same places as the 1x one.
    #[test]
    fn scaled_triangle_matches() {
        let tri = shaded_triangle([
            (100.25, 70.5, [250.0, 10.0, 30.0, 255.0]),
            (190.0, 95.25, [20.0, 240.0, 60.0, 255.0]),
            (120.5, 170.75, [40.0, 30.0, 230.0, 255.0]),
        ]);
        let mut ram1 = vec![0u8; 0x80_0000];
        let mut one = Rdp::new();
        setup(&mut one, &mut ram1, W, 240);
        one.execute(&[OTHER_1CYCLE], &mut ram1);
        one.execute(&[combine(4)], &mut ram1);
        one.execute(&tri, &mut ram1);

        // Player view (80, 60)-(240, 180) at 2x: 320x240.
        let (ox, oy) = (80, 60);
        let mut ram2 = vec![0u8; 0x80_0000];
        let mut two = Rdp::new();
        setup(&mut two, &mut ram2, 320, 240);
        two.execute(&[OTHER_1CYCLE], &mut ram2);
        two.execute(&[combine(4)], &mut ram2);
        two.execute(&scale_triangle(&tri, ox, oy, 2).unwrap(), &mut ram2);

        let mut checked = 0;
        for y in oy..oy + 120 {
            for x in ox..ox + 160 {
                let a = px(&ram1, W, x, y);
                let block: Vec<[u8; 3]> =
                    (0..4).map(|k| px(&ram2, 320, 2 * (x - ox) + (k & 1), 2 * (y - oy) + (k >> 1))).collect();
                // Only pixels well inside the triangle (all drawn at both sizes).
                if a == [0, 0, 0] || block.iter().any(|b| *b == [0, 0, 0]) {
                    continue;
                }
                for ch in 0..3 {
                    let avg = block.iter().map(|b| b[ch] as i32).sum::<i32>() / 4;
                    assert!(
                        (avg - a[ch] as i32).abs() <= 3,
                        "pixel ({x},{y}) channel {ch}: 1x {} vs 2x {avg} ({block:?})",
                        a[ch]
                    );
                }
                checked += 1;
            }
        }
        assert!(checked > 3000, "only {checked} pixels compared");
        // And the edges are in the same place (to within a pixel at 1x).
        let drawn1 = (0..240).flat_map(|y| (0..W).map(move |x| (x, y))).filter(|&(x, y)| px(&ram1, W, x, y) != [0; 3]).count();
        let drawn2 = (0..240).flat_map(|y| (0..320).map(move |x| (x, y))).filter(|&(x, y)| px(&ram2, 320, x, y) != [0; 3]).count();
        let ratio = drawn2 as f64 / (4.0 * drawn1 as f64);
        assert!((0.97..1.03).contains(&ratio), "area 1x {drawn1}, 2x {drawn2}");
    }

    /// A copy-mode sprite comes out as the same texels, each one 2x2 pixels,
    /// cut where it leaves the view.
    #[test]
    fn copy_mode_sprite_scales_to_blocks() {
        // A 16x8 RGBA16 texture at 0x2000: every texel different, every 5th transparent.
        let mut ram = vec![0u8; 0x80_0000];
        for i in 0..16 * 8u32 {
            let v: u16 = (((i * 37) as u16 & 0x7FFF) << 1) | (i % 5 != 0) as u16;
            ram[0x2000 + i as usize * 2..][..2].copy_from_slice(&v.to_be_bytes());
        }
        let copy_mode: u64 = (0x2F << 56) | 2 << 52 | 1; // copy, alpha compare
        let cmds: Vec<Vec<u64>> = vec![
            vec![(0x3D << 56) | 2 << 51 | 15 << 32 | 0x2000],      // texture image: RGBA16, 16 wide
            vec![(0x35 << 56) | 2 << 51 | 4 << 41],                // tile 0: RGBA16, line 4 words
            vec![(0x34 << 56) | (15 * 4) << 12 | 7 * 4],           // LOAD_TILE 16x8
            vec![copy_mode],
            // sprite at (150, 100)-(165, 107) inclusive; dsdx 4.0, dtdy 1.0
            vec![(0x24 << 56) | (165 * 4) << 44 | (107 * 4) << 32 | (150 * 4) << 12 | (100 * 4), 0x0000_0000_1000_0400],
        ];
        let mut ram1 = ram.clone();
        let mut one = Rdp::new();
        one.log = false;
        one.execute(&[(0x3F << 56) | 2 << 51 | ((W - 1) as u64) << 32 | 0x10_0000], &mut ram1);
        one.execute(&[(0x2D << 56) | ((W * 4) as u64) << 12 | 240 * 4], &mut ram1);
        for c in &cmds {
            one.execute(c, &mut ram1);
        }
        // The view starts at x = 156, so the sprite's first 6 columns are cut off.
        let (ox, oy) = (156i64, 60i64);
        let mut sh = Shadow::new(Patch::parse(include_str!("../patches/goldeneye_usa.txt")).unwrap(), 0);
        sh.patch.layouts = vec![Layout { name: "test".into(), views: vec![Rect { x0: 156, y0: 60, x1: 316, y1: 180 }], scale: 2 }];
        sh.seen = vec![vec![None]];
        sh.active = Some(0);
        let feed = |sh: &mut Shadow, c: &[u64], ram: &[u8]| sh.feed(c, ram);
        feed(&mut sh, &[(0x3F << 56) | 2 << 51 | ((W - 1) as u64) << 32 | 0x10_0000], &ram);
        feed(&mut sh, &[(0x2D << 56) | ((W * 4) as u64) << 12 | 240 * 4], &ram);
        for c in &cmds {
            feed(&mut sh, c, &ram);
        }
        let base = sh.lookup(0x10_0000, 2).unwrap() as usize;
        let read = |mem: &[u8], a: usize| u16::from_be_bytes([mem[a], mem[a + 1]]);
        // The shadow's picture is the whole screen at 2x (640 pixels a row);
        // only the view (x >= 156) is drawn.
        let mut checked = 0;
        for y in 100..=108i64 {
            for x in 150..=166i64 {
                let a1 = read(&ram1, 0x10_0000 + ((y * W + x) * 2) as usize);
                let want = if x < ox { 0 } else { a1 };
                for k in 0..4 {
                    let (bx, by) = (2 * x + (k & 1), 2 * y + (k >> 1));
                    let a2 = read(&sh.mem, base + ((by * 640 + bx) * 2) as usize);
                    assert_eq!(a2, want, "texel at ({x},{y}) -> ({bx},{by})");
                    checked += (want != 0) as u32;
                }
            }
        }
        // 10 columns x 8 rows in the view, minus the see-through texels.
        assert!(checked > 4 * 60, "{checked}");
        let _ = oy;
    }

    /// Two of the game's addresses 120 rows apart (GoldenEye's depth buffer)
    /// land 120 * scale rows apart in the shadow, so they share pixels there too.
    #[test]
    fn overlapping_buffers_stay_overlapping() {
        let mut sh = Shadow::new(Patch::parse(include_str!("../patches/goldeneye_usa.txt")).unwrap(), 0);
        sh.active = Some(0);
        let pitch = sh.pitch().unwrap();
        let a = sh.map(0x22_2400, 2).unwrap() as i64;
        let b = sh.map(0x23_5000, 2).unwrap() as i64;
        assert_eq!(b - a, 120 * 2 * pitch * 2);
        // and one 120 rows BEFORE the first
        let c = sh.map(0x22_2400 - 120 * 640, 2).unwrap() as i64;
        assert_eq!(a - c, 120 * 2 * pitch * 2);
        assert_eq!(sh.groups.len(), 1);
    }

    #[test]
    fn pad_script_ports() {
        let s = PadScript::parse("start@10,2:a@20-22,4:sleft@5").unwrap();
        let mut pads = [Pad::default(); 4];
        s.apply(11, &mut pads);
        assert_eq!(pads[0].buttons, 0x1000);
        s.apply(21, &mut pads);
        assert_eq!((pads[0].buttons, pads[1].buttons), (0, 0x8000));
        s.apply(6, &mut pads);
        assert_eq!(pads[3].x, -80);
        assert!(PadScript::parse("5:a@1").is_err());
    }

    #[test]
    fn builtin_patches_parse() {
        for t in BUILTIN {
            let p = Patch::parse(t).unwrap();
            for l in &p.layouts {
                for v in &l.views {
                    assert!(v.x1 <= p.screen.0 && v.y1 <= p.screen.1, "{}: {v:?}", p.name);
                }
            }
        }
    }
}
