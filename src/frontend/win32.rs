//! The Windows backend: our own window, picture, sound and controller layer, talking
//! straight to Windows. No SDL, no winit, no crates. Everything here is built into every
//! Windows PC:
//!   user32   - the window + keyboard
//!   gdi32    - drawing the picture (StretchDIBits scales it up to the window)
//!   winmm    - sound out (waveOut) and a precise sleep timer
//!   xinput   - Xbox-style controllers (loaded only if it's there)
//!
//! We describe each Windows function ourselves (`unsafe extern "system"`), exactly like
//! main.rs does for the clock.

use super::hid::{HidPad, HidReader};
use super::{Event, Frame, Gamepad, Key, Platform, Presenter, AUDIO_RATE};
use std::cell::RefCell;
use std::ffi::c_void;

type Hwnd = *mut c_void;
type Handle = *mut c_void;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Rect { left: i32, top: i32, right: i32, bottom: i32 }

#[repr(C)]
struct WndClassExW {
    size: u32, style: u32,
    wndproc: extern "system" fn(Hwnd, u32, usize, isize) -> isize,
    cls_extra: i32, wnd_extra: i32,
    instance: Handle, icon: Handle, cursor: Handle, background: Handle,
    menu_name: *const u16, class_name: *const u16, icon_small: Handle,
}

#[repr(C)]
struct Msg { hwnd: Hwnd, message: u32, wparam: usize, lparam: isize, time: u32, pt_x: i32, pt_y: i32, private: u32 }

#[repr(C)]
#[derive(Default)]
struct BitmapInfoHeader {
    size: u32, width: i32, height: i32, planes: u16, bit_count: u16, compression: u32,
    size_image: u32, x_ppm: i32, y_ppm: i32, clr_used: u32, clr_important: u32,
}

#[repr(C)]
#[derive(Default)]
struct MonitorInfo { size: u32, monitor: Rect, work: Rect, flags: u32 }

#[repr(C)]
struct WaveFormatEx { format_tag: u16, channels: u16, samples_per_sec: u32, avg_bytes_per_sec: u32, block_align: u16, bits_per_sample: u16, extra: u16 }

#[repr(C)]
struct WaveHdr { data: *mut i16, buffer_length: u32, bytes_recorded: u32, user: usize, flags: u32, loops: u32, next: *mut c_void, reserved: usize }

