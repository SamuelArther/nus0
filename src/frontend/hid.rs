//! Real N64 controllers on USB: adapters like raphnet's or Mayflash's turn an original
//! N64 controller into a plain USB "HID" game controller. Windows reads those for us
//! (no drivers needed); this file finds them, reads them, and turns what they report
//! (button numbers, a hat for the d-pad, axes for the stick) back into N64 buttons.
//!
//! Every adapter numbers its buttons differently, so each known one has a small map
//! (written in the same little language as ~/.nus0/controllers.txt, see `PadMap::parse`).
//! An adapter we don't know gets the raphnet layout, the most common one, and
//! `nus0 pads --watch` shows what each button reports so a map can be written for it.
//!
//! The mapping part (top of the file) is plain Rust and works everywhere. Reading the
//! devices (bottom) talks to Windows' hid.dll and setupapi.dll directly, no crates.

use crate::pif::Pad;

/// N64 controller buttons, the way the joybus "read" command reports them.
pub mod n64 {
    pub const A: u16 = 0x8000;
    pub const B: u16 = 0x4000;
    pub const Z: u16 = 0x2000;
    pub const START: u16 = 0x1000;
    pub const D_UP: u16 = 0x0800;
    pub const D_DOWN: u16 = 0x0400;
    pub const D_LEFT: u16 = 0x0200;
    pub const D_RIGHT: u16 = 0x0100;
    pub const L: u16 = 0x0020;
    pub const R: u16 = 0x0010;
    pub const C_UP: u16 = 0x0008;
    pub const C_DOWN: u16 = 0x0004;
    pub const C_LEFT: u16 = 0x0002;
    pub const C_RIGHT: u16 = 0x0001;
}

/// What a HID game controller is reporting right now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HidState {
    /// bit n = button n+1 (HID numbers buttons from 1)
    pub buttons: u64,
    /// X, Y, Z, Rx, Ry, Rz, each -1.0 (left/up) to 1.0 (right/down); 0 = not there
    pub axes: [f32; 6],
    /// the hat switch: 0 = up, 1 = up-right, 2 = right ... 7 = up-left; None = centered
    pub hat: Option<u8>,
}

/// Where one N64 button comes from on the USB side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Src {
    /// HID button number (1, 2, 3...)
    Button(u8),
    /// the hat pushed this way: 0 up, 2 right, 4 down, 6 left
    Hat(u8),
    /// an axis pushed more than halfway: (axis 0-5, true = the + side)
    Axis(u8, bool),
}

/// How one adapter's report turns into an N64 controller.
#[derive(Clone, Debug, PartialEq)]
pub struct PadMap {
    pub name: String,
    pub binds: Vec<(u16, Src)>,
    /// the stick's two axes: (axis 0-5, flip it?)
    pub stick: [(u8, bool); 2],
    /// how far the N64 stick goes when the USB axis is pushed all the way. Original
    /// controllers reach about 80 (n64brew: Joybus controller, analog stick).
    pub range: f32,
    /// a dead zone in the middle, as a fraction of the full push (0 = none: a real N64
    /// stick is already centered by its own hardware)
    pub deadzone: f32,
}

const AXES: [&str; 6] = ["x", "y", "z", "rx", "ry", "rz"];

const BUTTON_NAMES: &[(&str, u16)] = &[
    ("a", n64::A), ("b", n64::B), ("z", n64::Z), ("start", n64::START),
    ("dup", n64::D_UP), ("ddown", n64::D_DOWN), ("dleft", n64::D_LEFT), ("dright", n64::D_RIGHT),
    ("l", n64::L), ("r", n64::R),
    ("cup", n64::C_UP), ("cdown", n64::C_DOWN), ("cleft", n64::C_LEFT), ("cright", n64::C_RIGHT),
];

