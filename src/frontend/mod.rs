//! The playable frontend: a window to see the game, speakers to hear it, a keyboard or
//! controller (an Xbox-style one, or a real N64 controller on a USB adapter) to play it,
//! and the clock that keeps it all running at real N64 speed.
//!
//! ```text
//! nus0 play game.z64
//! nus0                (no game named: pick one from your games folder, see picker.rs)
//! ```
//!
//! Keys (the same ideas as Mode7 and PSXP):
//!   arrows = the analog stick (hold Left Shift for a gentle push)
//!   X = A   C = B   Z or Space = Z   A = L   S = R   Enter = Start
//!   I J K L = C buttons (up left down right)   T F G H = d-pad (up left down right)
//!   P or Pause = pause   Tab (held) = fast-forward   F2 = reset (power off and on)
//!   F5 = save state   F9 = load it (one per game, ~/.nus0/states/<game>.state)
//!   F3 (or F7) = picture shape: 4:3 TV <-> native square pixels
//!   F11 or Alt+Enter = fullscreen   F12 = screenshot   Esc = quit
//!
//! This file doesn't know anything about Windows. Everything that needs the operating
//! system goes through the small `Platform` trait; win32.rs is the Windows version, and
//! hid.rs reads real N64 controllers on USB adapters.
//!
//! (The design, and a lot of the code, comes from PSXP's and Mode7's frontends.)

pub mod hid;
mod picker;
#[cfg(windows)]
mod win32;

pub use picker::romdir_command;

use crate::audio::{AudioSink, Segment};
use crate::n64::{N64, RDRAM_4MB, RDRAM_8MB};
use crate::pif::{Accessory, Pad};
use hid::{n64 as btn, HidPad, PadMap};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ======================================================================================
// Numbers about the real console
// ======================================================================================

/// The CPU's clock: 93.75 MHz. `bus.now` counts these, so it's our measure of game time.
pub const CPU_HZ: f64 = 93_750_000.0;
/// The speakers get 48000 stereo samples a second. Games pick their own rate (Super
/// Mario 64 32006 Hz, GoldenEye 22048 Hz), so we convert.
pub const AUDIO_RATE: u32 = 48_000;
/// How much sound we try to keep waiting in the queue (80 ms).
const AUDIO_TARGET_SECS: f64 = 0.08;
/// How far the keyboard pushes the stick (an original controller reaches about 80).
const KEY_STICK: i8 = 80;
/// ...and on a diagonal (the N64 stick's gate is an octagon: corners reach about 70, 70)
const KEY_STICK_DIAGONAL: i8 = 70;
/// Fast-forward runs this many frames per screen update.
const FAST_FORWARD: u32 = 4;

// ======================================================================================
// What a platform (an OS backend) has to provide
// ======================================================================================

/// One picture, ready to show: `width * height` pixels, each 0x00RRGGBB.
/// `aspect` is how wide the picture should LOOK compared to its height.
pub struct Frame {
    pub pixels: Vec<u32>,
    pub width: usize,
    pub height: usize,
    pub aspect: f32,
}

/// Something that can put a Frame on screen.
pub trait Presenter {
    fn present(&mut self, frame: &Frame);
}

/// Keys the frontend cares about, named the same on every OS.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Key {
    Up, Down, Left, Right,
    Enter, Escape, Backspace, Space, Tab, LShift, RShift, Pause,
    /// F1..F12
    F(u8),
    /// letters A-Z and digits 0-9 (always uppercase)
    Char(char),
}

/// Things that happened since we last asked.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Event {
    /// the window's close button (or Alt+F4)
    Quit,
    /// a key went down (auto-repeat already filtered out). `alt` = Alt was held.
    KeyDown { key: Key, alt: bool },
}

/// An Xbox-style controller, in "positions": SOUTH is the bottom face button (Xbox A),
/// EAST the right one, and so on. The bits match XInput's.
#[derive(Clone, Copy, Default, Debug)]
pub struct Gamepad {
    /// which controller this is (the OS's slot number), for rumble
    pub id: usize,
    pub buttons: u32,
    pub lx: i16, pub ly: i16, pub rx: i16, pub ry: i16, // sticks, up = positive
    pub lt: u8, pub rt: u8,                             // triggers, 0-255
}
pub mod gp {
    pub const UP: u32 = 0x0001;
    pub const DOWN: u32 = 0x0002;
    pub const LEFT: u32 = 0x0004;
    pub const RIGHT: u32 = 0x0008;
    pub const START: u32 = 0x0010;
    pub const BACK: u32 = 0x0020;
    pub const L_STICK: u32 = 0x0040;
    pub const R_STICK: u32 = 0x0080;
    pub const L_BUMPER: u32 = 0x0100;
    pub const R_BUMPER: u32 = 0x0200;
    pub const SOUTH: u32 = 0x1000;
    pub const EAST: u32 = 0x2000;
    pub const WEST: u32 = 0x4000;
    pub const NORTH: u32 = 0x8000;
}

/// Everything the frontend needs from the operating system.
pub trait Platform {
    /// Handle whatever the OS sent us (close button, key presses...).
    fn poll(&mut self, events: &mut Vec<Event>);
    /// Show a picture.
    fn present(&mut self, frame: &Frame);
    fn toggle_fullscreen(&mut self);
    fn set_title(&mut self, title: &str);
    /// Is our window the one the player is using? (Input is ignored when it isn't.)
    fn focused(&self) -> bool;
    /// Is this key held down right now?
    fn key_held(&self, key: Key) -> bool;
    /// Connected Xbox-style controllers.
    fn gamepads(&mut self, out: &mut Vec<Gamepad>);
    /// Connected USB game controllers that aren't Xbox-style (N64 adapters).
    fn hid_pads(&mut self, out: &mut Vec<HidPad>);
    /// Shake a controller: `small` = the small fast motor (0-255), `big` = the big slow one.
    fn set_rumble(&mut self, id: usize, small: u8, big: u8);
    /// Stereo sample PAIRS still waiting to be played, or None if there's no sound device.
    fn audio_queued(&mut self) -> Option<usize>;
    /// Queue interleaved stereo samples (L, R, L, R...) at AUDIO_RATE.
    fn audio_write(&mut self, samples: &[i16]);
}

// ======================================================================================
// Files: ~/.nus0
// ======================================================================================

/// ~/.nus0: saves, screenshots, controllers.txt, and pifdata.bin if you have one.
pub fn nus0_dir() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".nus0"))
}

/// A file-name-safe name for the game: the ROM file's name.
fn game_key(rom: &Path) -> String {
    let stem = rom.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "game".into());
    stem.chars().map(|c| if c.is_ascii_alphanumeric() || "._- ()".contains(c) { c } else { '_' }).collect()
}

/// The computer's local time, in seconds since 1900 (for cartridge clocks).
#[cfg(windows)]
pub fn local_time_since_1900() -> Option<u64> {
    // Windows' SYSTEMTIME: eight 16-bit numbers.
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime { year: u16, month: u16, weekday: u16, day: u16, hour: u16, minute: u16, second: u16, millis: u16 }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(t: *mut SystemTime);
    }
    let mut t = SystemTime::default();
    // SAFETY: GetLocalTime only fills in the struct we hand it.
    unsafe { GetLocalTime(&mut t) };
    let days = crate::pif::days_from_date(t.year as u64, t.month as u64, t.day as u64);
    Some(days * 86_400 + t.hour as u64 * 3600 + t.minute as u64 * 60 + t.second as u64)
}

