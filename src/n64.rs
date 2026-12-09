//! The whole machine: CPU + bus (memory and all the RCP parts) + cartridge.

use crate::boot;
use crate::bus::Bus;
use crate::cart::Cart;
use crate::cpu::Cpu;
use crate::pif::Pif;

/// 4 MB of RDRAM as standard; 8 MB with the Expansion Pak.
pub const RDRAM_4MB: usize = 4 * 1024 * 1024;
pub const RDRAM_8MB: usize = 8 * 1024 * 1024;

pub struct N64 {
    pub cpu: Cpu,
    pub bus: Bus,
    pub cart: Cart,
    /// Let the RDP's drawing thread carry on past the end of `run_frame` (it only
    /// waits for the picture the VI shows). Faster, but then whoever reads other
    /// parts of RDRAM between frames must call `finish_drawing` first. (Save
    /// states do that themselves.)
    pub pipelined: bool,
}

impl N64 {
    /// Build an N64 with this ROM plugged in, and boot it with the built-in boot
    /// (HLE PIF -> IPL3). Tests always use this, so they never depend on a pifdata.bin.
    pub fn new(rom_data: Vec<u8>, rdram_size: usize) -> Result<N64, String> {
        Self::with_boot(rom_data, rdram_size, &boot::BootRom::Builtin)
    }

    /// Build an N64 and boot it the way `boot` says (see boot.rs).
    pub fn with_boot(rom_data: Vec<u8>, rdram_size: usize, boot_rom: &boot::BootRom) -> Result<N64, String> {
        let cart = Cart::load(rom_data)?;
        let mut pif = Pif::new(cart.eeprom);
        if cart.rtc {
            // The clock starts at the computer's time (UTC; the command line
            // sets local time). Seconds from 1900 to 1970, then since 1970.
            let unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            pif.rtc = Some(crate::pif::Rtc::new(crate::pif::days_from_date(1970, 1, 1) * 86_400 + unix));
        }
        let mut bus = Bus::new(cart.rom.clone(), rdram_size, pif);
        bus.ai.set_tv(cart.tv); // the AI's clock is the VI clock, which depends on the TV standard
        let mut cpu = Cpu::new();
        match boot_rom {
            boot::BootRom::Builtin => boot::hle_pif_boot(&mut cpu, &mut bus, &cart),
            boot::BootRom::Genuine { data, .. } => boot::genuine_pif_boot(&mut cpu, &mut bus, &cart, data),
        }
        // The RDP draws on a second thread (exactly the same results; NUS0_RDP_THREAD=0
        // turns it off).
        if std::env::var("NUS0_RDP_THREAD").map_or(true, |v| v != "0") {
            bus.rdp.start_thread(rdram_size);
        }
        Ok(N64 { cpu, bus, cart, pipelined: false })
    }

    /// Run one CPU instruction (and let the rest of the machine keep up).
    /// Afterwards RDRAM is complete (see `finish_drawing`).
    pub fn step(&mut self) {
        self.bus.rdp.begin_run();
        self.step_inner();
        self.finish_drawing();
    }

    #[inline]
    fn step_inner(&mut self) {
        let c = self.cpu.step(&mut self.bus);
        self.bus.tick(c);
    }

    /// The RDP may be drawing on its own thread: wait for it, so that RDRAM has
    /// every pixel (whoever looks at the machine between runs sees it all).
    pub fn finish_drawing(&mut self) {
        if self.bus.rdp.drawing_pending() {
            self.bus.rdp.count_end_join();
            self.bus.rdp.join(&mut self.bus.rdram);
        }
    }

    /// Run until the VI finishes a frame. Gives up after `max_cycles` CPU cycles.
    pub fn run_frame(&mut self, max_cycles: u64) {
        let end = self.bus.now + max_cycles;
        self.bus.frame_done = false;
        self.bus.rdp.begin_run();
        self.bus.sync();
        while !self.bus.frame_done && self.bus.now < end {
            self.step_inner();
            // (not past the end of the frame: the caller stops right there)
            if !self.bus.frame_done {
                self.cpu.skip_idle_loop(&mut self.bus, end);
            }
        }
        // everything up to date, for whoever looks at the machine between frames
        self.bus.sync();
        if self.pipelined {
            // Only the picture on the TV has to be complete.
            if let Some((addr, len)) = self.bus.vi.framebuffer_range() {
                self.bus.ram(addr, len, false);
            }
        } else {
            self.finish_drawing();
        }
    }