#[repr(C)]
#[derive(Default)]
struct XInputState { packet: u32, buttons: u16, lt: u8, rt: u8, lx: i16, ly: i16, rx: i16, ry: i16 }

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn LoadLibraryW(name: *const u16) -> Handle;
    fn GetProcAddress(module: Handle, name: *const u8) -> *mut c_void;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassExW(wc: *const WndClassExW) -> u16;
    fn CreateWindowExW(ex: u32, class: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: Hwnd, menu: Handle, inst: Handle, param: *mut c_void) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn PeekMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn SetWindowTextW(hwnd: Hwnd, text: *const u16) -> i32;
    fn GetClientRect(hwnd: Hwnd, r: *mut Rect) -> i32;
    fn AdjustWindowRectEx(r: *mut Rect, style: u32, menu: i32, ex: u32) -> i32;
    fn LoadCursorW(inst: Handle, id: usize) -> Handle;
    fn GetDC(hwnd: Hwnd) -> Handle;
    fn ReleaseDC(hwnd: Hwnd, dc: Handle) -> i32;
    fn GetAsyncKeyState(vk: i32) -> i16;
    fn GetForegroundWindow() -> Hwnd;
    fn SetProcessDpiAwarenessContext(ctx: isize) -> i32;
    fn GetDpiForWindow(hwnd: Hwnd) -> u32;
    fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, value: isize) -> isize;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn GetWindowRect(hwnd: Hwnd, r: *mut Rect) -> i32;
    fn MonitorFromWindow(hwnd: Hwnd, flags: u32) -> Handle;
    fn GetMonitorInfoW(mon: Handle, info: *mut MonitorInfo) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn ShowCursor(show: i32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn StretchDIBits(dc: Handle, x: i32, y: i32, w: i32, h: i32, sx: i32, sy: i32, sw: i32, sh: i32, bits: *const c_void, info: *const BitmapInfoHeader, usage: u32, rop: u32) -> i32;
    fn SetStretchBltMode(dc: Handle, mode: i32) -> i32;
    fn PatBlt(dc: Handle, x: i32, y: i32, w: i32, h: i32, rop: u32) -> i32;
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(ms: u32) -> u32;
    fn timeEndPeriod(ms: u32) -> u32;
    fn waveOutOpen(out: *mut Handle, device: u32, fmt: *const WaveFormatEx, callback: usize, inst: usize, flags: u32) -> u32;
    fn waveOutPrepareHeader(h: Handle, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutUnprepareHeader(h: Handle, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutWrite(h: Handle, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutReset(h: Handle) -> u32;
    fn waveOutClose(h: Handle) -> u32;
}

// ---------- constants ----------
const WM_CLOSE: u32 = 0x0010;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_KEYDOWN: u32 = 0x0100;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSCHAR: u32 = 0x0106;
const WS_OVERLAPPEDWINDOW: u32 = 0x00cf_0000;
const WS_POPUP: u32 = 0x8000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const GWL_STYLE: i32 = -16;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_FRAMECHANGED: u32 = 0x0020;
const SWP_SHOWWINDOW: u32 = 0x0040;
const BLACKNESS: u32 = 0x0000_0042;
const SRCCOPY: u32 = 0x00cc_0020;
const COLORONCOLOR: i32 = 3;
const WHDR_DONE: u32 = 1;

/// Windows wants text as UTF-16 with a 0 at the end.
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

// The window procedure is called by Windows, not by us, so it can't see our struct.
// It drops what happened into this list and `poll` picks it up.
thread_local! {
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

fn vk_to_key(vk: usize) -> Option<Key> {
    Some(match vk {
        0x26 => Key::Up, 0x28 => Key::Down, 0x25 => Key::Left, 0x27 => Key::Right,
        0x0d => Key::Enter, 0x1b => Key::Escape, 0x08 => Key::Backspace, 0x20 => Key::Space, 0x09 => Key::Tab,
        0xa1 => Key::RShift, 0xa0 => Key::LShift, 0x13 => Key::Pause,
        0x70..=0x7b => Key::F((vk - 0x70 + 1) as u8),
        0x30..=0x39 | 0x41..=0x5a => Key::Char(vk as u8 as char),
        _ => return None,
    })
}

fn key_to_vk(k: Key) -> i32 {
    match k {
        Key::Up => 0x26, Key::Down => 0x28, Key::Left => 0x25, Key::Right => 0x27,
        Key::Enter => 0x0d, Key::Escape => 0x1b, Key::Backspace => 0x08, Key::Space => 0x20, Key::Tab => 0x09,
        Key::RShift => 0xa1, Key::LShift => 0xa0, Key::Pause => 0x13,
        Key::F(n) => 0x70 + n as i32 - 1,
        Key::Char(c) => c.to_ascii_uppercase() as i32,
    }
}

extern "system" fn wndproc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    match msg {
        WM_CLOSE => { EVENTS.with(|e| e.borrow_mut().push(Event::Quit)); return 0; }
        WM_ERASEBKGND => return 1, // we paint everything ourselves: no flicker
        WM_SYSCHAR => return 0,    // stops the "ding" when pressing Alt+Enter
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let repeat = lparam & 0x4000_0000 != 0;
            let alt = lparam & 0x2000_0000 != 0; // Windows says if Alt was held
            if !repeat {
                if let Some(key) = vk_to_key(wparam) { EVENTS.with(|e| e.borrow_mut().push(Event::KeyDown { key, alt })); }
            }
            // F10 and Alt+Enter would otherwise open the (empty) window menu. Alt+F4 still closes.
            if msg == WM_SYSKEYDOWN && (wparam == 0x79 || wparam == 0x0d) { return 0; }
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

// ======================================================================================
// Drawing with GDI
// ======================================================================================

/// Draws frames with plain GDI: StretchDIBits copies our pixels to the window, scaled.
/// It fills the window as much as it can while keeping the picture's shape right, black
/// only where it must be. Always nearest-neighbour (sharp pixels, no smoothing).
pub struct GdiPresenter { hwnd: Hwnd }

impl Presenter for GdiPresenter {
    fn present(&mut self, f: &Frame) {
        if f.width == 0 || f.height == 0 { return; }
        unsafe {
            let mut r = Rect::default();
            GetClientRect(self.hwnd, &mut r);
            let (cw, ch) = (r.right - r.left, r.bottom - r.top);
            if cw <= 0 || ch <= 0 { return; } // minimized
            let mut dw = cw;
            let mut dh = (cw as f32 / f.aspect).round() as i32;
            if dh > ch { dh = ch; dw = (ch as f32 * f.aspect).round() as i32; }
            let (dx, dy) = ((cw - dw) / 2, (ch - dh) / 2);
            let bmi = BitmapInfoHeader {
                size: 40, width: f.width as i32, height: -(f.height as i32), // negative = top row first
                planes: 1, bit_count: 32, ..Default::default()
            };
            let dc = GetDC(self.hwnd);
            if dc.is_null() { return; }
            // nearest-neighbour: every N64 pixel stays a sharp block (no smoothing, ever)
            SetStretchBltMode(dc, COLORONCOLOR);
            if dy > 0 { PatBlt(dc, 0, 0, cw, dy, BLACKNESS); PatBlt(dc, 0, dy + dh, cw, ch - dy - dh, BLACKNESS); }
            if dx > 0 { PatBlt(dc, 0, dy, dx, dh, BLACKNESS); PatBlt(dc, dx + dw, dy, cw - dx - dw, dh, BLACKNESS); }
            StretchDIBits(dc, dx, dy, dw, dh, 0, 0, f.width as i32, f.height as i32,
                f.pixels.as_ptr() as *const c_void, &bmi, 0, SRCCOPY);
            ReleaseDC(self.hwnd, dc);
        }
    }
}

// ======================================================================================
// Sound with waveOut
// ======================================================================================

/// A ring of sound buffers. Each game frame's sound goes into the next free buffer;
/// Windows plays them in order and marks each one "done" when it's finished.
struct WaveOut {
    h: Handle,
    hdrs: Box<[WaveHdr]>,     // must not move while Windows is using them
    bufs: Vec<Box<[i16]>>,
    prepared: Vec<bool>,
    busy: Vec<bool>,
    next: usize,
}

const AUDIO_BUFFERS: usize = 32;
const AUDIO_BUFFER_PAIRS: usize = 4096; // way more than one frame's ~800

impl WaveOut {
    fn open() -> Option<WaveOut> {
        let fmt = WaveFormatEx {
            format_tag: 1, channels: 2, samples_per_sec: AUDIO_RATE, avg_bytes_per_sec: AUDIO_RATE * 4,
            block_align: 4, bits_per_sample: 16, extra: 0,
        };
        let mut h: Handle = std::ptr::null_mut();
        if unsafe { waveOutOpen(&mut h, 0xffff_ffff /* the default device */, &fmt, 0, 0, 0) } != 0 { return None; }
        let hdrs = (0..AUDIO_BUFFERS).map(|_| WaveHdr {
            data: std::ptr::null_mut(), buffer_length: 0, bytes_recorded: 0, user: 0, flags: 0, loops: 0,
            next: std::ptr::null_mut(), reserved: 0,
        }).collect();
        Some(WaveOut {
            h, hdrs,
            bufs: (0..AUDIO_BUFFERS).map(|_| vec![0i16; AUDIO_BUFFER_PAIRS * 2].into_boxed_slice()).collect(),
            prepared: vec![false; AUDIO_BUFFERS],
            busy: vec![false; AUDIO_BUFFERS],
            next: 0,
        })
    }

    fn done(&self, i: usize) -> bool {
        // Windows sets this flag from its own thread, so read it fresh every time
        unsafe { std::ptr::read_volatile(&self.hdrs[i].flags) & WHDR_DONE != 0 }
    }

    /// Stereo pairs still waiting to be played.
    fn queued(&mut self) -> usize {
        let mut n = 0;
        for i in 0..AUDIO_BUFFERS {
            if self.busy[i] && self.done(i) { self.busy[i] = false; }
            if self.busy[i] { n += self.hdrs[i].buffer_length as usize / 4; }
        }
        n
    }

    fn write(&mut self, samples: &[i16]) {
        for chunk in samples.chunks(AUDIO_BUFFER_PAIRS * 2) {
            let i = self.next;
            if self.busy[i] && !self.done(i) { return; } // every buffer full: drop (pacing keeps this from happening)
            let size = std::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                if self.prepared[i] { waveOutUnprepareHeader(self.h, &mut self.hdrs[i], size); }
                self.bufs[i][..chunk.len()].copy_from_slice(chunk);
                let hdr = &mut self.hdrs[i];
                hdr.data = self.bufs[i].as_mut_ptr();
                hdr.buffer_length = (chunk.len() * 2) as u32;
                hdr.flags = 0;
                waveOutPrepareHeader(self.h, hdr, size);
                self.prepared[i] = true;
                waveOutWrite(self.h, hdr, size);
            }
            self.busy[i] = true;
            self.next = (i + 1) % AUDIO_BUFFERS;
        }
    }
}

impl Drop for WaveOut {
    fn drop(&mut self) {
        let size = std::mem::size_of::<WaveHdr>() as u32;
        unsafe {
            waveOutReset(self.h);
            for i in 0..AUDIO_BUFFERS { if self.prepared[i] { waveOutUnprepareHeader(self.h, &mut self.hdrs[i], size); } }
            waveOutClose(self.h);
        }
    }
}

// ======================================================================================
// Controllers with XInput
// ======================================================================================

type XInputGetStateFn = unsafe extern "system" fn(u32, *mut XInputState) -> u32;
/// (left motor = the big slow one, right motor = the small fast one), each 0-65535
type XInputSetStateFn = unsafe extern "system" fn(u32, *const [u16; 2]) -> u32;

struct XInput {
    get_state: Option<XInputGetStateFn>,
    set_state: Option<XInputSetStateFn>,
    /// what each controller's motors were last told, so we only tell them about changes
    rumble: [(u8, u8); 4],
    /// asking about an empty slot is slow, so empty slots only get re-checked every 2 seconds
    last_miss: [Option<std::time::Instant>; 4],
}

impl XInput {
    fn load() -> XInput {
        let (mut get_state, mut set_state) = (None, None);
        for name in ["xinput1_4.dll", "xinput1_3.dll", "xinput9_1_0.dll"] {
            let lib = unsafe { LoadLibraryW(wide(name).as_ptr()) };
            if lib.is_null() { continue; }
            let f = unsafe { GetProcAddress(lib, c"XInputGetState".as_ptr() as *const u8) };
            let g = unsafe { GetProcAddress(lib, c"XInputSetState".as_ptr() as *const u8) };
            if !f.is_null() {
                get_state = Some(unsafe { std::mem::transmute::<*mut c_void, XInputGetStateFn>(f) });
                if !g.is_null() { set_state = Some(unsafe { std::mem::transmute::<*mut c_void, XInputSetStateFn>(g) }); }
                break;
            }
        }
        XInput { get_state, set_state, rumble: [(0, 0); 4], last_miss: [None; 4] }
    }

    fn set_rumble(&mut self, id: usize, small: u8, big: u8) {
        let (Some(set), true) = (self.set_state, id < 4) else { return };
        if self.rumble[id] == (small, big) { return; }
        self.rumble[id] = (small, big);
        let motors = [big as u16 * 257, small as u16 * 257];
        unsafe { set(id as u32, &motors); }
    }

    fn read(&mut self, out: &mut Vec<Gamepad>) {
        let Some(get) = self.get_state else { return };
        for i in 0..4 {
            if self.last_miss[i].is_some_and(|t| t.elapsed().as_secs() < 2) { continue; }
            let mut s = XInputState::default();
            if unsafe { get(i as u32, &mut s) } != 0 { self.last_miss[i] = Some(std::time::Instant::now()); continue; }
            self.last_miss[i] = None;
            // XInput's button bits are the layout our Gamepad uses, so they pass straight through
            out.push(Gamepad { id: i, buttons: s.buttons as u32, lx: s.lx, ly: s.ly, rx: s.rx, ry: s.ry, lt: s.lt, rt: s.rt });
        }
    }
}

// ======================================================================================
// The window, putting it all together
// ======================================================================================

pub struct Win32 {
    hwnd: Hwnd,
    hidden: bool,
    presenter: Box<dyn Presenter>,
    audio: Option<WaveOut>,
    xinput: XInput,
    /// real N64 controllers on USB adapters (not started in hidden mode)
    hid: Option<HidReader>,
    /// window style + position from before going fullscreen
    saved: Option<(isize, Rect)>,
}

impl Win32 {
    /// Make the window. `hidden` = never show it (for tests): no window on screen, no
    /// focus stealing, no sound device (so nothing plays out loud) and no controller reading.
    pub fn new(title: &str, hidden: bool) -> Result<Win32, String> {
        unsafe {
            SetProcessDpiAwarenessContext(-4); // per-monitor DPI aware: sharp on high-DPI screens
            timeBeginPeriod(1);               // 1 ms sleep precision
            let inst = GetModuleHandleW(std::ptr::null());
            let class = wide("NUS0Window");
            let wc = WndClassExW {
                size: std::mem::size_of::<WndClassExW>() as u32, style: 0x3, // redraw on resize
                wndproc, cls_extra: 0, wnd_extra: 0, instance: inst, icon: std::ptr::null_mut(),
                cursor: LoadCursorW(std::ptr::null_mut(), 32512 /* arrow */), background: std::ptr::null_mut(),
                menu_name: std::ptr::null(), class_name: class.as_ptr(), icon_small: std::ptr::null_mut(),
            };
            RegisterClassExW(&wc); // fails harmlessly if it already exists
            // made WITHOUT WS_VISIBLE: nothing shows up until we say so
            let hwnd = CreateWindowExW(0, class.as_ptr(), wide(title).as_ptr(), WS_OVERLAPPEDWINDOW,
                0, 0, 100, 100, std::ptr::null_mut(), std::ptr::null_mut(), inst, std::ptr::null_mut());
            if hwnd.is_null() { return Err("Windows wouldn't make a window".into()); }

            // size it so the INSIDE is 4:3 and 3x the N64's usual 240 lines (scaled for the
            // screen's DPI, and never taller than most of the screen), centered
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let (sw, sh) = (GetSystemMetrics(0), GetSystemMetrics(1));
            let ch = (720 * dpi / 96).min(sh * 4 / 5);
            let mut r = Rect { left: 0, top: 0, right: ch * 4 / 3, bottom: ch };
            AdjustWindowRectEx(&mut r, WS_OVERLAPPEDWINDOW, 0, 0);
            let (ww, wh) = (r.right - r.left, r.bottom - r.top);
            SetWindowPos(hwnd, std::ptr::null_mut(), ((sw - ww) / 2).max(0), ((sh - wh) / 2).max(0), ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
            if !hidden { ShowWindow(hwnd, 5 /* SW_SHOW */); }

            Ok(Win32 {
                hwnd, hidden,
                presenter: Box::new(GdiPresenter { hwnd }),
                audio: if hidden { None } else { WaveOut::open() },
                xinput: XInput::load(),
                hid: if hidden { None } else { Some(HidReader::start()) },
                saved: None,
            })
        }
    }
}

impl Platform for Win32 {
    fn poll(&mut self, events: &mut Vec<Event>) {
        unsafe {
            let mut msg: Msg = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, 1 /* remove */) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        EVENTS.with(|e| events.append(&mut e.borrow_mut()));
    }

    fn present(&mut self, frame: &Frame) { self.presenter.present(frame); }

    /// Borderless fullscreen on whichever monitor the window is on.
    fn toggle_fullscreen(&mut self) {
        if self.hidden { return; } // never pop a hidden window onto the screen
        unsafe {
            match self.saved.take() {
                None => {
                    let mut r = Rect::default();
                    GetWindowRect(self.hwnd, &mut r);
                    self.saved = Some((GetWindowLongPtrW(self.hwnd, GWL_STYLE), r));
                    let mut mi = MonitorInfo { size: 40, ..Default::default() };
                    GetMonitorInfoW(MonitorFromWindow(self.hwnd, 2 /* nearest */), &mut mi);
                    let m = mi.monitor;
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
                    SetWindowPos(self.hwnd, std::ptr::null_mut(), m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_FRAMECHANGED | SWP_SHOWWINDOW);
                    ShowCursor(0);
                }
                Some((style, r)) => {
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, style);
                    SetWindowPos(self.hwnd, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_SHOWWINDOW);
                    ShowCursor(1);
                }
            }
        }
    }

    fn set_title(&mut self, title: &str) { unsafe { SetWindowTextW(self.hwnd, wide(title).as_ptr()); } }

    fn focused(&self) -> bool { unsafe { GetForegroundWindow() == self.hwnd } }

    fn key_held(&self, key: Key) -> bool {
        self.focused() && unsafe { GetAsyncKeyState(key_to_vk(key)) } as u16 & 0x8000 != 0
    }

    fn gamepads(&mut self, out: &mut Vec<Gamepad>) { self.xinput.read(out); }

    fn hid_pads(&mut self, out: &mut Vec<HidPad>) { if let Some(h) = &self.hid { out.extend(h.pads()); } }

    fn set_rumble(&mut self, id: usize, small: u8, big: u8) { self.xinput.set_rumble(id, small, big); }

    fn audio_queued(&mut self) -> Option<usize> { self.audio.as_mut().map(|a| a.queued()) }

    fn audio_write(&mut self, samples: &[i16]) { if let Some(a) = &mut self.audio { a.write(samples); } }
}

impl Drop for Win32 {
    fn drop(&mut self) {
        self.audio = None; // close the sound device first
        for id in 0..4 { self.xinput.set_rumble(id, 0, 0); } // never leave a controller shaking
        unsafe {
            if self.saved.is_some() { ShowCursor(1); }
            DestroyWindow(self.hwnd);
            timeEndPeriod(1);
        }
    }
}
