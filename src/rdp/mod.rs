//! The RDP (Reality Display Processor): the N64's rasterizer.
//!
//! Written from scratch from hardware documentation (see CLEANROOM.md,
//! "RDP rewrite 2026-12-09"). Layout:
//! - mod.rs (this file): the DP registers (DPC_START/END/CURRENT/STATUS/CLOCK
//!   and the busy counters), fetching commands from RDRAM or DMEM, the timing
//!   model (when the DP interrupt after SYNC_FULL comes), drawing on a second
//!   thread, the command tap, save states.
//! - state.rs: decoding the commands that set things.
//! - painter.rs: the settings and the rasterizer (triangles, rectangles, fill, copy).
//! - pixel.rs: texturing, combiner, blender, depth, coverage, dither.
//! - texture.rs: TMEM, the loads, texel formats, the filter.
//!
//! Register behavior comes from the n64brew "Reality Display Processor/Interface"
//! page and from what n64-systemtest checks on hardware (START is ignored while
//! start-valid is set, writing END clears it and restarts CURRENT at START,
//! START/END are masked to 0xFFFFF8, DMEM addresses wrap at 4 KB, CLOCK runs at
//! the RCP clock = 2/3 of the CPU clock and never stops).

pub mod painter;
pub mod pixel;
pub mod state;
pub mod texture;

use painter::{Mem, Painter, HIDDEN_FROM_LSB};
use state::{command_words, Image};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};


// DPC_STATUS bits (read), n64brew Interface.
const ST_XBUS: u32 = 0x1;
const ST_FREEZE: u32 = 0x2;
const ST_FLUSH: u32 = 0x4;
const ST_GCLK: u32 = 0x8;
const ST_PIPE_BUSY: u32 = 0x20;
const ST_CMD_BUSY: u32 = 0x40;
const ST_CBUF_READY: u32 = 0x80;
const ST_START_VALID: u32 = 0x400;

/// The command tap: sees every command (with RDRAM as it is right then).
pub type Tap = Box<dyn FnMut(&[u64], &[u8]) + Send>;

/// RDRAM ranges the drawing thread may still touch.
#[derive(Default, Clone)]
struct Ranges {
    list: Vec<(u32, u32)>,
}

impl Ranges {
    const MAX: usize = 12;
    fn add(&mut self, a: u32, b: u32) {
        if b <= a {
            return;
        }
        for r in self.list.iter_mut() {
            if a <= r.1 && b >= r.0 {
                r.0 = r.0.min(a);
                r.1 = r.1.max(b);
                return;
            }
        }
        if self.list.len() >= Self::MAX {
            // too many: keep one range that holds them all
            let lo = self.list.iter().map(|r| r.0).min().unwrap().min(a);
            let hi = self.list.iter().map(|r| r.1).max().unwrap().max(b);
            self.list.clear();
            self.list.push((lo, hi));
            return;
        }
        self.list.push((a, b));
    }
    #[inline]
    fn hits(&self, a: u32, b: u32) -> bool {
        self.list.iter().any(|r| a < r.1 && b > r.0)
    }
    fn clear(&mut self) {
        self.list.clear();
    }
}

struct Job {
    painter: Arc<Mutex<Painter>>,
    cmds: Vec<u64>,
    ram: *mut u8,
    ram_len: usize,
    hidden: *mut u8,
    hidden_len: usize,
}
// The pointers are to RDRAM and the hidden bits, which outlive every job: the
// main thread waits for the jobs (`join`) before touching what they draw on,
// and before dropping or replacing that memory.
unsafe impl Send for Job {}

/// The drawing thread.
pub struct RdpThread {
    tx: mpsc::Sender<Job>,
    done: Arc<(AtomicU64, Mutex<()>, Condvar)>,
    sent: u64,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RdpThread {
    fn spawn() -> RdpThread {
        let (tx, rx) = mpsc::channel::<Job>();
        let done = Arc::new((AtomicU64::new(0), Mutex::new(()), Condvar::new()));
        let d = done.clone();
        let handle = std::thread::Builder::new()
            .name("nus0-rdp".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    {
                        let ram = unsafe { std::slice::from_raw_parts_mut(job.ram, job.ram_len) };
                        let hidden = unsafe { std::slice::from_raw_parts_mut(job.hidden, job.hidden_len) };
                        let mut mem = Mem { ram, hidden };
                        let mut p = job.painter.lock().unwrap();
                        run_list(&mut p, &job.cmds, &mut mem);
                    }
                    let _g = d.1.lock().unwrap();
                    d.0.fetch_add(1, Ordering::Release);
                    d.2.notify_all();
                }
            })
            .expect("can't start the RDP thread");
        RdpThread { tx, done, sent: 0, handle: Some(handle) }
    }

    #[inline]
    fn busy(&self) -> bool {
        self.done.0.load(Ordering::Acquire) != self.sent
    }

    fn wait(&self) {
        let mut g = self.done.1.lock().unwrap();
        while self.done.0.load(Ordering::Acquire) != self.sent {
            g = self.done.2.wait(g).unwrap();
        }
    }
}