#[cfg(not(windows))]
pub fn local_time_since_1900() -> Option<u64> {
    None // (the clock keeps the UTC time N64::new gave it)
}

// ======================================================================================
// The console, with its saves kept in files
// ======================================================================================

pub struct Machine {
    pub n64: N64,
    rom: Vec<u8>,
    ram: usize,
    boot: crate::boot::BootRom,
    /// the cartridge's save memory file, and what's in it right now
    save_path: Option<PathBuf>,
    save_on_disk: Option<Vec<u8>>,
    /// the Controller Pak in controller 1 (None = a Rumble Pak, or nothing)
    pak_path: Option<PathBuf>,
    pak_on_disk: Option<Vec<u8>>,
    rumble: bool,
}

impl Machine {
    pub fn new(rom: Vec<u8>, ram: usize, boot: crate::boot::BootRom, save_path: Option<PathBuf>, pak_path: Option<PathBuf>, rumble: bool) -> Result<Machine, String> {
        let n64 = Self::power_on(&rom, ram, &boot)?;
        let mut m = Machine { n64, rom, ram, boot, save_path, save_on_disk: None, pak_path, pak_on_disk: None, rumble };
        m.plug_in();
        Ok(m)
    }

    fn power_on(rom: &[u8], ram: usize, boot: &crate::boot::BootRom) -> Result<N64, String> {
        let mut n64 = N64::with_boot(rom.to_vec(), ram, boot)?;
        // Drawing carries on while the next frame starts (save states wait for it).
        n64.pipelined = true;
        if let (Some(rtc), Some(t)) = (n64.bus.pif.rtc.as_mut(), local_time_since_1900()) {
            *rtc = crate::pif::Rtc::new(t);
        }
        Ok(n64)
    }

    /// Load the save files and plug in the accessories.
    fn plug_in(&mut self) {
        let bus = &mut self.n64.bus;
        if let Some(p) = &self.save_path {
            if let Ok(d) = std::fs::read(p) { bus.load_save(&d); }
            self.save_on_disk = bus.save_data();
        }
        if self.rumble {
            bus.insert_rumble_pak(0);
        } else if let Some(p) = &self.pak_path {
            bus.insert_pak(0, std::fs::read(p).ok().as_deref());
            self.pak_on_disk = std::fs::read(p).ok();
        }
    }

    /// Write the save memory and the Controller Pak to their files if they changed.
    pub fn flush_saves(&mut self) {
        if let (Some(p), Some(d)) = (&self.save_path, self.n64.bus.save_data()) {
            if self.save_on_disk.as_ref() != Some(&d) {
                if let Some(dir) = p.parent() { let _ = std::fs::create_dir_all(dir); }
                match std::fs::write(p, &d) {
                    Ok(()) => { println!("[nus0] saved the game's save memory to {}", p.display()); self.save_on_disk = Some(d); }
                    Err(e) => eprintln!("[nus0] couldn't write {}: {e}", p.display()),
                }
            }
        }
        if let (Some(p), Some(d)) = (&self.pak_path, self.n64.bus.pak_data(0)) {
            if self.pak_on_disk.as_deref() != Some(d) {
                if let Some(dir) = p.parent() { let _ = std::fs::create_dir_all(dir); }
                match std::fs::write(p, d) {
                    Ok(()) => { println!("[nus0] saved the Controller Pak to {}", p.display()); self.pak_on_disk = Some(d.to_vec()); }
                    Err(e) => eprintln!("[nus0] couldn't write {}: {e}", p.display()),
                }
            }
        }
    }

    /// F2: like switching the console off and on again (saves are written first).
    pub fn reset(&mut self) -> Result<(), String> {
        self.flush_saves();
        let sink = self.n64.bus.ai.sink.take();
        self.n64 = Self::power_on(&self.rom, self.ram, &self.boot)?;
        self.n64.bus.ai.sink = sink;
        self.plug_in();
        Ok(())
    }

    /// F9: go back to a save state. The game's own saves (save memory, Controller Pak)
    /// stay as they are now, like PSXP's memory cards: loading an old state never
    /// throws away a newer save.
    pub fn load_state(&mut self, file: &[u8]) -> Result<(), String> {
        self.flush_saves();
        let bus = &mut self.n64.bus;
        let eeprom = std::mem::take(&mut bus.pif.eeprom);
        let backup = std::mem::replace(&mut bus.pi.backup, crate::pi::Backup::None);
        let paks = std::mem::replace(&mut bus.pif.paks, std::array::from_fn(|_| Accessory::None));
        let res = self.n64.load_state(file);
        let bus = &mut self.n64.bus;
        bus.pif.eeprom = eeprom;
        bus.pi.backup = backup;
        bus.pif.paks = paks;
        res
    }

    /// Run one TV frame. (If the VI is never set up, give up after ~4 frames' worth.)
    pub fn run_frame(&mut self) {
        self.n64.run_frame(6_500_000);
    }

    /// Is controller `port`'s Rumble Pak shaking?
    fn rumbling(&self, port: usize) -> bool {
        matches!(self.n64.bus.pif.paks[port], Accessory::RumblePak { motor: true, .. })
    }
}

// ======================================================================================
// The picture
// ======================================================================================

/// How the picture is shaped in the window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Aspect {
    /// Like a real N64 on a TV: the picture area the VI sends fills a 4:3 screen the way
    /// it would on a TV. (`--aspect 4:3`, the normal one)
    Tv,
    /// Square pixels: every framebuffer pixel is shown square. (`--aspect native`)
    Native,
}

impl Aspect {
    pub fn parse(s: &str) -> Result<Aspect, String> {
        match s.to_ascii_lowercase().as_str() {
            "4:3" | "tv" | "4/3" => Ok(Aspect::Tv),
            "native" | "square" | "1:1" | "pixel" | "pixels" => Ok(Aspect::Native),
            _ => Err(format!("--aspect is 4:3 or native, not \"{s}\"")),
        }
    }
    fn flipped(self) -> Aspect { if self == Aspect::Tv { Aspect::Native } else { Aspect::Tv } }
    fn describe(self) -> &'static str {
        match self { Aspect::Tv => "4:3 TV shape (F3 = native pixels)", Aspect::Native => "native square pixels (F3 = 4:3 TV shape)" }
    }
}

/// How wide the VI's picture looks on a 4:3 TV, compared to its height.
///
/// A TV line shows 640 VI clocks of picture (NTSC and PAL), and a field shows 240 lines
/// (NTSC) or 288 (PAL). H_VIDEO / V_VIDEO say how much of that the game's picture covers
/// (libultra's normal modes cover all of it, 640 clocks by 237 lines), so the picture's
/// shape is 4:3 scaled by those two fractions.
pub fn tv_aspect(vi: &crate::vi::Vi) -> f32 {
    let h = ((vi.h_video & 0x3FF) as f32 - ((vi.h_video >> 16) & 0x3FF) as f32).max(0.0);
    let v = ((vi.v_video & 0x3FF) as f32 - ((vi.v_video >> 16) & 0x3FF) as f32).max(0.0) / 2.0;
    let pal = (vi.v_total & 0x3FF) >= 600;
    let full_lines = if pal { 288.0 } else { 240.0 };
    if h < 16.0 || v < 16.0 { return 4.0 / 3.0; }
    (4.0 / 3.0 * (h / 640.0) / (v / full_lines)).clamp(0.5, 3.0)
}

