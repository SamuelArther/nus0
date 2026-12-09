//! MI: the MIPS Interface. The RCP's interrupt controller.
//!
//! Six things in the RCP can ask for the CPU's attention: SP (the RSP), SI
//! (controllers), AI (audio), VI (video), PI (cartridge) and DP (the RDP).
//! Each one sets a bit in MI_INTERRUPT. The game picks which ones it cares about
//! in MI_MASK. If any wanted bit is set, the MI pulls the CPU's interrupt line
//! (it shows up as bit IP2 of the CPU's Cause register).

pub const SP: u32 = 1 << 0;
pub const SI: u32 = 1 << 1;
pub const AI: u32 = 1 << 2;
pub const VI: u32 = 1 << 3;
pub const PI: u32 = 1 << 4;
pub const DP: u32 = 1 << 5;

#[derive(Default)]
pub struct Mi {
    /// Pending interrupts (except SP, whose line lives in the RSP and is copied in).
    pub intr: u32,
    pub mask: u32,
    /// MI_MODE: repeat count (bits 6:0), repeat mode (7), EBus mode (8), upper mode (9).
    pub mode: u32,
}

impl Mi {
    pub fn new() -> Mi {
        Mi::default()
    }

    /// Is the CPU's interrupt line pulled?
    #[inline]
    pub fn irq_line(&self) -> bool {
        self.intr & self.mask & 0x3F != 0
    }

    pub fn raise(&mut self, bit: u32) {
        self.intr |= bit;
    }

    pub fn clear(&mut self, bit: u32) {
        self.intr &= !bit;
    }

    pub fn read(&self, addr: u32) -> u32 {
        match (addr >> 2) & 3 {
            0 => self.mode & 0x3FF,
            1 => 0x0202_0102, // MI_VERSION: RSP 2, RDP 2, RAC 1, IO 2
            2 => self.intr & 0x3F,
            _ => self.mask & 0x3F,
        }
    }

    pub fn write(&mut self, addr: u32, v: u32) {
        match (addr >> 2) & 3 {
            0 => {
                let mut m = (self.mode & !0x7F) | (v & 0x7F);
                if v & (1 << 7) != 0 {
                    m &= !(1 << 7);
                }
                if v & (1 << 8) != 0 {
                    m |= 1 << 7;
                }
                if v & (1 << 9) != 0 {
                    m &= !(1 << 8);
                }
                if v & (1 << 10) != 0 {
                    m |= 1 << 8;
                }
                if v & (1 << 11) != 0 {
                    self.intr &= !DP;
                }
                if v & (1 << 12) != 0 {
                    m &= !(1 << 9);
                }
                if v & (1 << 13) != 0 {
                    m |= 1 << 9;
                }
                self.mode = m;
            }
            3 => {
                // Pairs of clear/set bits, one pair per interrupt.
                for n in 0..6 {
                    let clear = v & (1 << (n * 2)) != 0;
                    let set = v & (1 << (n * 2 + 1)) != 0;
                    if clear && !set {
                        self.mask &= !(1 << n);
                    }
                    if set && !clear {
                        self.mask |= 1 << n;
                    }
                }
            }
            _ => {}
        }
    }
}

crate::snap!(Mi { intr, mask, mode });