impl PadMap {
    /// Read a map. One setting per line, `#` starts a comment:
    ///
    /// ```text
    /// name  = raphnet N64 adapter
    /// a     = b1            # HID button 1
    /// dup   = b11 hat-up    # either one works
    /// cup   = -rz           # the Rz axis pushed past halfway to the - side
    /// stick = x -y          # stick left/right is X, up/down is Y flipped
    /// range = 80            # optional (default 80)
    /// deadzone = 0.1        # optional (default 0)
    /// ```
    ///
    /// Buttons: a b z start l r dup ddown dleft dright cup cdown cleft cright.
    /// Sources: bN (HID button N), hat-up/hat-down/hat-left/hat-right, +AXIS / -AXIS
    /// (axes x y z rx ry rz).
    pub fn parse(text: &str) -> Result<PadMap, String> {
        let mut m = PadMap { name: String::new(), binds: Vec::new(), stick: [(0, false), (1, true)], range: 80.0, deadzone: 0.0 };
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap().trim();
            if line.is_empty() { continue; }
            let bad = |what: &str| format!("line {}: {what}", n + 1);
            let (key, val) = line.split_once('=').ok_or_else(|| bad("expected name = value"))?;
            let (key, val) = (key.trim().to_ascii_lowercase(), val.trim());
            let axis = |s: &str| -> Result<(u8, bool), String> {
                let (flip, name) = match s.strip_prefix('-') { Some(r) => (true, r), None => (false, s.trim_start_matches('+')) };
                let i = AXES.iter().position(|a| a.eq_ignore_ascii_case(name)).ok_or_else(|| bad(&format!("unknown axis \"{s}\"")))?;
                Ok((i as u8, flip))
            };
            match key.as_str() {
                "name" => m.name = val.to_string(),
                "range" => m.range = val.parse().map_err(|_| bad("range is a number"))?,
                "deadzone" => m.deadzone = val.parse().map_err(|_| bad("deadzone is a number"))?,
                "stick" => {
                    let v: Vec<&str> = val.split_whitespace().collect();
                    if v.len() != 2 { return Err(bad("stick needs two axes, like: stick = x -y")); }
                    m.stick = [axis(v[0])?, axis(v[1])?];
                }
                k => {
                    let bit = BUTTON_NAMES.iter().find(|(n, _)| *n == k).map(|b| b.1).ok_or_else(|| bad(&format!("unknown N64 button \"{k}\"")))?;
                    for s in val.split_whitespace() {
                        let s = s.to_ascii_lowercase();
                        let src = if let Some(num) = s.strip_prefix('b') {
                            Src::Button(num.parse().ok().filter(|&b| (1..=64).contains(&b)).ok_or_else(|| bad(&format!("bad button \"{s}\"")))?)
                        } else if let Some(dir) = s.strip_prefix("hat-") {
                            Src::Hat(match dir { "up" => 0, "right" => 2, "down" => 4, "left" => 6, _ => return Err(bad(&format!("bad hat direction \"{s}\""))) })
                        } else if s.starts_with('+') || s.starts_with('-') {
                            let (a, minus) = axis(&s)?;
                            Src::Axis(a, !minus)
                        } else {
                            return Err(bad(&format!("can't understand \"{s}\" (try b3, hat-up or -rz)")));
                        };
                        m.binds.push((bit, src));
                    }
                }
            }
        }
        Ok(m)
    }

    /// Turn a report into N64 buttons and stick.
    pub fn apply(&self, s: &HidState) -> Pad {
        let mut buttons = 0u16;
        for &(bit, src) in &self.binds {
            let on = match src {
                Src::Button(b) => s.buttons >> (b - 1) & 1 != 0,
                // a diagonal on the hat counts for both its directions
                Src::Hat(d) => s.hat.is_some_and(|h| (h + 8 - d) % 8 <= 1 || (d + 8 - h) % 8 <= 1),
                Src::Axis(a, plus) => { let v = s.axes[a as usize]; if plus { v > 0.5 } else { v < -0.5 } }
            };
            if on { buttons |= bit; }
        }
        let stick = |(a, flip): (u8, bool)| {
            let mut v = s.axes[a as usize];
            if flip { v = -v; }
            if v.abs() < self.deadzone { v = 0.0; }
            (v * self.range).round().clamp(-128.0, 127.0) as i8
        };
        Pad { buttons: no_opposites(buttons), x: stick(self.stick[0]), y: stick(self.stick[1]), connected: true }
    }
}

/// A real d-pad can't press up and down (or left and right) at once.
pub fn no_opposites(mut b: u16) -> u16 {
    if b & (n64::D_LEFT | n64::D_RIGHT) == n64::D_LEFT | n64::D_RIGHT { b &= !(n64::D_LEFT | n64::D_RIGHT); }
    if b & (n64::D_UP | n64::D_DOWN) == n64::D_UP | n64::D_DOWN { b &= !(n64::D_UP | n64::D_DOWN); }
    b
}