/// The picture the VI is sending right now, as raw framebuffer pixels (no filtering).
pub fn display_frame(n64: &N64, aspect: Aspect, f: &mut Frame) -> Vec<u8> {
    let (w, h, rgb) = n64.bus.vi.framebuffer_rgb(&n64.bus.rdram);
    let (w, h) = (w as usize, h as usize);
    f.width = w;
    f.height = h;
    f.pixels.clear();
    f.pixels.extend(rgb.chunks_exact(3).map(|p| (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32));
    f.aspect = match aspect {
        Aspect::Tv => tv_aspect(&n64.bus.vi),
        Aspect::Native if h > 0 => w as f32 / h as f32,
        Aspect::Native => 4.0 / 3.0,
    };
    rgb
}

// ======================================================================================
// Input mapping
// ======================================================================================

/// Keyboard -> N64 buttons (the stick is the arrow keys, see keyboard_pad).
const KEYMAP: &[(Key, u16)] = &[
    (Key::Char('X'), btn::A), (Key::Char('C'), btn::B), (Key::Char('Z'), btn::Z), (Key::Space, btn::Z),
    (Key::Char('A'), btn::L), (Key::Char('S'), btn::R), (Key::Enter, btn::START),
    (Key::Char('I'), btn::C_UP), (Key::Char('K'), btn::C_DOWN), (Key::Char('J'), btn::C_LEFT), (Key::Char('L'), btn::C_RIGHT),
    (Key::Char('T'), btn::D_UP), (Key::Char('G'), btn::D_DOWN), (Key::Char('F'), btn::D_LEFT), (Key::Char('H'), btn::D_RIGHT),
];

/// What the keyboard is holding, as an N64 controller.
pub fn keyboard_pad(held: &dyn Fn(Key) -> bool) -> Pad {
    let mut p = Pad { connected: true, ..Default::default() };
    for &(k, b) in KEYMAP { if held(k) { p.buttons |= b; } }
    let dx = held(Key::Right) as i32 - held(Key::Left) as i32;
    let dy = held(Key::Up) as i32 - held(Key::Down) as i32;
    let reach = if dx != 0 && dy != 0 { KEY_STICK_DIAGONAL } else { KEY_STICK } as i32;
    let reach = if held(Key::LShift) { reach / 2 } else { reach };
    p.x = (dx * reach) as i8;
    p.y = (dy * reach) as i8;
    p.buttons = hid::no_opposites(p.buttons);
    p
}

/// Xbox-style controller -> N64, by position: the bottom button is A, the left one B,
/// the right one C-down and the top one C-left (the two C buttons you need most); the
/// right stick is all four C buttons; LT = Z; LB/RB = L/R (RT works as R too).
const PADMAP: &[(u32, u16)] = &[
    (gp::SOUTH, btn::A), (gp::WEST, btn::B), (gp::EAST, btn::C_DOWN), (gp::NORTH, btn::C_LEFT),
    (gp::START, btn::START), (gp::L_BUMPER, btn::L), (gp::R_BUMPER, btn::R), (gp::BACK, btn::Z),
    (gp::UP, btn::D_UP), (gp::DOWN, btn::D_DOWN), (gp::LEFT, btn::D_LEFT), (gp::RIGHT, btn::D_RIGHT),
];

/// The left stick's dead zone (XInput's recommended 7849 of 32767).
const XINPUT_DEADZONE: f32 = 7849.0;

pub fn xinput_pad(g: &Gamepad) -> Pad {
    let mut p = Pad { connected: true, ..Default::default() };
    for &(b, n) in PADMAP { if g.buttons & b != 0 { p.buttons |= n; } }
    if g.lt > 64 { p.buttons |= btn::Z; }
    if g.rt > 64 { p.buttons |= btn::R; }
    const HALF: i16 = 16_000;
    if g.ry > HALF { p.buttons |= btn::C_UP; }
    if g.ry < -HALF { p.buttons |= btn::C_DOWN; }
    if g.rx < -HALF { p.buttons |= btn::C_LEFT; }
    if g.rx > HALF { p.buttons |= btn::C_RIGHT; }
    // left stick: dead zone in the middle (round), then the rest scaled to 0..80
    let (x, y) = (g.lx as f32, g.ly as f32);
    let len = (x * x + y * y).sqrt();
    if len > XINPUT_DEADZONE {
        let k = ((len - XINPUT_DEADZONE) / (32767.0 - XINPUT_DEADZONE)).min(1.0) * KEY_STICK as f32 / len;
        p.x = (x * k).round().clamp(-128.0, 127.0) as i8;
        p.y = (y * k).round().clamp(-128.0, 127.0) as i8;
    }
    p.buttons = hid::no_opposites(p.buttons);
    p
}

/// Two controllers on the same port (the keyboard and a pad): buttons add up, and the
/// stick that's pushed further wins.
fn merge(a: Pad, b: Pad) -> Pad {
    let pick = |u: i8, v: i8| if (v as i32).abs() > (u as i32).abs() { v } else { u };
    Pad { buttons: hid::no_opposites(a.buttons | b.buttons), x: pick(a.x, b.x), y: pick(a.y, b.y), connected: a.connected || b.connected }
}

/// Reads the keyboard and controllers into the 4 ports.
/// Port 1: the keyboard + the first controller. Ports 2-4: the next controllers.
/// Real N64 controllers (USB adapters) come first, then Xbox-style ones.
pub struct Input {
    user_maps: Vec<(u16, Option<u16>, PadMap)>,
    maps: HashMap<(u16, u16), PadMap>,
    hid: Vec<HidPad>,
    xinput: Vec<Gamepad>,
    /// which Xbox-style controller (its OS slot) is on each port, for rumble
    pub rumble_ids: [Option<usize>; 4],
    announced: Vec<String>,
}

impl Input {
    pub fn new() -> Input {
        Input { user_maps: hid::load_user_maps(), maps: HashMap::new(), hid: Vec::new(), xinput: Vec::new(), rumble_ids: [None; 4], announced: Vec::new() }
    }

    pub fn read(&mut self, p: &mut dyn Platform) -> [Option<Pad>; 4] {
        let mut out = [None; 4];
        self.rumble_ids = [None; 4];
        self.hid.clear();
        self.xinput.clear();
        if !p.focused() { return out; } // the player is in another program
        out[0] = Some(keyboard_pad(&|k| p.key_held(k)));
        p.hid_pads(&mut self.hid);
        p.gamepads(&mut self.xinput);
        let mut port = 0;
        for h in &self.hid {
            let map = self.maps.entry((h.vendor, h.product)).or_insert_with(|| hid::map_for(h.vendor, h.product, &self.user_maps));
            if !self.announced.contains(&h.path) {
                println!("[nus0] controller {} on port {}: {} [{:04X}:{:04X}] using the {} map", port + 1, port + 1,
                    if h.name.is_empty() { "USB controller" } else { &h.name }, h.vendor, h.product, map.name);
                self.announced.push(h.path.clone());
            }
            if port < 4 { out[port] = Some(out[port].map_or(map.apply(&h.state), |k| merge(k, map.apply(&h.state)))); }
            port += 1;
        }
        for g in &self.xinput {
            if port < 4 {
                out[port] = Some(out[port].map_or(xinput_pad(g), |k| merge(k, xinput_pad(g))));
                self.rumble_ids[port] = Some(g.id);
            }
            port += 1;
        }
        out
    }
}

impl Default for Input {
    fn default() -> Self { Self::new() }
}

// ======================================================================================
// Sound: convert to 48 kHz and keep the queue steady
// ======================================================================================

/// The game makes sound at its own rate and speed, and the speakers play at theirs. We
/// convert the game's rate to 48 kHz, and stretch or squeeze by a hair (too little to
/// hear) to keep about 80 ms waiting in the queue: never empty (crackles) and never
/// piling up (delay).
pub struct AudioSync {
    pos: f64,       // where we are between input samples (-1 = between the last batch's end and this one's start)
    prev: [f32; 2], // the last input sample, for blending into the next batch
    drift: f64,     // slow correction that learns the long-term speed difference
    pub out: Vec<i16>,
}

impl AudioSync {
    pub fn new() -> Self { AudioSync { pos: -1.0, prev: [0.0; 2], drift: 0.0, out: Vec::new() } }

    /// Decide how much to stretch, based on how full the queue is.
    pub fn ratio(&mut self, queued: usize) -> f64 {
        let target = AUDIO_RATE as f64 * AUDIO_TARGET_SECS;
        let err = ((target - queued as f64) / target).clamp(-1.0, 1.0);
        self.drift = (self.drift + err * 0.0002).clamp(-0.02, 0.02);
        1.0 + err * 0.005 + self.drift
    }

    /// Convert `input` (stereo, at `rate` Hz) to AUDIO_RATE, stretched by `ratio`, adding it to `out`.
    pub fn push(&mut self, rate: f64, input: &[i16], ratio: f64) {
        let n = input.len() / 2;
        if n == 0 || rate <= 0.0 { return; }
        let step = rate / AUDIO_RATE as f64 / ratio;
        let at = |i: isize, ch: usize, prev: &[f32; 2]| if i < 0 { prev[ch] } else { input[i as usize * 2 + ch] as f32 };
        let mut p = self.pos;
        while p < (n - 1) as f64 {
            let i = p.floor() as isize;
            let t = (p - i as f64) as f32;
            for ch in 0..2 {
                let (a, b) = (at(i, ch, &self.prev), at(i + 1, ch, &self.prev));
                self.out.push((a + (b - a) * t).round() as i16);
            }
            p += step;
        }
        self.pos = p - n as f64;
        self.prev = [input[(n - 1) * 2] as f32, input[(n - 1) * 2 + 1] as f32];
    }
}

impl Default for AudioSync {
    fn default() -> Self { Self::new() }
}

/// Take the sound the AI played since last time (and keep the sink from growing).
fn take_sound(n64: &mut N64) -> Vec<Segment> {
    let Some(sink) = n64.bus.ai.sink.as_mut() else { return Vec::new() };
    sink.boundaries.clear();
    sink.gaps.clear();
    std::mem::take(&mut sink.segments)
}

// ======================================================================================
// Options
// ======================================================================================

pub struct Options {
    pub rom: PathBuf,
    /// keep the window invisible (testing / headless). Also means no speakers and no
    /// controller reading.
    pub hidden: bool,
    /// stop after this many frames
    pub frames: Option<u64>,
    /// save these frames as pictures (frame numbers count from 0, like `nus0 --dump-dir`)
    pub dump: Vec<u64>,
    /// where pictures go; given without --dump, EVERY frame is saved
    pub dump_dir: Option<PathBuf>,
    /// save all the sound to this .wav file
    pub wav: Option<PathBuf>,
    /// run as fast as possible
    pub uncapped: bool,
    pub mute: bool,
    /// print the speed every second
    pub stats: bool,
    pub aspect: Aspect,
    /// save memory / Controller Pak files (default: ~/.nus0/saves/<game>.sav / .mpk;
    /// hidden runs only use them when given)
    pub save: Option<PathBuf>,
    pub pak: Option<PathBuf>,
    /// the F5/F9 save state file (default: ~/.nus0/states/<game>.state; hidden runs
    /// keep it in memory unless given)
    pub state: Option<PathBuf>,
    pub rumble: bool,
    pub ram: usize,
    /// --pif FILE / --builtin-boot (see boot.rs)
    pub pif: Option<PathBuf>,
    pub builtin_boot: bool,
    /// scripted controller presses (NUS0_PAD, like the command line)
    pub pad_script: crate::netplay::PadScript,
    /// scripted key presses, for testing without a keyboard: (frame, key)
    pub keys: Vec<(u64, Key)>,
}

fn env_on(name: &str) -> bool { std::env::var(name).map(|v| !v.is_empty() && v != "0").unwrap_or(false) }

/// Who made it (shown with the usage text).
pub const CREDIT: &str = concat!("NUS0 ", env!("CARGO_PKG_VERSION"), " beta, part of the fROM0 family. © fROM0, Samuel Arther 2026");

pub const USAGE: &str = "usage: nus0 play [rom.z64|.v64|.n64] [--aspect 4:3|native] [--save FILE] [--pak FILE] [--rumble] [--state FILE] [--4mb] \
[--pif FILE | --builtin-boot] [--mute] [--stats] [--hidden] [--frames N] [--dump N,N,...] [--dump-dir DIR] [--wav FILE] [--uncapped] [--keys N:KEY,...]";

impl Options {
    pub fn parse(args: &[String]) -> Result<Options, String> {
        let env = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
        let mut o = Options {
            rom: PathBuf::new(),
            hidden: env_on("NUS0_HIDDEN"),
            frames: None,
            dump: Vec::new(),
            dump_dir: None,
            wav: None,
            uncapped: false,
            mute: env_on("NUS0_MUTE"),
            stats: false,
            aspect: match env("NUS0_ASPECT") { Some(v) => Aspect::parse(&v)?, None => Aspect::Tv },
            save: None,
            pak: None,
            state: None,
            rumble: false,
            ram: RDRAM_8MB,
            pif: None,
            builtin_boot: false,
            pad_script: crate::netplay::PadScript::parse(&env("NUS0_PAD").unwrap_or_default()).map_err(|e| format!("NUS0_PAD: {e}"))?,
            keys: Vec::new(),
        };
        let mut rom = None;
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut val = || it.next().cloned().ok_or(format!("{a} needs a value"));
            match a.as_str() {
                "--hidden" => o.hidden = true,
                "--uncapped" => o.uncapped = true,
                "--mute" => o.mute = true,
                "--stats" => o.stats = true,
                "--rumble" => o.rumble = true,
                "--4mb" => o.ram = RDRAM_4MB,
                "--builtin-boot" => o.builtin_boot = true,
                "--pif" => o.pif = Some(val()?.into()),
                "--frames" => o.frames = Some(val()?.parse().map_err(|_| "--frames needs a number")?),
                "--dump" => o.dump = val()?.split(',').filter_map(|x| x.trim().parse().ok()).collect(),
                "--dump-dir" => o.dump_dir = Some(val()?.into()),
                "--wav" => o.wav = Some(val()?.into()),
                "--save" => o.save = Some(val()?.into()),
                "--pak" => o.pak = Some(val()?.into()),
                "--state" => o.state = Some(val()?.into()),
                "--aspect" => o.aspect = Aspect::parse(&val()?)?,
                "--keys" => o.keys = parse_keys(&val()?)?,
                s if s.starts_with("--") => return Err(format!("unknown option {s}")),
                s if rom.is_none() => rom = Some(PathBuf::from(s)),
                s => return Err(format!("only one game at a time (got \"{s}\" too)")),
            }
        }
        // no game named: play() shows the list of your games to pick from
        o.rom = rom.unwrap_or_default();
        if o.pif.is_some() && o.builtin_boot { return Err("--pif and --builtin-boot can't both be used".into()); }
        Ok(o)
    }
}