impl Drop for RdpThread {
    fn drop(&mut self) {
        self.wait();
        // closing the channel ends the thread
        let (tx, _) = mpsc::channel();
        self.tx = tx;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Run a list of whole commands, back to back.
fn run_list(p: &mut Painter, cmds: &[u64], mem: &mut Mem) {
    let mut i = 0;
    while i < cmds.len() {
        let n = command_words(((cmds[i] >> 56) & 0x3F) as u32);
        if i + n > cmds.len() {
            break;
        }
        p.run(&cmds[i..i + n], mem);
        i += n;
    }
}

/// What the main thread keeps track of to time commands and to know which
/// RDRAM the drawing thread may touch (the painter itself may be busy).
#[derive(Clone, Copy, Default)]
struct Watch {
    cycle: u8,
    z_used: bool,
    color: Image,
    z_addr: u32,
    sy0: u32,
    sy1: u32,
}

/// The RDP.
pub struct Rdp {
    pub start: u32,
    pub end: u32,
    pub current: u32,
    /// DPC_CLOCK (24 bits)
    pub clock: u32,
    status: u32,
    /// CPU cycles not yet turned into RCP cycles (thirds)
    clock_frac: u64,
    cmd_busy_count: u32,
    pipe_busy_count: u32,
    rsp_lag: u32,
    /// the RSP wrote a register: `process` has work to look at
    rsp_wrote: bool,
    /// words of a command not completely fetched yet
    partial: Vec<u64>,

    // timing (CPU cycles since power on, as the RDP sees them)
    t_now: u64,
    t_done: u64,
    syncs: Vec<u64>,

    /// SYNC_FULLs seen so far
    pub full_syncs: u64,
    /// the last Set Texture Image
    pub tex_image: Image,
    watch: Watch,

    painter: Arc<Mutex<Painter>>,
    /// RDRAM's hidden bits: one entry per 16-bit word
    hidden: Vec<u8>,

    thread: Option<RdpThread>,
    batch: Vec<u64>,
    writes: Ranges,
    reads: Ranges,
    /// joins forced by the end of a run (stats)
    pub end_joins: u64,

    pub tap: Option<Tap>,
    /// Print every command to stderr (set NUS0_RDP_LOG to anything).
    pub log: bool,
}

impl Default for Rdp {
    fn default() -> Self {
        Rdp::new()
    }
}

impl Rdp {
    pub fn new() -> Rdp {
        Rdp {
            start: 0,
            end: 0,
            current: 0,
            clock: 0,
            status: ST_CBUF_READY,
            clock_frac: 0,
            cmd_busy_count: 0,
            pipe_busy_count: 0,
            rsp_lag: 0,
            rsp_wrote: false,
            partial: Vec::new(),
            t_now: 0,
            t_done: 0,
            syncs: Vec::new(),
            full_syncs: 0,
            tex_image: Image::default(),
            watch: Watch::default(),
            painter: Arc::new(Mutex::new(Painter::default())),
            hidden: Vec::new(),
            thread: None,
            batch: Vec::new(),
            writes: Ranges::default(),
            reads: Ranges::default(),
            end_joins: 0,
            tap: None,
            log: std::env::var("NUS0_RDP_LOG").is_ok(),
        }
    }

    // ---------------------------------------------------------------
    // Registers
    // ---------------------------------------------------------------

    pub fn status_value(&self) -> u32 {
        let mut s = self.status;
        if self.t_done > self.t_now {
            s |= ST_CMD_BUSY;
        }
        s
    }

    fn read_reg(&self, reg: u32) -> u32 {
        match reg & 7 {
            0 => self.start,
            1 => self.end,
            2 => self.current,
            3 => self.status_value(),
            4 => self.clock.wrapping_sub(self.rsp_lag) & 0xFF_FFFF,
            5 => self.cmd_busy_count & 0xFF_FFFF,
            6 => self.pipe_busy_count & 0xFF_FFFF,
            _ => 0,
        }
    }

    /// Returns true when the registers say there may be commands to run.
    fn write_reg(&mut self, reg: u32, v: u32) -> bool {
        match reg & 7 {
            0 => {
                // While a start is already waiting, more START writes are ignored.
                if self.status & ST_START_VALID == 0 {
                    self.start = v & 0xFF_FFF8;
                    self.status |= ST_START_VALID;
                }
                false
            }
            1 => {
                self.end = v & 0xFF_FFF8;
                if self.status & ST_START_VALID != 0 {
                    self.status &= !ST_START_VALID;
                    self.current = self.start;
                    self.partial.clear();
                }
                // a run has begun: the pipe counts as busy until SYNC_FULL
                self.status |= ST_PIPE_BUSY | ST_GCLK;
                true
            }
            3 => {
                let mut kick = false;
                let pairs = [(0x1, 0x2, ST_XBUS), (0x4, 0x8, ST_FREEZE), (0x10, 0x20, ST_FLUSH)];
                for (clr, set, bit) in pairs {
                    if v & clr != 0 {
                        if bit == ST_FREEZE && self.status & ST_FREEZE != 0 {
                            kick = true;
                        }
                        self.status &= !bit;
                    }
                    if v & set != 0 {
                        self.status |= bit;
                    }
                }
                if v & 0x80 != 0 {
                    self.pipe_busy_count = 0;
                }
                if v & 0x100 != 0 {
                    self.cmd_busy_count = 0;
                }
                if v & 0x200 != 0 {
                    self.clock = 0;
                }
                kick && self.status & ST_FREEZE == 0
            }
            _ => false,
        }
    }

    /// CPU read of a DP register.
    pub fn read(&mut self, addr: u32) -> u32 {
        self.read_reg((addr >> 2) & 7)
    }

    /// CPU write of a DP register. True = raise the DP interrupt.
    pub fn write(&mut self, addr: u32, v: u32, rdram: &mut [u8], dmem: &[u8]) -> bool {
        if self.write_reg((addr >> 2) & 7, v) {
            return self.process(rdram, dmem);
        }
        false
    }

    // ---------------------------------------------------------------
    // Time
    // ---------------------------------------------------------------

    /// CPU cycles until the next thing the RDP does by itself (the DP interrupt).
    pub fn quiet_cycles(&self) -> u64 {
        match self.syncs.first() {
            Some(&t) => t.saturating_sub(self.t_now),
            None => u64::MAX,
        }
    }

    /// Move time on. True = raise the DP interrupt (a SYNC_FULL finished).
    pub fn tick(&mut self, cycles: u64) -> bool {
        // RCP clock = 2/3 of the CPU clock (62.5 vs 93.75 MHz)
        self.clock_frac += cycles * 2;
        let rcp = self.clock_frac / 3;
        self.clock_frac %= 3;
        self.clock = (self.clock.wrapping_add(rcp as u32)) & 0xFF_FFFF;
        if self.status & ST_PIPE_BUSY != 0 {
            self.pipe_busy_count = self.pipe_busy_count.wrapping_add(rcp as u32);
        }
        if self.t_done > self.t_now {
            let busy = (self.t_done - self.t_now).min(cycles) * 2 / 3;
            self.cmd_busy_count = self.cmd_busy_count.wrapping_add(busy as u32);
        }
        self.t_now += cycles;
        let mut irq = false;
        while let Some(&t) = self.syncs.first() {
            if t > self.t_now {
                break;
            }
            self.syncs.remove(0);
            irq = true;
            // SYNC_FULL done: everything is idle again
            if self.syncs.is_empty() {
                self.status &= !(ST_PIPE_BUSY | ST_GCLK);
            }
        }
        irq
    }

    /// How long a command keeps the RDP busy, in RCP cycles. A rough model:
    /// one cycle per command word, plus the pixels at the rate of the cycle
    /// type (manual 12.2: 1-cycle mode draws one pixel per clock, 2-cycle one
    /// every two, fill and copy several per clock), plus the documented sync
    /// stalls (n64brew Commands: Sync Load/Pipe/Tile).
    fn cost(&self, cmd: &[u64]) -> u64 {
        let w = cmd[0];
        let id = ((w >> 56) & 0x3F) as u32;
        let words = cmd.len() as u64;
        let rate = |px: u64| -> u64 {
            match self.watch.cycle {
                0 => px,
                1 => px * 2,
                2 => px / 4,
                _ => match self.watch.color.size {
                    3 => px / 2,
                    1 => px / 8,
                    _ => px / 4,
                },
            }
        };
        let rect_px = |w: u64| -> u64 {
            let xl = (w >> 44) & 0xFFF;
            let yl = (w >> 32) & 0xFFF;
            let xh = (w >> 12) & 0xFFF;
            let yh = w & 0xFFF;
            (xl.saturating_sub(xh) / 4 + 1) * (yl.saturating_sub(yh) / 4 + 1)
        };
        words
            + match id {
                0x08..=0x0F => {
                    // area from the three vertices: top (xh, yh), middle (xl, ym),
                    // bottom (xh + dxhdy * height, yl)
                    let s14 = |v: u64| (((v & 0x3FFF) << 50) as i64 >> 50) as f64 / 4.0;
                    let (yl, ym, yh) = (s14(w >> 32), s14(w >> 16), s14(w));
                    let x = |v: u64| ((v >> 32) as u32 as i32 >> 2) as f64 / 16384.0;
                    let d = |v: u64| (v as u32 as i32) as f64 / 65536.0;
                    let (xl, xh, dh) = (x(cmd[1]), x(cmd[2]), d(cmd[2]));
                    let xb = xh + dh * (yl - yh);
                    let area = ((xl - xh) * (yl - yh) - (xb - xh) * (ym - yh)).abs() / 2.0;
                    let rows = (yl - yh).max(0.0) as u64;
                    rate(area.min(1e7) as u64) + rows
                }
                0x24 | 0x25 | 0x36 => rate(rect_px(w)),
                0x26 => 25,
                0x27 => 50,
                0x28 => 33,
                0x30 | 0x33 | 0x34 => {
                    let n = ((w >> 12) & 0xFFF).saturating_sub((w >> 44) & 0xFFF);
                    let rows = if id == 0x34 { ((w & 0xFFF).saturating_sub((w >> 32) & 0xFFF)) / 4 + 1 } else { 1 };
                    let n = if id == 0x33 { n } else { n / 4 };
                    rows * ((n + 1) * (4u64 << self.tex_image.size)).div_ceil(64)
                }
                _ => 0,
            }
    }

    /// Keep `watch` up to date and note which RDRAM this command may touch.
    fn watch_command(&mut self, cmd: &[u64]) {
        let w = cmd[0];
        let id = ((w >> 56) & 0x3F) as u32;
        match id {
            0x2D => {
                self.watch.sy0 = ((w >> 32) & 0xFFF) as u32 >> 2;
                // (one row past the last one any mode can touch)
                self.watch.sy1 = ((w & 0xFFF) as u32 >> 2) + 1;
            }
            0x2F => {
                self.watch.cycle = ((w >> 52) & 3) as u8;
                self.watch.z_used = (w >> 4) & 3 != 0;
            }
            0x3D => self.tex_image = Image::decode(w),
            0x3E => self.watch.z_addr = (w & 0xFF_FFFF) as u32,
            0x3F => self.watch.color = Image::decode(w),
            _ => {}
        }
        if self.thread.is_none() {
            return;
        }
        match id {
            0x08..=0x0F | 0x24 | 0x25 | 0x36 => {
                // rows from the primitive's top to its bottom, inside the scissor
                let (top, bottom) = match id {
                    0x08..=0x0F => {
                        let s14 = |v: u64| ((((v & 0x3FFF) << 50) as i64) >> 50) as i32;
                        ((s14(w) >> 2).max(0) as u32, (s14(w >> 32) >> 2).max(0) as u32 + 1)
                    }
                    _ => ((w & 0xFFF) as u32 >> 2, ((w >> 32) & 0xFFF) as u32 / 4 + 1),
                };
                let top = top.max(self.watch.sy0);
                let bottom = bottom.min(self.watch.sy1.max(self.watch.sy0 + 1)).max(top);
                let c = self.watch.color;
                let bpp = match c.size {
                    0 => 1,
                    s => 1u32 << (s - 1),
                };
                // (plus a row: a span wider than the picture runs into the next)
                let row = c.width * bpp;
                self.writes.add(c.addr + top * row, c.addr + (bottom + 1) * row + 8);
                if self.watch.z_used && self.watch.cycle < 2 {
                    let zr = c.width * 2;
                    self.writes.add(self.watch.z_addr + top * zr, self.watch.z_addr + (bottom + 1) * zr + 8);
                }
            }
            0x30 | 0x33 | 0x34 => {
                let t = self.tex_image;
                let row = (t.width * (4 << t.size)).div_ceil(8);
                let tl = ((w >> 32) & 0xFFF) as u32;
                let (first, last) = match id {
                    0x33 => {
                        // one long run of texels from (sl, tl)
                        let sl = ((w >> 44) & 0xFFF) as u32;
                        let sh = ((w >> 12) & 0xFFF) as u32;
                        let a = t.addr + tl * row + sl * (4 << t.size) / 8;
                        (a, a + (sh.saturating_sub(sl) + 1) * (4 << t.size) / 8 + 8)
                    }
                    _ => {
                        // rows tl..th, and columns up to sh even when that runs
                        // past the image width (Load TLUT reads a 1-wide image)
                        let th = (w & 0xFFF) as u32;
                        let sh = ((w >> 12) & 0xFFF) as u32;
                        let bytes = (((sh >> 2) + 1) * (4 << t.size)).div_ceil(8);
                        (t.addr + (tl >> 2) * row, t.addr + ((th >> 2) + 1) * row + bytes + 8)
                    }
                };
                self.reads.add(first, last);
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------
    // Running commands
    // ---------------------------------------------------------------

    /// Fetch and run what's between CURRENT and END. True = raise the DP interrupt
    /// (never: it comes from `tick` once the work is done).
    pub fn process(&mut self, rdram: &mut [u8], dmem: &[u8]) -> bool {
        self.rsp_wrote = false;
        if self.status & ST_FREEZE != 0 {
            return false;
        }
        self.ensure_hidden(rdram.len());
        let xbus = self.status & ST_XBUS != 0;
        while self.current < self.end {
            let a = self.current;
            let word = if xbus {
                let i = (a & 0xFF8) as usize;
                u64::from_be_bytes(dmem[i..i + 8].try_into().unwrap())
            } else {
                let i = (a & 0xFF_FFF8) as usize;
                if i + 8 <= rdram.len() {
                    self.ram_access(rdram, i as u32, 8, false);
                    u64::from_be_bytes(rdram[i..i + 8].try_into().unwrap())
                } else {
                    0
                }
            };
            self.current += 8;
            self.partial.push(word);
            let n = command_words(((self.partial[0] >> 56) & 0x3F) as u32);
            if self.partial.len() >= n {
                let cmd = std::mem::take(&mut self.partial);
                self.command(&cmd, rdram);
                self.partial = cmd;
                self.partial.clear();
            }
        }
        self.flush(rdram);
        false
    }

    /// One whole command from the command buffer.
    fn command(&mut self, cmd: &[u64], rdram: &mut [u8]) {
        if self.log {
            eprintln!("rdp {:02x}: {:016x?}", (cmd[0] >> 56) & 0x3F, cmd);
        }
        let id = ((cmd[0] >> 56) & 0x3F) as u32;
        let cost = self.cost(cmd) * 3 / 2;
        self.t_done = self.t_done.max(self.t_now) + cost;
        self.watch_command(cmd);
        if self.tap.is_some() {
            // The tap sees RDRAM as it is when the command runs, so draw right here.
            self.join(rdram);
            if let Some(t) = self.tap.as_mut() {
                t(cmd, rdram);
            }
            let mut p = self.painter.lock().unwrap();
            p.run(cmd, &mut Mem { ram: rdram, hidden: &mut self.hidden });
        } else if self.thread.is_some() {
            self.batch.extend_from_slice(cmd);
        } else {
            let mut p = self.painter.lock().unwrap();
            p.run(cmd, &mut Mem { ram: rdram, hidden: &mut self.hidden });
        }
        if id == 0x29 {
            self.full_syncs += 1;
            self.syncs.push(self.t_done);
        }
    }

    /// Send the commands gathered so far to the drawing thread.
    fn flush(&mut self, rdram: &mut [u8]) {
        if self.batch.is_empty() {
            return;
        }
        let Some(t) = self.thread.as_mut() else {
            return;
        };
        let job = Job {
            painter: self.painter.clone(),
            cmds: std::mem::take(&mut self.batch),
            ram: rdram.as_mut_ptr(),
            ram_len: rdram.len(),
            hidden: self.hidden.as_mut_ptr(),
            hidden_len: self.hidden.len(),
        };
        t.sent += 1;
        if t.tx.send(job).is_err() {
            // the thread is gone: nothing more will be drawn there
            t.sent -= 1;
        }
    }

    fn ensure_hidden(&mut self, ram_len: usize) {
        if self.hidden.len() != ram_len / 2 {
            // (only before any drawing: the thread holds no pointer to it yet)
            if let Some(t) = &self.thread {
                t.wait();
            }
            self.hidden = vec![HIDDEN_FROM_LSB; ram_len / 2];
        }
    }

    /// Run commands directly (the netplay own-view renderer's private RDP).
    pub fn execute(&mut self, cmds: &[u64], ram: &mut [u8]) {
        self.ensure_hidden(ram.len());
        let mut i = 0;
        while i < cmds.len() {
            let n = command_words(((cmds[i] >> 56) & 0x3F) as u32);
            if i + n > cmds.len() {
                break;
            }
            let cmd = &cmds[i..i + n];
            self.watch_command(cmd);
            if (cmd[0] >> 56) & 0x3F == 0x29 {
                self.full_syncs += 1;
            }
            let mut p = self.painter.lock().unwrap();
            p.run(cmd, &mut Mem { ram, hidden: &mut self.hidden });
            i += n;
        }
    }

    /// A copy of TMEM.
    pub fn tmem(&self) -> Box<[u8; texture::TMEM_SIZE]> {
        if let Some(t) = &self.thread {
            t.wait();
        }
        self.painter.lock().unwrap().tmem.clone()
    }

    /// The hidden RDRAM bits (2 per 16-bit word; empty before anything was drawn).
    pub fn hidden_bits(&self, rdram: &[u8]) -> Vec<u8> {
        if let Some(t) = &self.thread {
            t.wait();
        }
        (0..self.hidden.len())
            .map(|i| match self.hidden[i] {
                h if h < 4 => h,
                _ => {
                    if rdram.get(i * 2 + 1).is_some_and(|b| b & 1 != 0) {
                        3
                    } else {
                        0
                    }
                }
            })
            .collect()
    }

    // ---------------------------------------------------------------
    // The drawing thread
    // ---------------------------------------------------------------

    pub fn start_thread(&mut self, _rdram_size: usize) {
        if self.thread.is_none() {
            self.thread = Some(RdpThread::spawn());
        }
    }

    pub fn take_thread(&mut self) -> Option<RdpThread> {
        if let Some(t) = &self.thread {
            t.wait();
        }
        self.writes.clear();
        self.reads.clear();
        self.thread.take()
    }

    pub fn attach_thread(&mut self, t: RdpThread) {
        self.thread = Some(t);
    }

    /// A run of the machine begins.
    pub fn begin_run(&mut self) {}

    /// The end of a run had to wait for the drawing thread.
    pub fn count_end_join(&mut self) {
        self.end_joins += 1;
    }

    /// Is the drawing thread still busy with something?
    #[inline]
    pub fn drawing_pending(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| t.busy()) || !self.writes.list.is_empty() || !self.reads.list.is_empty()
    }

    /// Wait for the drawing thread to finish everything it was given.
    pub fn join(&mut self, _rdram: &mut [u8]) {
        if let Some(t) = &self.thread {
            t.wait();
        }
        self.writes.clear();
        self.reads.clear();
    }

    /// Someone else is about to read or write RDRAM at addr..addr+len: if the
    /// drawing thread may still be using it, wait. A write by anyone else sets
    /// the hidden bits from the data (manual 15.5.6).
    #[inline]
    pub fn ram_access(&mut self, rdram: &mut [u8], addr: u32, len: usize, write: bool) {
        let end = addr.saturating_add(len as u32);
        if !(self.writes.list.is_empty() && self.reads.list.is_empty()) && (self.writes.hits(addr, end) || (write && self.reads.hits(addr, end))) {
            self.join(rdram);
        }
        if write && !self.hidden.is_empty() {
            let a = (addr as usize) >> 1;
            let b = ((end as usize) >> 1).min(self.hidden.len());
            if a < b {
                self.hidden[a..b].fill(HIDDEN_FROM_LSB);
            }
        }
    }
}

impl crate::rsp::DpRegs for Rdp {
    fn read_dp(&mut self, reg: u32) -> u32 {
        self.read_reg(reg)
    }
    fn write_dp(&mut self, reg: u32, value: u32) {
        if self.write_reg(reg, value) {
            self.rsp_wrote = true;
        }
    }
    fn set_rsp_lag(&mut self, lag: u32) {
        self.rsp_lag = lag;
    }
    fn ram_access(&mut self, rdram: &mut [u8], addr: u32, write: bool) {
        Rdp::ram_access(self, rdram, addr, 8, write);
    }
}

// ---------------------------------------------------------------
// Save states
// ---------------------------------------------------------------

/// Flat list of numbers for the painter's settings.
fn painter_words(p: &Painter) -> Vec<u32> {
    let mut v = Vec::new();
    let m = p.modes.raw;
    let c = p.combine.raw;
    v.extend([(m >> 32) as u32, m as u32, (c >> 32) as u32, c as u32]);
    for t in &p.tiles {
        v.extend([
            t.format as u32,
            t.size as u32,
            t.line as u32,
            t.tmem as u32,
            t.palette as u32,
            t.clamp[0] as u32 | (t.clamp[1] as u32) << 1 | (t.mirror[0] as u32) << 2 | (t.mirror[1] as u32) << 3,
            t.mask[0] as u32 | (t.mask[1] as u32) << 8 | (t.shift[0] as u32) << 16 | (t.shift[1] as u32) << 24,
            t.sl as u32 | (t.tl as u32) << 16,
            t.sh as u32 | (t.th as u32) << 16,
        ]);
    }
    for i in [p.color_img, p.tex_img] {
        v.extend([i.format as u32, i.size as u32, i.width, i.addr]);
    }
    let s = p.scissor;
    v.extend([s.x0 as u32, s.y0 as u32, s.x1 as u32, s.y1 as u32, s.field as u32, s.odd as u32]);
    v.extend([p.z_addr, p.fill]);
    for c in [p.prim, p.env, p.blend, p.fog] {
        v.push(u32::from_be_bytes(c));
    }
    v.extend([p.prim_lod_frac as u32, p.min_level as u32, p.prim_z, p.prim_dz]);
    for i in 0..3 {
        v.extend([p.key_center[i] as u32, p.key_scale[i] as u32, p.key_width[i] as u32]);
    }
    v.extend(p.convert.iter().map(|&k| k as u32));
    v.push(p.noise);
    v.extend(p.last_combined.iter().map(|&k| k as u32));
    v.extend(p.last_mem.iter().map(|&k| k as u32));
    v
}

fn set_painter_words(p: &mut Painter, v: &[u32]) {
    let mut it = v.iter().copied();
    let mut n = || it.next().unwrap_or(0);
    let m = ((n() as u64) << 32) | n() as u64;
    p.modes = state::Modes::decode(m);
    let c = ((n() as u64) << 32) | n() as u64;
    p.combine = state::Combine::decode(c);
    for t in p.tiles.iter_mut() {
        t.format = n() as u8;
        t.size = n() as u8;
        t.line = n() as u16;
        t.tmem = n() as u16;
        t.palette = n() as u8;
        let f = n();
        t.clamp = [f & 1 != 0, f & 2 != 0];
        t.mirror = [f & 4 != 0, f & 8 != 0];
        let ms = n();
        t.mask = [ms as u8, (ms >> 8) as u8];
        t.shift = [(ms >> 16) as u8, (ms >> 24) as u8];
        let a = n();
        t.sl = a as u16;
        t.tl = (a >> 16) as u16;
        let b = n();
        t.sh = b as u16;
        t.th = (b >> 16) as u16;
    }
    for i in [&mut p.color_img, &mut p.tex_img] {
        *i = Image { format: n() as u8, size: n() as u8, width: n(), addr: n() };
    }
    p.scissor = state::Scissor { x0: n() as i32, y0: n() as i32, x1: n() as i32, y1: n() as i32, field: n() != 0, odd: n() != 0 };
    p.z_addr = n();
    p.fill = n();
    p.prim = n().to_be_bytes();
    p.env = n().to_be_bytes();
    p.blend = n().to_be_bytes();
    p.fog = n().to_be_bytes();
    p.prim_lod_frac = n() as u8;
    p.min_level = n() as u8;
    p.prim_z = n();
    p.prim_dz = n();
    for i in 0..3 {
        p.key_center[i] = n() as u8;
        p.key_scale[i] = n() as u8;
        p.key_width[i] = n() as u16;
    }
    for k in p.convert.iter_mut() {
        *k = n() as i32;
    }
    p.noise = n();
    for k in p.last_combined.iter_mut() {
        *k = n() as i32;
    }
    for k in p.last_mem.iter_mut() {
        *k = n() as i32;
    }
    // derived flags
    let raw = p.combine.raw;
    p.run(&[(0x3Cu64 << 56) | (raw & 0x00FF_FFFF_FFFF_FFFF)], &mut Mem { ram: &mut [], hidden: &mut [] });
}

impl crate::state::Snap for Rdp {
    fn save(&self, out: &mut Vec<u8>) {
        use crate::state::piece;
        if let Some(t) = &self.thread {
            t.wait();
        }
        let p = self.painter.lock().unwrap();
        let regs: Vec<u32> = vec![
            self.start,
            self.end,
            self.current,
            self.clock,
            self.status,
            self.clock_frac as u32,
            self.cmd_busy_count,
            self.pipe_busy_count,
        ];
        piece(out, "regs", |o| regs.save(o));
        piece(out, "partial", |o| self.partial.save(o));
        let syncs: Vec<u64> = self.syncs.iter().map(|&t| t.saturating_sub(self.t_now)).collect();
        piece(out, "busy", |o| self.t_done.saturating_sub(self.t_now).save(o));
        piece(out, "syncs", |o| syncs.save(o));
        piece(out, "full_syncs", |o| self.full_syncs.save(o));
        let w = self.watch;
        let watch: Vec<u32> = vec![
            w.cycle as u32,
            w.z_used as u32,
            w.color.format as u32,
            w.color.size as u32,
            w.color.width,
            w.color.addr,
            w.z_addr,
            w.sy0,
            w.sy1,
            self.tex_image.format as u32,
            self.tex_image.size as u32,
            self.tex_image.width,
            self.tex_image.addr,
        ];
        piece(out, "watch", |o| watch.save(o));
        piece(out, "painter", |o| painter_words(&p).save(o));
        piece(out, "tmem", |o| p.tmem.save(o));
        // hidden bits: two entries per byte
        let packed: Vec<u8> = self.hidden.chunks(2).map(|c| c[0] | (c.get(1).copied().unwrap_or(0) << 4)).collect();
        piece(out, "hidden", |o| packed.save(o));
    }

    fn load(&mut self, data: &[u8]) {
        use crate::state::{find, pieces};
        if let Some(t) = &self.thread {
            t.wait();
        }
        self.writes.clear();
        self.reads.clear();
        self.batch.clear();
        let list = pieces(data);
        let mut regs: Vec<u32> = Vec::new();
        if let Some(d) = find(&list, "regs") {
            regs.load(d);
        }
        if regs.len() >= 8 {
            self.start = regs[0];
            self.end = regs[1];
            self.current = regs[2];
            self.clock = regs[3];
            self.status = regs[4];
            self.clock_frac = regs[5] as u64;
            self.cmd_busy_count = regs[6];
            self.pipe_busy_count = regs[7];
        }
        if let Some(d) = find(&list, "partial") {
            self.partial.load(d);
        }
        self.t_now = 0;
        let mut busy = 0u64;
        if let Some(d) = find(&list, "busy") {
            busy.load(d);
        }
        self.t_done = busy;
        if let Some(d) = find(&list, "syncs") {
            self.syncs.load(d);
        }
        if let Some(d) = find(&list, "full_syncs") {
            self.full_syncs.load(d);
        }
        let mut watch: Vec<u32> = Vec::new();
        if let Some(d) = find(&list, "watch") {
            watch.load(d);
        }
        if watch.len() >= 13 {
            let w = &watch;
            self.watch = Watch {
                cycle: w[0] as u8,
                z_used: w[1] != 0,
                color: Image { format: w[2] as u8, size: w[3] as u8, width: w[4], addr: w[5] },
                z_addr: w[6],
                sy0: w[7],
                sy1: w[8],
            };
            self.tex_image = Image { format: w[9] as u8, size: w[10] as u8, width: w[11], addr: w[12] };
        }
        let mut p = self.painter.lock().unwrap();
        if let Some(d) = find(&list, "painter") {
            let mut v: Vec<u32> = Vec::new();
            v.load(d);
            set_painter_words(&mut p, &v);
        }
        if let Some(d) = find(&list, "tmem") {
            p.tmem.load(d);
        }
        if let Some(d) = find(&list, "hidden") {
            let mut packed: Vec<u8> = Vec::new();
            packed.load(d);
            self.hidden = packed.iter().flat_map(|&b| [b & 0xF, b >> 4]).collect();
        }
    }
}
