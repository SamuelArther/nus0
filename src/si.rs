//! SI: the Serial Interface. The RCP's line to the PIF chip.
//!
//! Games copy all 64 bytes of PIF RAM in or out with SI DMA:
//! - write SI_PIF_AD_WR64B: RDRAM -> PIF RAM (send the joybus commands)
//! - write SI_PIF_AD_RD64B: PIF RAM -> RDRAM (get the answers)
//!
//! A DMA takes a while (the PIF is a slow chip); when it's done, the SI
//! interrupt goes off.

use crate::pif::Pif;

/// About how long one 64-byte SI DMA takes, in CPU cycles. Nobody has
/// published a measurement, so this is an estimate. (We tried adding the time
/// the joybus messages need on the wire, from n64brew's 4 us per bit, on top of
/// this: then Super Mario 64's sound ran dry, which never happens on a real
/// console. So until someone measures it on hardware, it stays a fixed time.)
pub const DMA_CYCLES: u64 = 6000;

#[derive(Default)]
pub struct Si {
    pub dram_addr: u32,
    /// CPU cycles until the running DMA ends (0 = no DMA).
    pub countdown: u64,
    pub busy: bool,
    /// Copy into RDRAM when the read DMA finishes (true) or it was a write (false).
    pending_read: bool,
    pending_addr: u32,
}

impl Si {
    pub fn new() -> Si {
        Si::default()
    }

    pub fn status(&self, irq: bool) -> u32 {
        (self.busy as u32) | ((irq as u32) << 12)
    }

    /// Start a DMA from PIF RAM into RDRAM.
    pub fn start_read(&mut self, pif: &mut Pif) {
        pif.run_joybus();
        self.busy = true;
        self.countdown = DMA_CYCLES;
        self.pending_read = true;
        self.pending_addr = self.dram_addr;
    }

    /// Start a DMA from RDRAM into PIF RAM. (The data moves now; the time runs after.)
    pub fn start_write(&mut self, pif: &mut Pif, rdram: &[u8]) {
        let base = (self.dram_addr & 0xFF_FFF8) as usize;
        for i in 0..64 {
            pif.ram[i] = rdram.get(base + i).copied().unwrap_or(0);
        }
        pif.command_written();
        self.busy = true;
        self.countdown = DMA_CYCLES;
        self.pending_read = false;
    }

    /// Where the DMA in progress will write RDRAM when it finishes (PIF -> RDRAM).
    pub fn pending_write(&self) -> Option<u32> {
        (self.busy && self.pending_read).then_some(self.pending_addr & 0xFF_FFF8)
    }

    /// Advance time. Returns true when a DMA finishes (SI interrupt).
    /// How many CPU cycles `tick` can be given without the transfer finishing.
    pub fn quiet_cycles(&self) -> u64 {
        if self.busy { self.countdown } else { u64::MAX }
    }

    pub fn tick(&mut self, cycles: u64, pif: &Pif, rdram: &mut [u8]) -> bool {
        if !self.busy {
            return false;
        }
        if self.countdown > cycles {
            self.countdown -= cycles;
            return false;
        }
        self.countdown = 0;
        self.busy = false;
        if self.pending_read {
            let base = (self.pending_addr & 0xFF_FFF8) as usize;
            for i in 0..64 {
                if base + i < rdram.len() {
                    rdram[base + i] = pif.ram[i];
                }
            }
        }
        true
    }
}

crate::snap!(Si { dram_addr, countdown, busy, pending_read, pending_addr });