/// "120:F3,300:P,400:pause": press these keys at these frames.
pub fn parse_keys(s: &str) -> Result<Vec<(u64, Key)>, String> {
    let mut out = Vec::new();
    for item in s.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let bad = || format!("can't understand \"{item}\" in --keys (try 120:F3)");
        let (f, k) = item.split_once(':').ok_or_else(bad)?;
        let f: u64 = f.trim().parse().map_err(|_| bad())?;
        let k = k.trim();
        let key = match k.to_ascii_lowercase().as_str() {
            "esc" | "escape" => Key::Escape,
            "pause" => Key::Pause,
            "enter" => Key::Enter,
            "tab" => Key::Tab,
            "space" => Key::Space,
            n if n.len() == 1 && n.chars().all(|c| c.is_ascii_alphanumeric()) => Key::Char(n.chars().next().unwrap().to_ascii_uppercase()),
            n => match n.strip_prefix('f').and_then(|d| d.parse::<u8>().ok()) {
                Some(d) if (1..=12).contains(&d) => Key::F(d),
                _ => return Err(bad()),
            },
        };
        out.push((f, key));
    }
    Ok(out)
}

// ======================================================================================
// nus0 play <rom>
// ======================================================================================

pub fn play(args: &[String]) {
    let mut o = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => { eprintln!("{e}\n{USAGE}"); std::process::exit(2); }
    };
    if o.rom.as_os_str().is_empty() {
        let Some(rom) = picker::pick_game() else { std::process::exit(2) };
        o.rom = rom;
    }
    let rom = std::fs::read(&o.rom).unwrap_or_else(|e| { eprintln!("can't read {}: {e}", o.rom.display()); std::process::exit(1); });
    let boot = match crate::boot::choose_boot_rom(o.pif.as_deref(), o.builtin_boot) {
        Ok(b) => b,
        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
    };
    println!("[nus0] boot: {}", boot.describe());

    // saves: ~/.nus0/saves/<game>.sav and .mpk, unless given (hidden runs never touch
    // the real ones unless asked to)
    let key = game_key(&o.rom);
    let saves = nus0_dir().map(|d| d.join("saves"));
    let default = |ext: &str| if o.hidden { None } else { saves.as_ref().map(|d| d.join(format!("{key}.{ext}"))) };
    let save = o.save.clone().or_else(|| default("sav"));
    let pak = if o.rumble { None } else { o.pak.clone().or_else(|| default("mpk")) };

    let mut m = match Machine::new(rom, o.ram, boot, save, pak, o.rumble) {
        Ok(m) => m,
        Err(e) => { eprintln!("{}: {e}", o.rom.display()); std::process::exit(1); }
    };
    let c = &m.n64.cart;
    println!("[nus0] {} [{}]  CIC {}  {:?}", c.name.trim(), c.code, c.cic.name(), c.tv);
    if let Some(p) = &m.save_path { println!("[nus0] save memory file: {}", p.display()); }
    if let Some(p) = &m.pak_path { println!("[nus0] Controller Pak file: {}", p.display()); }
    let title = format!("NUS0 beta - {}", if c.name.trim().is_empty() { key.clone() } else { c.name.trim().to_string() });

    let mut p = match new_platform(&title, o.hidden) {
        Ok(p) => p,
        Err(e) => { eprintln!("couldn't open a window: {e}"); std::process::exit(1); }
    };
    let stats = run(&mut *p, &mut m, &o, &title);
    drop(p);
    println!("{}", stats.summary());
}