/// The adapters we know: (vendor id, product id or None = all of that vendor's, map).
/// The layouts come from the adapters' own manuals and the community controller
/// databases (button numbers only; they're facts about the hardware).
const KNOWN: &[(u16, Option<u16>, &str)] = &[
    // raphnet-tech GC/N64 to USB (v3 and later, all models): A B Z Start L R, then the
    // C buttons, then the d-pad, as buttons 1-14.
    (0x289B, None, "name = raphnet N64 to USB
        a = b1
        b = b2
        z = b3
        start = b4
        l = b5
        r = b6
        cup = b7
        cdown = b8
        cleft = b9
        cright = b10
        dup = b11
        ddown = b12
        dleft = b13
        dright = b14
        stick = x -y"),
    // Mayflash N64 adapter, first version ("USB GamePad" 0E8F:3013): the C buttons are an axis pair.
    (0x0E8F, Some(0x3013), "name = Mayflash N64 adapter (rev 1)
        a = b2
        b = b3
        z = b9
        start = b10
        l = b7
        r = b8
        dup = b13
        ddown = b15
        dleft = b16
        dright = b14
        cup = -z
        cdown = +z
        cleft = +rz
        cright = -rz
        stick = x -y"),
    // Mayflash N64 adapter, second version (0079:1879)
    (0x0079, Some(0x1879), "name = Mayflash N64 adapter (rev 2)
        a = b2
        b = b3
        z = b10
        start = b9
        l = b7
        r = b8
        dup = b13
        ddown = b15
        dleft = b16
        dright = b14
        cup = -z
        cdown = +z
        cleft = +rz
        cright = -rz
        stick = x -y"),
    // Mayflash N64 adapter MF103 (2F24:00F5): d-pad on the hat
    (0x2F24, Some(0x00F5), "name = Mayflash N64 adapter MF103
        a = b3
        b = b2
        z = b7
        start = b10
        l = b5
        r = b6
        dup = hat-up
        ddown = hat-down
        dleft = hat-left
        dright = hat-right
        cup = -rz
        cdown = +rz
        cleft = -z
        cright = +z
        stick = x -y"),
    // Hyperkin N64 adapter (0079:954E)
    (0x0079, Some(0x954E), "name = Hyperkin N64 adapter
        a = b2
        b = b3
        z = b5
        start = b10
        l = b8
        r = b6
        dup = hat-up
        ddown = hat-down
        dleft = hat-left
        dright = hat-right
        cup = -z
        cdown = +z
        cleft = -rz
        cright = +rz
        stick = x -y"),
];

/// Any other game controller: the raphnet layout, and the hat as the d-pad as well.
const GENERIC: &str = "name = game controller (raphnet layout; see nus0 pads --watch)
    a = b1
    b = b2
    z = b3
    start = b4
    l = b5
    r = b6
    cup = b7
    cdown = b8
    cleft = b9
    cright = b10
    dup = b11 hat-up
    ddown = b12 hat-down
    dleft = b13 hat-left
    dright = b14 hat-right
    stick = x -y";

/// Maps from the user's file (~/.nus0/controllers.txt). Sections start with
/// `[VVVV:PPPP]` (hex vendor:product; `[VVVV:*]` for all of a vendor's) and hold a map.
pub fn parse_user_maps(text: &str) -> Result<Vec<(u16, Option<u16>, PadMap)>, String> {
    let mut out = Vec::new();
    let mut cur: Option<(u16, Option<u16>, String)> = None;
    let finish = |cur: Option<(u16, Option<u16>, String)>, out: &mut Vec<(u16, Option<u16>, PadMap)>| -> Result<(), String> {
        if let Some((v, p, body)) = cur {
            let m = PadMap::parse(&body).map_err(|e| format!("[{v:04X}:{}] {e}", p.map_or("*".into(), |p| format!("{p:04X}"))))?;
            out.push((v, p, m));
        }
        Ok(())
    };
    for line in text.lines() {
        let t = line.split('#').next().unwrap().trim();
        if let Some(sec) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            finish(cur.take(), &mut out)?;
            let (v, p) = sec.split_once(':').ok_or(format!("bad section [{sec}] (try [289B:0063])"))?;
            let v = u16::from_str_radix(v.trim(), 16).map_err(|_| format!("bad vendor id in [{sec}]"))?;
            let p = match p.trim() { "*" => None, p => Some(u16::from_str_radix(p, 16).map_err(|_| format!("bad product id in [{sec}]"))?) };
            cur = Some((v, p, String::new()));
        } else if let Some((_, _, body)) = &mut cur {
            body.push_str(line);
            body.push('\n');
        } else if !t.is_empty() {
            return Err(format!("\"{t}\" is outside a [VVVV:PPPP] section"));
        }
    }
    finish(cur, &mut out)?;
    Ok(out)
}

/// The map for a device: the user's own first, then the known adapters, then the generic one.
pub fn map_for(vendor: u16, product: u16, user: &[(u16, Option<u16>, PadMap)]) -> PadMap {
    let fits = |v: u16, p: Option<u16>| v == vendor && p.is_none_or(|p| p == product);
    if let Some((_, _, m)) = user.iter().find(|(v, p, _)| fits(*v, *p)) { return m.clone(); }
    let text = KNOWN.iter().find(|(v, p, _)| fits(*v, *p)).map_or(GENERIC, |k| k.2);
    PadMap::parse(text).expect("built-in controller maps are valid")
}

/// Is this a known N64 adapter (rather than some other game controller)?
pub fn is_known_adapter(vendor: u16, product: u16) -> bool {
    KNOWN.iter().any(|(v, p, _)| *v == vendor && p.is_none_or(|p| p == product))
}

/// The user's controller maps file.
pub fn user_maps_path() -> Option<std::path::PathBuf> {
    super::nus0_dir().map(|d| d.join("controllers.txt"))
}

pub fn load_user_maps() -> Vec<(u16, Option<u16>, PadMap)> {
    let Some(path) = user_maps_path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    parse_user_maps(&text).unwrap_or_else(|e| { eprintln!("[nus0] {}: {e}", path.display()); Vec::new() })
}

// ======================================================================================
// Windows: finding and reading HID game controllers
// ======================================================================================

/// One controller that's plugged in.
#[derive(Clone, Debug)]
pub struct HidPad {
    pub vendor: u16,
    pub product: u16,
    pub name: String,
    pub state: HidState,
    /// unique per device (Windows' device path), so the same controller keeps its port
    pub path: String,
}

#[cfg(windows)]
pub use win::{list_all, HidReader, Info};

#[cfg(not(windows))]
pub struct Info { pub vendor: u16, pub product: u16, pub page: u16, pub usage: u16, pub name: String }
#[cfg(not(windows))]
pub fn list_all() -> Vec<Info> { Vec::new() }
#[cfg(not(windows))]
pub struct HidReader;
#[cfg(not(windows))]
impl HidReader {
    pub fn start() -> HidReader { HidReader }
    pub fn pads(&self) -> Vec<HidPad> { Vec::new() }
}

#[cfg(windows)]
mod win {
    use super::{HidPad, HidState};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Handle = *mut c_void;
    const INVALID: Handle = -1isize as Handle;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Guid { d1: u32, d2: u16, d3: u16, d4: [u8; 8] }

    #[repr(C)]
    struct InterfaceData { size: u32, class: Guid, flags: u32, reserved: usize }

    #[repr(C)]
    #[derive(Default)]
    struct Attributes { size: u32, vendor: u16, product: u16, version: u16 }

    /// HIDP_CAPS
    #[repr(C)]
    #[derive(Default)]
    struct Caps {
        usage: u16, usage_page: u16, input_len: u16, output_len: u16, feature_len: u16,
        reserved: [u16; 17],
        link_nodes: u16, input_button_caps: u16, input_value_caps: u16, rest: [u16; 7],
    }

    /// HIDP_VALUE_CAPS (72 bytes). For a non-range one, `usage_min` is its Usage.
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct ValueCaps {
        usage_page: u16, report_id: u8, is_alias: u8, bit_field: u16, link_collection: u16,
        link_usage: u16, link_usage_page: u16, is_range: u8, is_string_range: u8,
        is_designator_range: u8, is_absolute: u8, has_null: u8, reserved: u8,
        bit_size: u16, report_count: u16, reserved2: [u16; 5], units_exp: u32, units: u32,
        logical_min: i32, logical_max: i32, physical_min: i32, physical_max: i32,
        usage_min: u16, usage_max: u16, rest: [u16; 6],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void, disp: u32, flags: u32, template: Handle) -> Handle;
        fn ReadFile(h: Handle, buf: *mut u8, len: u32, read: *mut u32, ov: *mut c_void) -> i32;
        fn CloseHandle(h: Handle) -> i32;
        fn CancelIoEx(h: Handle, ov: *mut c_void) -> i32;
    }

    #[link(name = "hid", kind = "raw-dylib")]
    unsafe extern "system" {
        fn HidD_GetHidGuid(g: *mut Guid);
        fn HidD_GetAttributes(h: Handle, a: *mut Attributes) -> u8;
        fn HidD_GetPreparsedData(h: Handle, pp: *mut isize) -> u8;
        fn HidD_FreePreparsedData(pp: isize) -> u8;
        fn HidD_GetProductString(h: Handle, buf: *mut u16, len: u32) -> u8;
        fn HidP_GetCaps(pp: isize, caps: *mut Caps) -> i32;
        fn HidP_GetValueCaps(kind: i32, caps: *mut ValueCaps, len: *mut u16, pp: isize) -> i32;
        fn HidP_GetUsages(kind: i32, page: u16, link: u16, list: *mut u16, len: *mut u32, pp: isize, report: *mut u8, report_len: u32) -> i32;
        fn HidP_GetUsageValue(kind: i32, page: u16, link: u16, usage: u16, value: *mut u32, pp: isize, report: *mut u8, report_len: u32) -> i32;
        fn HidP_MaxUsageListLength(kind: i32, page: u16, pp: isize) -> u32;
    }

    #[link(name = "setupapi", kind = "raw-dylib")]
    unsafe extern "system" {
        fn SetupDiGetClassDevsW(guid: *const Guid, enumerator: *const u16, parent: *mut c_void, flags: u32) -> isize;
        fn SetupDiEnumDeviceInterfaces(set: isize, info: *mut c_void, guid: *const Guid, index: u32, data: *mut InterfaceData) -> i32;
        fn SetupDiGetDeviceInterfaceDetailW(set: isize, data: *mut InterfaceData, detail: *mut u8, size: u32, needed: *mut u32, info: *mut c_void) -> i32;
        fn SetupDiDestroyDeviceInfoList(set: isize) -> i32;
    }

    const HIDP_STATUS_SUCCESS: i32 = 0x0011_0000;
    const INPUT: i32 = 0; // HidP_Input
    const GENERIC_READ: u32 = 0x8000_0000;
    const SHARE_RW: u32 = 3;
    const OPEN_EXISTING: u32 = 3;

    fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

    /// The device paths of every HID device plugged in right now.
    fn hid_paths() -> Vec<String> {
        let mut out = Vec::new();
        unsafe {
            let mut guid = Guid::default();
            HidD_GetHidGuid(&mut guid);
            let set = SetupDiGetClassDevsW(&guid, std::ptr::null(), std::ptr::null_mut(), 0x12 /* PRESENT | DEVICEINTERFACE */);
            if set == -1 { return out; }
            for i in 0.. {
                let mut d = InterfaceData { size: std::mem::size_of::<InterfaceData>() as u32, class: Guid::default(), flags: 0, reserved: 0 };
                if SetupDiEnumDeviceInterfaces(set, std::ptr::null_mut(), &guid, i, &mut d) == 0 { break; }
                let mut needed = 0u32;
                SetupDiGetDeviceInterfaceDetailW(set, &mut d, std::ptr::null_mut(), 0, &mut needed, std::ptr::null_mut());
                if needed < 8 { continue; }
                // SP_DEVICE_INTERFACE_DETAIL_DATA_W: a u32 size (8 on 64-bit Windows), then the path
                let mut buf = vec![0u64; needed as usize / 8 + 1];
                let p = buf.as_mut_ptr() as *mut u8;
                *(p as *mut u32) = if cfg!(target_pointer_width = "64") { 8 } else { 6 };
                if SetupDiGetDeviceInterfaceDetailW(set, &mut d, p, needed, std::ptr::null_mut(), std::ptr::null_mut()) == 0 { continue; }
                let path = p.add(4) as *const u16;
                let len = (0..).take_while(|&k| *path.add(k) != 0).count();
                out.push(String::from_utf16_lossy(std::slice::from_raw_parts(path, len)));
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        out
    }

    /// Everything needed to read one controller (lives on its reader thread).
    struct Device {
        h: Handle,
        pp: isize,
        report_len: usize,
        /// (usage 0x30-0x35 or 0x39 hat, its value caps)
        values: Vec<(u16, ValueCaps)>,
        max_buttons: u32,
    }
    unsafe impl Send for Device {}

    impl Device {
        /// Open it if it's a game controller (joystick or gamepad). Returns the device and
        /// its (vendor, product, name).
        fn open(path: &str) -> Option<(Device, u16, u16, String)> {
            // Controllers that also speak XInput show up here too; XInput reads those.
            if path.to_ascii_lowercase().contains("ig_") { return None; }
            let info = query(path)?;
            if !(info.page == 1 && (info.usage == 4 || info.usage == 5)) { return None; }
            let (vendor, product, name) = (info.vendor, info.product, info.name);
            unsafe {
                let w = wide(path);
                let h = CreateFileW(w.as_ptr(), GENERIC_READ, SHARE_RW, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut());
                if h == INVALID { return None; }
                let mut pp = 0isize;
                if HidD_GetPreparsedData(h, &mut pp) == 0 { CloseHandle(h); return None; }
                let mut caps = Caps::default();
                HidP_GetCaps(pp, &mut caps);
                let mut n = caps.input_value_caps;
                let mut vc = vec![ValueCaps::default(); n as usize];
                if n > 0 && HidP_GetValueCaps(INPUT, vc.as_mut_ptr(), &mut n, pp) != HIDP_STATUS_SUCCESS { n = 0; }
                let mut values = Vec::new();
                for c in &vc[..n as usize] {
                    if c.usage_page != 1 { continue; }
                    let (lo, hi) = if c.is_range != 0 { (c.usage_min, c.usage_max) } else { (c.usage_min, c.usage_min) };
                    for u in lo..=hi {
                        if (0x30..=0x35).contains(&u) || u == 0x39 { values.push((u, *c)); }
                    }
                }
                let max_buttons = HidP_MaxUsageListLength(INPUT, 9, pp);
                Some((Device { h, pp, report_len: caps.input_len as usize, values, max_buttons }, vendor, product, name))
            }
        }

        /// Read one report (waits for it) and update `s`. False = the device is gone.
        fn read(&mut self, s: &mut HidState, buf: &mut [u8]) -> bool {
            unsafe {
                let mut got = 0u32;
                if ReadFile(self.h, buf.as_mut_ptr(), self.report_len as u32, &mut got, std::ptr::null_mut()) == 0 { return false; }
                let (len, rep) = (got, buf.as_mut_ptr());
                let mut list = vec![0u16; self.max_buttons.max(1) as usize];
                let mut n = list.len() as u32;
                if HidP_GetUsages(INPUT, 9, 0, list.as_mut_ptr(), &mut n, self.pp, rep, len) == HIDP_STATUS_SUCCESS {
                    s.buttons = 0;
                    for &u in &list[..n as usize] { if (1..=64).contains(&u) { s.buttons |= 1 << (u - 1); } }
                }
                for (u, c) in &self.values {
                    let mut raw = 0u32;
                    // (a report that doesn't carry this value says so: keep the old one)
                    if HidP_GetUsageValue(INPUT, 1, c.link_collection, *u, &mut raw, self.pp, rep, len) != HIDP_STATUS_SUCCESS { continue; }
                    let bits = (c.bit_size as u32).clamp(1, 32);
                    let (mut lo, mut hi) = (c.logical_min as i64, c.logical_max as i64);
                    // a signed field comes back as raw bits: sign-extend it
                    let v = if lo < 0 && bits < 32 { let sh = 32 - bits; ((raw << sh) as i32 >> sh) as i64 }
                            else if lo < 0 { raw as i32 as i64 } else { raw as i64 };
                    if hi <= lo { lo = 0; hi = (1i64 << bits) - 1; } // no range given: the whole field
                    if *u == 0x39 {
                        let steps = hi - lo + 1;
                        s.hat = (v >= lo && v <= hi && steps >= 4).then(|| (((v - lo) * 8 / steps) & 7) as u8);
                    } else {
                        let t = ((v - lo) as f32 / (hi - lo) as f32 * 2.0 - 1.0).clamp(-1.0, 1.0);
                        s.axes[(*u - 0x30) as usize] = t;
                    }
                }
                true
            }
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            unsafe { HidD_FreePreparsedData(self.pp); CloseHandle(self.h); }
        }
    }

    /// What a HID device is: its ids, name and top-level usage (page 1 usage 4 =
    /// joystick, 5 = gamepad, 6 = keyboard, 2 = mouse).
    pub struct Info { pub vendor: u16, pub product: u16, pub page: u16, pub usage: u16, pub name: String }

    /// Ask a device what it is, without opening it for reading (allowed for any device,
    /// even keyboards and mice).
    fn query(path: &str) -> Option<Info> {
        unsafe {
            let w = wide(path);
            let q = CreateFileW(w.as_ptr(), 0, SHARE_RW, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut());
            if q == INVALID { return None; }
            let mut pp = 0isize;
            let mut caps = Caps::default();
            let ok = HidD_GetPreparsedData(q, &mut pp) != 0 && HidP_GetCaps(pp, &mut caps) == HIDP_STATUS_SUCCESS;
            if pp != 0 { HidD_FreePreparsedData(pp); }
            let mut attr = Attributes { size: std::mem::size_of::<Attributes>() as u32, ..Default::default() };
            HidD_GetAttributes(q, &mut attr);
            let mut name = [0u16; 128];
            let name = if HidD_GetProductString(q, name.as_mut_ptr(), 256) != 0 {
                let n = name.iter().position(|&c| c == 0).unwrap_or(128);
                String::from_utf16_lossy(&name[..n]).trim().to_string()
            } else { String::new() };
            CloseHandle(q);
            ok.then_some(Info { vendor: attr.vendor, product: attr.product, page: caps.usage_page, usage: caps.usage, name })
        }
    }

    /// Every HID device plugged in (for `nus0 pads --all`).
    pub fn list_all() -> Vec<Info> {
        hid_paths().iter().filter_map(|p| query(p)).collect()
    }

    struct Slot { pad: HidPad, alive: bool, h: usize }

    /// Watches for controllers being plugged in and reads each on its own thread (a
    /// read waits until the controller sends something, so it can't be on the game's thread).
    pub struct HidReader {
        slots: Arc<Mutex<Vec<Slot>>>,
        stop: Arc<AtomicBool>,
    }

    impl HidReader {
        pub fn start() -> HidReader {
            let slots: Arc<Mutex<Vec<Slot>>> = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (s2, stop2) = (slots.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop2.load(Ordering::Relaxed) {
                    for path in hid_paths() {
                        if s2.lock().unwrap().iter().any(|s| s.alive && s.pad.path == path) { continue; }
                        let Some((mut dev, vendor, product, name)) = Device::open(&path) else { continue };
                        let pad = HidPad { vendor, product, name, state: HidState::default(), path: path.clone() };
                        {
                            let mut v = s2.lock().unwrap();
                            v.retain(|s| s.alive);
                            v.push(Slot { pad, alive: true, h: dev.h as usize });
                        }
                        let (s3, stop3) = (s2.clone(), stop2.clone());
                        std::thread::spawn(move || {
                            let mut buf = vec![0u8; dev.report_len.max(1)];
                            let mut st = HidState::default();
                            loop {
                                let ok = !stop3.load(Ordering::Relaxed) && dev.read(&mut st, &mut buf);
                                let mut v = s3.lock().unwrap();
                                let Some(slot) = v.iter_mut().find(|s| s.alive && s.pad.path == path) else { break };
                                if !ok { slot.alive = false; break; }
                                slot.pad.state = st;
                            }
                        });
                    }
                    // look for newly plugged-in controllers every 2 seconds
                    for _ in 0..20 { if stop2.load(Ordering::Relaxed) { return; } std::thread::sleep(Duration::from_millis(100)); }
                }
            });
            HidReader { slots, stop }
        }

        /// The controllers plugged in right now, in the order they were found.
        pub fn pads(&self) -> Vec<HidPad> {
            self.slots.lock().unwrap().iter().filter(|s| s.alive).map(|s| s.pad.clone()).collect()
        }
    }

    impl Drop for HidReader {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // wake up reads that are waiting
            for s in self.slots.lock().unwrap().iter() { if s.alive { unsafe { CancelIoEx(s.h as Handle, std::ptr::null_mut()); } } }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(buttons: &[u8], axes: [f32; 6], hat: Option<u8>) -> HidState {
        HidState { buttons: buttons.iter().fold(0, |b, &n| b | 1 << (n - 1)), axes, hat }
    }

    #[test]
    fn built_in_maps_parse() {
        for (v, p, text) in KNOWN {
            let m = PadMap::parse(text).unwrap();
            assert!(!m.name.is_empty(), "{v:04X}:{p:?}");
            // every N64 button is mapped
            let all = m.binds.iter().fold(0u16, |a, b| a | b.0);
            assert_eq!(all, 0xFF3F, "{}", m.name);
        }
        PadMap::parse(GENERIC).unwrap();
    }

    #[test]
    fn raphnet_buttons_and_stick() {
        let m = map_for(0x289B, 0x0060, &[]);
        assert_eq!(m.name, "raphnet N64 to USB");
        let p = m.apply(&st(&[1, 4, 7, 14], [1.0, -1.0, 0.0, 0.0, 0.0, 0.0], None));
        assert_eq!(p.buttons, n64::A | n64::START | n64::C_UP | n64::D_RIGHT);
        assert_eq!((p.x, p.y), (80, 80)); // right, and up (HID up is -1)
        let p = m.apply(&st(&[], [-0.5, 0.25, 0.0, 0.0, 0.0, 0.0], None));
        assert_eq!((p.x, p.y, p.buttons), (-40, -20, 0));
    }

    #[test]
    fn hat_and_axis_buttons() {
        let m = map_for(0x2F24, 0x00F5, &[]);
        // hat up-right = d-pad up + right; Rz pushed up = C-up
        let p = m.apply(&st(&[3], [0.0, 0.0, 0.0, 0.0, 0.0, -0.9], Some(1)));
        assert_eq!(p.buttons, n64::A | n64::D_UP | n64::D_RIGHT | n64::C_UP);
        // centered hat, small axis push: nothing
        let p = m.apply(&st(&[], [0.0, 0.0, 0.3, 0.0, 0.0, 0.0], None));
        assert_eq!(p.buttons, 0);
        // unknown device: generic map (hat works as the d-pad)
        let g = map_for(0x1234, 0x5678, &[]);
        assert_eq!(g.apply(&st(&[], [0.0; 6], Some(4))).buttons, n64::D_DOWN);
        assert!(!is_known_adapter(0x1234, 0x5678) && is_known_adapter(0x289B, 0x0001));
    }

    #[test]
    fn user_file_wins() {
        let text = "# my adapter\n[1234:5678]\nname = mine\na = b9\nstick = rx ry\nrange = 100\n[289B:*]\nname = my raphnet\nb = hat-left\n";
        let user = parse_user_maps(text).unwrap();
        assert_eq!(user.len(), 2);
        let m = map_for(0x1234, 0x5678, &user);
        assert_eq!(m.name, "mine");
        let p = m.apply(&st(&[9], [0.0, 0.0, 0.0, 1.0, 1.0, 0.0], None));
        assert_eq!((p.buttons, p.x, p.y), (n64::A, 100, 100));
        assert_eq!(map_for(0x289B, 0x0099, &user).name, "my raphnet");
        assert!(parse_user_maps("a = b1").is_err());
        assert!(PadMap::parse("q = b1").is_err());
        assert!(PadMap::parse("a = b0").is_err());
        assert!(PadMap::parse("a = -w").is_err());
    }

    #[test]
    fn opposite_directions_cancel() {
        assert_eq!(no_opposites(n64::D_LEFT | n64::D_RIGHT | n64::A), n64::A);
        assert_eq!(no_opposites(n64::D_UP | n64::D_DOWN | n64::D_LEFT), n64::D_LEFT);
    }
}
