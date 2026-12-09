//! The VR4300's two caches: little fast memories inside the CPU that keep copies
//! of recently used RAM.
//!
//! - Instruction cache: 16 KB, in 512 lines of 32 bytes.
//! - Data cache: 8 KB, in 512 lines of 16 bytes. It's "write-back": a store only
//!   changes the cache line (marking it "dirty"), and RAM gets the new data later,
//!   when the line is thrown out or the game asks for a write-back.
//!
//! Both are "direct mapped": an address can only live in ONE line, picked by some
//! of its virtual address bits (the index). The line remembers which physical
//! address it holds (the tag).
//!
//! Why emulate this? Because games see the difference! If the CPU writes data
//! through the cache and then asks the RSP or a DMA to read RAM, the RAM still has
//! the OLD data unless the game flushed the cache first. And IPL3 uses CACHE
//! instructions to set the caches up.

pub const ICACHE_LINE: usize = 32;
pub const DCACHE_LINE: usize = 16;
pub const LINES: usize = 512;

#[derive(Clone, Copy)]
pub struct ILine {
    pub valid: bool,
    /// Physical address bits 31:12.
    pub tag: u32,
    pub data: [u8; ICACHE_LINE],
}

#[derive(Clone, Copy)]
pub struct DLine {
    pub valid: bool,
    pub dirty: bool,
    pub tag: u32,
    pub data: [u8; DCACHE_LINE],
}

pub struct Caches {
    pub i: Box<[ILine; LINES]>,
    pub d: Box<[DLine; LINES]>,
}

impl Default for Caches {
    fn default() -> Self {
        Self::new()
    }
}

impl Caches {
    pub fn new() -> Caches {
        Caches {
            i: Box::new([ILine { valid: false, tag: 0, data: [0; ICACHE_LINE] }; LINES]),
            d: Box::new([DLine { valid: false, dirty: false, tag: 0, data: [0; DCACHE_LINE] }; LINES]),
        }
    }

    /// Which instruction cache line an address uses (virtual address bits 13:5).
    #[inline]
    pub fn i_index(vaddr: u64) -> usize {
        ((vaddr >> 5) & 0x1FF) as usize
    }

    /// Which data cache line an address uses (virtual address bits 12:4).
    #[inline]
    pub fn d_index(vaddr: u64) -> usize {
        ((vaddr >> 4) & 0x1FF) as usize
    }

    /// The tag stored for a physical address.
    #[inline]
    pub fn tag(paddr: u32) -> u32 {
        paddr >> 12
    }
}

impl Default for ILine {
    fn default() -> Self {
        ILine { valid: false, tag: 0, data: [0; ICACHE_LINE] }
    }
}
impl Default for DLine {
    fn default() -> Self {
        DLine { valid: false, dirty: false, tag: 0, data: [0; DCACHE_LINE] }
    }
}
crate::snap!(ILine { valid, tag, data });
crate::snap!(DLine { valid, dirty, tag, data });
crate::snap_list!(ILine; [ILine; LINES]);
crate::snap_list!(DLine; [DLine; LINES]);
impl crate::state::Snap for Box<[ILine; LINES]> {
    fn save(&self, out: &mut Vec<u8>) {
        (**self).save(out)
    }
    fn load(&mut self, data: &[u8]) {
        (**self).load(data)
    }
}
impl crate::state::Snap for Box<[DLine; LINES]> {
    fn save(&self, out: &mut Vec<u8>) {
        (**self).save(out)
    }
    fn load(&mut self, data: &[u8]) {
        (**self).load(data)
    }
}
crate::snap!(Caches { i, d });