#[cfg(windows)]
fn new_platform(title: &str, hidden: bool) -> Result<Box<dyn Platform>, String> {
    Ok(Box::new(win32::Win32::new(title, hidden)?))
}
#[cfg(not(windows))]
fn new_platform(_title: &str, _hidden: bool) -> Result<Box<dyn Platform>, String> {
    Err("there's no window/sound backend for this OS yet".into())
}

/// What happened during a run (printed at the end; tests check it).
#[derive(Default, Debug)]
pub struct RunStats {
    pub emulated: u64,
    pub shown: u64,
    pub secs: f64,
    pub game_secs: f64,
    pub fell_behind: u64,
    pub audio_written: usize,
    pub had_audio: bool,
    pub hidden: bool,
    /// (frame, what happened) for the scripted/pressed F keys
    pub log: Vec<(u64, String)>,
}

impl RunStats {
    pub fn summary(&self) -> String {
        let mut s = format!("[nus0] {} frames ({:.2}s of game time) in {:.2}s = {:.1} fps, {} shown",
            self.emulated, self.game_secs, self.secs, self.emulated as f64 / self.secs.max(1e-9), self.shown);
        if self.fell_behind > 0 { s += &format!(", fell behind real time {} times", self.fell_behind); }
        if !self.had_audio { s += if self.hidden { ", no sound device (hidden mode)" } else { ", no sound device" }; }
        s
    }
}