    /// Which game this is, for save states: the cartridge's code and its header checksums.
    fn cart_id(&self) -> Vec<u8> {
        let mut id = self.cart.code.as_bytes().to_vec();
        id.extend_from_slice(self.cart.rom.get(0x10..0x18).unwrap_or(&[]));
        id
    }

    /// A save state: the whole machine right now (see state.rs for the file format).
    /// Loading it with `load_state` and running on gives exactly the same frames,
    /// sound and memory as just running on from here.
    pub fn save_state(&mut self) -> Vec<u8> {
        self.finish_drawing();
        crate::state::to_file(&self.state_body())
    }

    /// The same state, not squashed: about 13 MB, but quick to make (for rewind and
    /// netplay rollback, which keep states in memory). `load_state` takes both.
    pub fn save_state_raw(&mut self) -> Vec<u8> {
        self.finish_drawing();
        crate::state::to_file_raw(&self.state_body())
    }

    fn state_body(&self) -> Vec<u8> {
        use crate::state::{Snap, piece};
        let mut body = Vec::with_capacity(self.bus.rdram.len() * 2);
        piece(&mut body, "cart", |o| o.extend_from_slice(&self.cart_id()));
        piece(&mut body, "cpu", |o| Snap::save(&self.cpu, o));
        piece(&mut body, "bus", |o| Snap::save(&self.bus, o));
        body
    }

    /// Go back to a save state made by `save_state` (for this same game, with the
    /// same amount of RDRAM). On an error nothing changes.
    pub fn load_state(&mut self, file: &[u8]) -> Result<(), String> {
        use crate::state::{Snap, find, pieces};
        let body = crate::state::from_file(file)?;
        let list = pieces(&body);
        let (Some(cart), Some(cpu), Some(bus)) = (find(&list, "cart"), find(&list, "cpu"), find(&list, "bus")) else {
            return Err("that save state has no console in it".into());
        };
        if cart != self.cart_id() {
            return Err("that save state is from another game".into());
        }
        let ram = find(&pieces(bus), "rdram").map_or(0, |r| r.len());
        if ram != self.bus.rdram.len() {
            return Err(format!(
                "that save state has {} MB of RDRAM, this console has {} MB",
                ram >> 20,
                self.bus.rdram.len() >> 20
            ));
        }
        // Start from a freshly switched-on console, then put every saved value in.
        // The cartridge ROM, the PIF boot ROM, and whoever listens to the sound or
        // the RDP stay as they are.
        let mut pif = Pif::new(self.cart.eeprom);
        pif.rom = std::mem::take(&mut self.bus.pif.rom);
        let mut new_bus = Bus::new(std::mem::take(&mut self.bus.pi.rom), self.bus.rdram.len(), pif);
        new_bus.ai.set_tv(self.cart.tv);
        new_bus.pi.backup = self.cart.save.backup();
        new_bus.pi.isv_echo = self.bus.pi.isv_echo;
        new_bus.ai.sink = self.bus.ai.sink.take();
        new_bus.rdp.tap = self.bus.rdp.tap.take();
        new_bus.rdp.log = self.bus.rdp.log;
        self.finish_drawing();
        let rdp_thread = self.bus.rdp.take_thread();
        let mut new_cpu = Cpu::new();
        new_cpu.trace = self.cpu.trace;
        Snap::load(&mut new_cpu, cpu);
        Snap::load(&mut new_bus, bus);
        if let Some(t) = rdp_thread {
            new_bus.rdp.attach_thread(t);
        }
        self.cpu = new_cpu;
        self.bus = new_bus;
        Ok(())
    }

    /// Run for a number of CPU cycles.
    pub fn run_cycles(&mut self, cycles: u64) {
        let end = self.bus.now + cycles;
        self.bus.rdp.begin_run();
        self.bus.sync();
        while self.bus.now < end {
            self.step_inner();
            self.cpu.skip_idle_loop(&mut self.bus, end);
        }
        self.bus.sync();
        self.finish_drawing();
    }
}