/// The main loop. Frames are run by the game's own clock (93.75 MHz CPU cycles), so the
/// game runs at exactly real N64 speed whatever the screen's refresh rate is.
pub fn run(p: &mut dyn Platform, m: &mut Machine, o: &Options, title: &str) -> RunStats {
    let mut st = RunStats { hidden: o.hidden, ..Default::default() };
    let mut frame = Frame { pixels: Vec::new(), width: 0, height: 0, aspect: 4.0 / 3.0 };
    let mut events = Vec::new();
    let mut input = Input::new();
    let mut audio = AudioSync::new();
    let mut recording: Vec<Segment> = Vec::new();
    st.had_audio = p.audio_queued().is_some();
    if st.had_audio || o.wav.is_some() { m.n64.bus.ai.sink = Some(AudioSink::new()); }
    if st.had_audio {
        // a little silence up front so the speakers never start out empty
        p.audio_write(&vec![0i16; (AUDIO_RATE as f64 * AUDIO_TARGET_SECS) as usize * 2]);
    }
    if let Some(d) = &o.dump_dir {
        if let Err(e) = std::fs::create_dir_all(d) { eprintln!("[nus0] can't make {}: {e}", d.display()); }
    }
    let dump_all = o.dump_dir.is_some() && o.dump.is_empty();
    // ports that a script presses on are plugged in
    let script_ports: Vec<usize> = (0..4).filter(|&port| {
        let mut pads = [Pad::default(); 4];
        (0..o.frames.unwrap_or(0).min(100_000)).any(|f| { o.pad_script.apply(f, &mut pads); pads[port].buttons != 0 || pads[port].x != 0 || pads[port].y != 0 })
    }).collect();

    let mut aspect = o.aspect;
    let mut paused = false;
    let mut note: Option<(String, Instant)> = None;
    let start = Instant::now();
    // the clock: game time `base_game` (CPU cycles) lines up with wall time `base_wall`
    let mut base_wall = Instant::now();
    let mut base_game = m.n64.bus.now;
    let mut title_timer = Instant::now();
    let mut title_frames = 0u64;
    let mut busy = Duration::ZERO;
    let mut last_save_check = Instant::now();
    let mut shots = 0u32;
    let mut keys = o.keys.clone();
    keys.sort_by_key(|k| k.0);
    // F5/F9: ~/.nus0/states/<game>.state (hidden runs keep it in memory unless given)
    let state_file = o.state.clone().or_else(|| {
        if o.hidden { None } else { nus0_dir().map(|d| d.join("states").join(format!("{}.state", game_key(&o.rom)))) }
    });
    let mut state_in_memory: Option<Vec<u8>> = None;
    let mut next_key = 0;

    'main: loop {
        events.clear();
        p.poll(&mut events);
        // scripted keys: one per trip around the loop, so "20:P,20:P" pauses at frame 20
        // and un-pauses right after (frames don't advance while paused)
        if keys.get(next_key).is_some_and(|&(f, _)| f <= st.emulated) {
            events.push(Event::KeyDown { key: keys[next_key].1, alt: false });
            next_key += 1;
        }
        for e in &events {
            let mut say = |what: String, st: &mut RunStats| {
                println!("[nus0] {what}");
                st.log.push((st.emulated, what.clone()));
                note = Some((what, Instant::now()));
            };
            match *e {
                Event::Quit | Event::KeyDown { key: Key::Escape, .. } => break 'main,
                Event::KeyDown { key: Key::F(11), .. } | Event::KeyDown { key: Key::Enter, alt: true } => p.toggle_fullscreen(),
                Event::KeyDown { key: Key::F(2), .. } => {
                    match m.reset() { Ok(()) => say("reset (power off and on)".into(), &mut st), Err(e) => say(format!("couldn't reset: {e}"), &mut st) }
                    (base_wall, base_game) = (Instant::now(), m.n64.bus.now);
                }
                Event::KeyDown { key: Key::F(3), .. } | Event::KeyDown { key: Key::F(7), .. } => {
                    aspect = aspect.flipped();
                    say(format!("picture: {}", aspect.describe()), &mut st);
                    if frame.width > 0 { display_frame(&m.n64, aspect, &mut frame); p.present(&frame); }
                }
                // F5: save the moment; F9: go back to it (one save state per game)
                Event::KeyDown { key: Key::F(5), .. } => {
                    let state = m.n64.save_state();
                    let what = match &state_file {
                        Some(path) => {
                            let res = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(path, &state));
                            match res {
                                Ok(()) => format!("state saved (F9 = load it): {}", path.display()),
                                Err(e) => format!("couldn't save the state to {}: {e}", path.display()),
                            }
                        }
                        None => "state saved (F9 = load it)".into(),
                    };
                    state_in_memory = Some(state);
                    say(what, &mut st);
                }
                Event::KeyDown { key: Key::F(9), .. } => {
                    let file = match &state_file {
                        Some(path) => std::fs::read(path).ok(),
                        None => state_in_memory.clone(),
                    };
                    let what = match file.ok_or_else(|| "there's no saved state for this game yet (F5 saves one)".to_string()).and_then(|f| m.load_state(&f)) {
                        Ok(()) => "state loaded".to_string(),
                        Err(e) => format!("couldn't load the state: {e}"),
                    };
                    say(what, &mut st);
                    (base_wall, base_game) = (Instant::now(), m.n64.bus.now);
                }
                Event::KeyDown { key: Key::F(12), .. } => {
                    let dir = nus0_dir().map(|d| d.join("screenshots")).unwrap_or_default();
                    let rgb = display_frame(&m.n64, aspect, &mut frame);
                    let path = loop {
                        shots += 1;
                        let path = dir.join(format!("{}_{shots:03}.png", game_key(&o.rom)));
                        if !path.exists() { break path; }
                    };
                    let res = std::fs::create_dir_all(&dir).and_then(|_| crate::png::write_image(&path, frame.width, frame.height, &rgb));
                    match res { Ok(()) => say(format!("screenshot: {}", path.display()), &mut st), Err(e) => say(format!("couldn't save a screenshot: {e}"), &mut st) }
                }
                Event::KeyDown { key: Key::Char('P'), .. } | Event::KeyDown { key: Key::Pause, .. } => {
                    paused = !paused;
                    say(if paused { "paused (P = keep playing)".into() } else { "playing".into() }, &mut st);
                    (base_wall, base_game) = (Instant::now(), m.n64.bus.now);
                }
                _ => {}
            }
        }

        if paused {
            p.set_title(&format!("{title}  - paused (P = keep playing)"));
            // a hidden run with no scripted keys left would stay paused forever
            if o.hidden && next_key >= keys.len() { break 'main; }
            if !o.hidden { std::thread::sleep(Duration::from_millis(16)); }
            continue;
        }

        let fast = p.focused() && p.key_held(Key::Tab);
        // how many frames are due: run until game time catches up with the wall clock
        let due = if o.uncapped { 1 } else if fast { FAST_FORWARD } else {
            let behind = base_wall.elapsed().as_secs_f64() - (m.n64.bus.now - base_game) as f64 / CPU_HZ;
            if behind > 0.25 {
                // way behind (a slow stretch, or the window was dragged): don't race to catch up
                st.fell_behind += 1;
                (base_wall, base_game) = (Instant::now(), m.n64.bus.now);
                1
            } else if behind > 0.0 { 1 } else { 0 }
        };

        for _ in 0..due {
            let f = st.emulated;
            let ports = input.read(p);
            let pads = &mut m.n64.bus.pif.pads;
            o.pad_script.apply(f, pads); // (the script sets all 4; the real controllers add to it)
            for (i, port) in ports.iter().enumerate() {
                if let Some(real) = port { pads[i] = merge(*real, Pad { connected: true, ..pads[i] }); }
                pads[i].connected = i == 0 || port.is_some() || script_ports.contains(&i);
            }
            let t = Instant::now();
            m.run_frame();
            busy += t.elapsed();
            st.emulated += 1;
            for port in 0..4 {
                if let Some(id) = input.rumble_ids[port] {
                    let on = if m.rumbling(port) { 255 } else { 0 };
                    p.set_rumble(id, on, on / 2);
                }
            }

            // the sound
            let sound = take_sound(&mut m.n64);
            if fast { // (no sound while fast-forwarding: it would pile up)
            } else if let Some(q) = p.audio_queued() {
                let r = audio.ratio(q);
                audio.out.clear();
                for s in &sound { audio.push(s.rate, &s.samples, r); }
                if o.mute { audio.out.iter_mut().for_each(|s| *s = 0); }
                st.audio_written += audio.out.len() / 2;
                p.audio_write(&audio.out);
            }
            if o.wav.is_some() {
                for s in sound {
                    match recording.last_mut() { Some(l) if l.rate == s.rate => l.samples.extend_from_slice(&s.samples), _ => recording.push(s) }
                }
            }

            if dump_all || o.dump.contains(&f) {
                let rgb = display_frame(&m.n64, aspect, &mut frame);
                let path = o.dump_dir.clone().unwrap_or_else(|| ".".into()).join(format!("frame_{f:05}.png"));
                if frame.width > 0 && frame.height > 0 {
                    if let Err(e) = crate::png::write_image(&path, frame.width, frame.height, &rgb) { eprintln!("[nus0] couldn't save {}: {e}", path.display()); }
                }
            }
            if o.frames.is_some_and(|n| st.emulated >= n) { break 'main; }
        }

        if due > 0 {
            display_frame(&m.n64, aspect, &mut frame);
            p.present(&frame);
            st.shown += 1;
        }
        if last_save_check.elapsed() >= Duration::from_secs(2) {
            m.flush_saves();
            last_save_check = Instant::now();
        }

        title_frames += due as u64;
        if title_timer.elapsed() >= Duration::from_secs(1) {
            let fps = title_frames as f64 / title_timer.elapsed().as_secs_f64();
            match &note {
                Some((what, t)) if t.elapsed() < Duration::from_secs(3) => p.set_title(&format!("{title}  ({fps:.1} fps) - {what}")),
                _ => { note = None; p.set_title(&format!("{title}  ({fps:.1} fps)")); }
            }
            if o.stats {
                let pct = busy.as_secs_f64() / title_timer.elapsed().as_secs_f64() * 100.0;
                println!("[nus0] frame {}: {fps:.1} fps, emulating {pct:.0}% of the time", st.emulated);
            }
            busy = Duration::ZERO;
            title_timer = Instant::now();
            title_frames = 0;
        }

        if o.uncapped || fast { continue; }
        // sleep until the next frame is due
        let ahead = (m.n64.bus.now - base_game) as f64 / CPU_HZ - base_wall.elapsed().as_secs_f64();
        if ahead > 0.0 { std::thread::sleep(Duration::from_secs_f64(ahead.min(0.05))); }
    }

    m.flush_saves();
    for id in input.rumble_ids.iter().flatten() { p.set_rumble(*id, 0, 0); }
    st.secs = start.elapsed().as_secs_f64();
    st.game_secs = m.n64.bus.now as f64 / CPU_HZ;
    if let Some(path) = &o.wav {
        let mut sink = AudioSink::new();
        sink.segments = recording;
        match sink.write_wav(path) {
            Ok((rate, n)) => println!("[nus0] saved {:.2}s of sound ({rate} Hz) to {}", n as f64 / rate as f64, path.display()),
            Err(e) => eprintln!("[nus0] couldn't save {}: {e}", path.display()),
        }
    }
    st
}

// ======================================================================================
// nus0 pads: which controllers are plugged in (and, with --watch, what they press)
// ======================================================================================

pub fn pads_command(args: &[String]) {
    let watch = args.iter().any(|a| a == "--watch");
    if args.iter().any(|a| a == "--all") {
        // every HID device, to see why an adapter isn't found (game controllers are
        // usage page 1, usage 4 or 5)
        for d in hid::list_all() {
            println!("[{:04X}:{:04X}] usage {:X}:{:X}{} {}", d.vendor, d.product, d.page, d.usage,
                if d.page == 1 && (d.usage == 4 || d.usage == 5) { " (game controller)" } else { "" }, d.name);
        }
        return;
    }
    let reader = hid::HidReader::start();
    let user = hid::load_user_maps();
    // give the reader a moment to find everything
    std::thread::sleep(Duration::from_millis(600));
    let pads = reader.pads();
    if pads.is_empty() {
        println!("no USB game controllers (N64 adapters) found. (Xbox-style controllers work through XInput and aren't listed here.)");
    }
    for (i, h) in pads.iter().enumerate() {
        let map = hid::map_for(h.vendor, h.product, &user);
        println!("{}: {} [{:04X}:{:04X}] -> {} map{}", i + 1, if h.name.is_empty() { "USB controller" } else { &h.name }, h.vendor, h.product, map.name,
            if hid::is_known_adapter(h.vendor, h.product) { "" } else { " (unknown device: guessed layout)" });
    }
    if let Some(p) = hid::user_maps_path() { println!("your own maps go in {}", p.display()); }
    if !watch { return; }
    println!("showing what each controller reports for 60 seconds (Ctrl+C stops)...");
    let mut last: Vec<(String, hid::HidState)> = Vec::new();
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        for h in reader.pads() {
            let prev = last.iter().find(|(p, _)| *p == h.path).map(|x| x.1);
            // only print when something moved noticeably
            let moved = prev.is_none_or(|p| p.buttons != h.state.buttons || p.hat != h.state.hat
                || p.axes.iter().zip(h.state.axes).any(|(a, b)| (a - b).abs() > 0.1));
            if moved {
                let b: Vec<String> = (0..64).filter(|i| h.state.buttons >> i & 1 != 0).map(|i| format!("b{}", i + 1)).collect();
                let pad = hid::map_for(h.vendor, h.product, &user).apply(&h.state);
                println!("[{:04X}:{:04X}] buttons [{}] hat {:?} axes x {:+.2} y {:+.2} z {:+.2} rx {:+.2} ry {:+.2} rz {:+.2}  -> N64 {:04X} stick {},{}",
                    h.vendor, h.product, b.join(" "), h.state.hat, h.state.axes[0], h.state.axes[1], h.state.axes[2], h.state.axes[3], h.state.axes[4], h.state.axes[5],
                    pad.buttons, pad.x, pad.y);
                last.retain(|(p, _)| *p != h.path);
                last.push((h.path.clone(), h.state));
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ======================================================================================
// Tests (no window, no sound: a pretend platform)
// ======================================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// A platform with no OS behind it: remembers what it was given.
    #[derive(Default)]
    struct Fake {
        held: Vec<Key>,
        focused: bool,
        audio: Option<usize>,
        written: usize,
        presented: Vec<(usize, usize, f32)>,
        xinput: Vec<Gamepad>,
        hid: Vec<HidPad>,
    }

    impl Platform for Fake {
        fn poll(&mut self, _: &mut Vec<Event>) {}
        fn present(&mut self, f: &Frame) { self.presented.push((f.width, f.height, f.aspect)); }
        fn toggle_fullscreen(&mut self) {}
        fn set_title(&mut self, _: &str) {}
        fn focused(&self) -> bool { self.focused }
        fn key_held(&self, k: Key) -> bool { self.held.contains(&k) }
        fn gamepads(&mut self, out: &mut Vec<Gamepad>) { out.extend_from_slice(&self.xinput); }
        fn hid_pads(&mut self, out: &mut Vec<HidPad>) { out.extend(self.hid.iter().cloned()); }
        fn set_rumble(&mut self, _: usize, _: u8, _: u8) {}
        fn audio_queued(&mut self) -> Option<usize> { self.audio }
        fn audio_write(&mut self, s: &[i16]) { self.written += s.len() / 2; }
    }

    #[test]
    fn keyboard_layout() {
        let held = |keys: &'static [Key]| move |k: Key| keys.contains(&k);
        let p = keyboard_pad(&held(&[Key::Char('X'), Key::Enter, Key::Char('I'), Key::Right]));
        assert_eq!(p.buttons, btn::A | btn::START | btn::C_UP);
        assert_eq!((p.x, p.y), (80, 0));
        let p = keyboard_pad(&held(&[Key::Up, Key::Left]));
        assert_eq!((p.x, p.y), (-70, 70));
        let p = keyboard_pad(&held(&[Key::Down, Key::LShift]));
        assert_eq!((p.x, p.y), (0, -40));
        // d-pad on T F G H, opposite directions cancel
        let p = keyboard_pad(&held(&[Key::Char('T'), Key::Char('G'), Key::Char('F')]));
        assert_eq!(p.buttons, btn::D_LEFT);
    }

    #[test]
    fn xbox_layout() {
        let g = Gamepad { buttons: gp::SOUTH | gp::WEST | gp::START, lx: 32767, ly: 0, ry: 30000, lt: 255, ..Default::default() };
        let p = xinput_pad(&g);
        assert_eq!(p.buttons, btn::A | btn::B | btn::START | btn::C_UP | btn::Z);
        assert_eq!((p.x, p.y), (80, 0));
        // inside the dead zone: centered
        let p = xinput_pad(&Gamepad { lx: 5000, ly: -5000, ..Default::default() });
        assert_eq!((p.x, p.y), (0, 0));
    }

    #[test]
    fn ports_n64_adapters_first() {
        let mut f = Fake { focused: true, held: vec![Key::Char('X')], ..Default::default() };
        f.xinput.push(Gamepad { id: 2, buttons: gp::START, ..Default::default() });
        f.hid.push(HidPad { vendor: 0x289B, product: 0x0063, name: "N64".into(), path: "p1".into(),
            state: hid::HidState { buttons: 0b10, ..Default::default() } });
        let mut input = Input { user_maps: Vec::new(), ..Input::new() };
        let ports = input.read(&mut f);
        // port 1 = keyboard (A) + the N64 controller (B); port 2 = the Xbox pad
        assert_eq!(ports[0].unwrap().buttons, btn::A | btn::B);
        assert_eq!(ports[1].unwrap().buttons, btn::START);
        assert!(ports[2].is_none() && ports[3].is_none());
        assert_eq!(input.rumble_ids, [None, Some(2), None, None]);
        // not focused: nobody's pressing anything
        f.focused = false;
        assert!(input.read(&mut f).iter().all(|p| p.is_none()));
    }

    #[test]
    fn audio_converts_rate_and_keeps_level() {
        let mut a = AudioSync::new();
        // 1 second of 32 kHz sound becomes 48000 samples (give or take one)
        let input: Vec<i16> = (0..32000).flat_map(|i| { let v = (i % 100) as i16 * 100; [v, -v] }).collect();
        a.push(32000.0, &input[..32000], 1.0);
        a.push(32000.0, &input[32000..], 1.0);
        let n = a.out.len() / 2;
        assert!((47_998..=48_001).contains(&n), "{n}");
        // left and right stay separate
        assert!(a.out.chunks(2).all(|s| s[0] == -s[1]));
        // queue too empty: stretch (more output); too full: squeeze
        let mut b = AudioSync::new();
        assert!(b.ratio(0) > 1.0);
        let mut c = AudioSync::new();
        assert!(c.ratio(48_000) < 1.0);
    }

    #[test]
    fn aspect_options_and_keys() {
        assert_eq!(Aspect::parse("4:3").unwrap(), Aspect::Tv);
        assert_eq!(Aspect::parse("native").unwrap(), Aspect::Native);
        assert!(Aspect::parse("16:9").is_err());
        assert_eq!(parse_keys("10:F3, 20:p,30:pause,40:esc").unwrap(),
            vec![(10, Key::F(3)), (20, Key::Char('P')), (30, Key::Pause), (40, Key::Escape)]);
        assert!(parse_keys("10:F13").is_err());
        let o = Options::parse(&["game.z64".into(), "--aspect".into(), "native".into(), "--hidden".into()]).unwrap();
        assert_eq!(o.aspect, Aspect::Native);
        assert!(o.hidden);
        assert!(Options::parse(&["a.z64".into(), "--pif".into(), "x".into(), "--builtin-boot".into()]).is_err());
    }

    #[test]
    fn tv_shape_of_libultra_modes() {
        let mut vi = crate::vi::Vi::default();
        // NTSC LAN1 (320x240): H_VIDEO 108-748, V_VIDEO 37-511
        vi.h_video = (108 << 16) | 748;
        vi.v_video = (37 << 16) | 511;
        vi.v_total = 525;
        let a = tv_aspect(&vi);
        assert!((a - 4.0 / 3.0 * 240.0 / 237.0).abs() < 1e-4, "{a}");
        // nothing shown: plain 4:3
        vi.h_video = 0;
        assert_eq!(tv_aspect(&vi), 4.0 / 3.0);
    }

    /// The whole loop on a homebrew test ROM, no window and no sound: frames get shown,
    /// F3 flips the shape, P pauses and un-pauses, and every frame comes out of the VI.
    #[test]
    fn main_loop_runs_headless() {
        let rom = "tests/roms/nemu64/n64-systemtest.z64";
        let data = std::fs::read(rom).expect("tests/roms/nemu64/n64-systemtest.z64 (see README: Testing)");
        let mut m = Machine::new(data, RDRAM_8MB, crate::boot::BootRom::Builtin, None, None, false).unwrap();
        let mut o = Options::parse(&[rom.into(), "--hidden".into(), "--uncapped".into(), "--frames".into(), "30".into()]).unwrap();
        o.keys = parse_keys("10:F3,20:F3,25:P,25:P").unwrap();
        let mut f = Fake { audio: Some(0), ..Default::default() };
        let st = run(&mut f, &mut m, &o, "test");
        assert_eq!(st.emulated, 30);
        // one picture per frame (the last frame ends the run before it's shown), plus the
        // two F3 presses, which show the current picture again in its new shape
        assert_eq!(st.shown, 29);
        assert_eq!(f.presented.len(), 31);
        assert_eq!(st.log.iter().filter(|l| l.1.starts_with("picture")).count(), 2);
        assert_eq!(st.log.iter().filter(|l| l.0 == 25).map(|l| l.1.as_str()).collect::<Vec<_>>(), ["paused (P = keep playing)", "playing"]);
        // the shape between the two F3 presses is the native one
        let (w, h, a) = f.presented[15];
        assert!((a - w as f32 / h as f32).abs() < 1e-6);
        assert!(f.written > 0, "the speakers get (silent) sound so the queue stays level");
    }

    /// F5 saves a state (a hidden run keeps it in memory), F9 goes back to it.
    #[test]
    fn f5_saves_and_f9_loads() {
        let rom = "tests/roms/nemu64/n64-systemtest.z64";
        let data = std::fs::read(rom).expect("tests/roms/nemu64/n64-systemtest.z64 (see README: Testing)");
        let mut m = Machine::new(data, RDRAM_8MB, crate::boot::BootRom::Builtin, None, None, false).unwrap();
        let mut o = Options::parse(&[rom.into(), "--hidden".into(), "--uncapped".into(), "--frames".into(), "30".into()]).unwrap();
        o.keys = parse_keys("5:F9,10:F5,20:F9").unwrap();
        let mut f = Fake { audio: Some(0), ..Default::default() };
        let st = run(&mut f, &mut m, &o, "test");
        assert_eq!(st.emulated, 30);
        let said: Vec<(u64, &str)> = st.log.iter().map(|l| (l.0, l.1.as_str())).collect();
        assert_eq!(said, [(5, "couldn't load the state: there's no saved state for this game yet (F5 saves one)"),
            (10, "state saved (F9 = load it)"), (20, "state loaded")]);
        // the console went back 10 frames at frame 20, so it has really run 20
        assert_eq!(m.n64.bus.vi.frames, 20);
    }
}
