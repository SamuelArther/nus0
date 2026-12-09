//! AI: the Audio Interface. It plays sound samples out of RDRAM.
//!
//! (From n64brew's "Audio Interface" page.) The AI doesn't mix or decode
//! anything: the game (usually with the RSP's audio microcode) leaves finished
//! samples in RDRAM, 16-bit signed big-endian, stereo: left, right, left,
//! right... The AI copies them out by DMA and feeds them straight to the DAC
//! chip. It has no sample memory of its own, so the DMA moves at exactly the
//! speed the sound plays.
//!
//! Registers (at 0x0450_0000):
//!   0x00 AI_DRAM_ADDR  write: RDRAM address of the next buffer (bits 23:0, 8-byte aligned)
//!   0x04 AI_LENGTH     write: its length in bytes (bits 17:0, multiple of 8) - this queues it.
//!                      read: how many bytes of the playing buffer are still to be fetched.
//!   0x08 AI_CONTROL    write: bit 0 = DMA enable
//!   0x0C AI_STATUS     read: bit 31 and bit 0 FULL, bit 30 BUSY, bit 25 DMA enabled,
//!                      bits 24 and 20 always 1. Write (any value): acknowledge the AI interrupt.
//!   0x10 AI_DACRATE    write: sample rate = VI clock / (DACRATE + 1)   (14 bits)
//!   0x14 AI_BITRATE    write: the DAC's bit clock = VI clock / 2 / (BITRATE + 1)  (4 bits);
//!                      0 stops the clock, and with it the AI.
//!   The write-only registers read back as AI_LENGTH.
//!
//! Double buffering: the AI holds two buffers, the one playing and one waiting.
//! BUSY = one is playing, FULL = there's one waiting too (a third write to
//! AI_LENGTH is ignored). The AI interrupt fires when a buffer STARTS playing,
//! which gives the game a whole buffer's time to queue the next one.
//!
//! The DMA fetches 8 bytes (two stereo samples) at a time. Its address counter
//! has a known hardware bug: the carry out of the low 13 bits lands one fetch
//! late. Inside a buffer that never shows, but if a buffer ends exactly on an
//! 8 KB (0x2000) boundary, the late carry is added to the NEXT buffer, which then
//! plays from 0x2000 bytes further on than the game asked for.
//!
//! Things the docs don't say, and what we do:
//! - When no buffer is playing (the game fell behind), the DAC keeps sending
//!   the last sample it got (we hold it, so a gap is flat rather than a click).
//! - A zero-length write to AI_LENGTH queues nothing.
//! - AI_STATUS's COUNT/WC/BC bits (the DAC's clock lines) read as 0.
//!
//! We never play sound out loud: the samples go to `sink` (if there is one),
//! which can write a .wav file.

use crate::audio::AudioSink;
use crate::cart::Tv;

/// The VI clock is also the AI's clock. It depends on the console's TV standard.
pub const VI_CLOCK_NTSC: u64 = 48_681_812;
pub const VI_CLOCK_PAL: u64 = 49_656_530;
pub const VI_CLOCK_MPAL: u64 = 48_628_316;
/// The CPU's clock: the emulator's time is counted in CPU cycles.
pub const CPU_HZ: u64 = 93_750_000;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Buffer {
    /// Where the next 8 bytes come from.
    addr: u32,
    /// Bytes still to fetch.
    len: u32,
}

pub struct Ai {
    /// AI_DRAM_ADDR as last written.
    pub dram_addr: u32,
    /// AI_CONTROL bit 0: DMA enable.
    pub control: u32,
    pub dacrate: u32,
    pub bitrate: u32,
    /// [0] = playing now, [1] = waiting.
    fifo: [Buffer; 2],
    count: usize,
    /// The address counter's late carry (see the top of this file).
    carry: bool,
    /// The AI's clock rate in Hz (the VI clock).
    clock_hz: u64,
    /// Time since the last sample went out, in units of 1/(CPU_HZ * clock_hz)
    /// seconds: each CPU cycle adds clock_hz, each AI clock is CPU_HZ. Integers,
    /// so the sample clock never drifts against the CPU.
    phase: u64,
    /// The second sample of the last 8-byte fetch, waiting for its turn
    /// (and whether it's the last sample of its buffer).
    next: Option<([i16; 2], bool)>,
    /// The sample the DAC is sending now.
    pub last: [i16; 2],
    /// Has any sample been fetched yet? (Recording starts at the first one.)
    pub started: bool,
    /// Samples played that came from RDRAM.
    pub played: u64,
    /// Sample periods after the first sample where there was nothing to play
    /// (the game didn't queue a buffer in time). This is a "gap".
    pub underruns: u64,
    /// Where every sample goes, if someone wants them (e.g. --wav).
    pub sink: Option<AudioSink>,
}

impl Default for Ai {
    fn default() -> Self {
        Self::new()
    }
}

impl Ai {
    pub fn new() -> Ai {
        Ai {
            dram_addr: 0,
            control: 0,
            dacrate: 0,
            bitrate: 0,
            fifo: [Buffer::default(); 2],
            count: 0,
            carry: false,
            clock_hz: VI_CLOCK_NTSC,
            phase: 0,
            next: None,
            last: [0, 0],
            started: false,
            played: 0,
            underruns: 0,
            sink: None,
        }
    }

    /// Pick the clock for the console's TV standard.
    pub fn set_tv(&mut self, tv: Tv) {
        self.clock_hz = match tv {
            Tv::Ntsc => VI_CLOCK_NTSC,
            Tv::Pal => VI_CLOCK_PAL,
            Tv::Mpal => VI_CLOCK_MPAL,
        };
    }

    /// Is the AI playing a buffer?
    pub fn busy(&self) -> bool {
        self.count > 0
    }

    pub fn read(&self, addr: u32) -> u32 {
        match (addr >> 2) & 7 {
            3 => {
                // AI_STATUS
                let full = (self.count >= 2) as u32;
                let busy = (self.count >= 1) as u32;
                (full << 31) | (busy << 30) | ((self.control & 1) << 25) | (1 << 24) | (1 << 20) | full
            }
            // AI_LENGTH; the write-only registers read back as AI_LENGTH too.
            _ => {
                if self.count > 0 {
                    self.fifo[0].len
                } else {
                    0
                }
            }
        }
    }

    /// Write an AI register. Returns (a buffer started: raise the AI interrupt,
    /// the AI interrupt was acknowledged: clear it).
    pub fn write(&mut self, addr: u32, v: u32) -> (bool, bool) {
        match (addr >> 2) & 7 {
            0 => self.dram_addr = v & 0xFF_FFF8,
            1 => {
                let len = v & 0x3_FFF8;
                if self.count < 2 && len > 0 {
                    self.fifo[self.count] = Buffer { addr: self.dram_addr, len };
                    self.count += 1;
                    // Nothing was playing: this one starts straight away.
                    if self.count == 1 {
                        return (true, false);
                    }
                }
            }
            2 => self.control = v & 1,
            3 => return (false, true),
            4 => self.dacrate = v & 0x3FFF,
            5 => self.bitrate = v & 0xF,
            _ => {}
        }
        (false, false)
    }

    /// The sample rate the game picked, in Hz.
    pub fn sample_rate(&self) -> f64 {
        self.clock_hz as f64 / (self.dacrate as f64 + 1.0)
    }

    /// Let `cycles` CPU cycles go by. Plays every sample that's due.
    /// Returns true if a buffer started playing (raise the AI interrupt).
    pub fn tick(&mut self, cycles: u64, rdram: &[u8]) -> bool {
        // BITRATE 0 stops the DAC's clock: nothing moves.
        if self.bitrate == 0 {
            return false;
        }
        self.phase += cycles * self.clock_hz;
        let period = (self.dacrate as u64 + 1) * CPU_HZ;
        let mut irq = false;
        while self.phase >= period {
            self.phase -= period;
            irq |= self.play_one(rdram);
        }
        irq
    }

    /// How many CPU cycles `tick` can be given without a sample period ending
    /// (u64::MAX when the clock is stopped).
    pub fn quiet_cycles(&self) -> u64 {
        if self.bitrate == 0 {
            return u64::MAX;
        }
        let period = (self.dacrate as u64 + 1) * CPU_HZ;
        // tick plays a sample once phase + cycles * clock_hz reaches the period
        (period.saturating_sub(self.phase)).div_ceil(self.clock_hz.max(1))
    }

    /// One sample period: send the next sample to the DAC.
    fn play_one(&mut self, rdram: &[u8]) -> bool {
        let mut irq = false;
        let mut ends_buffer = false;
        let sample = if let Some((s, end)) = self.next.take() {
            ends_buffer = end;
            Some(s)
        } else if self.count > 0 && self.control & 1 != 0 {
            let (pair, end, started) = self.fetch(rdram);
            irq = started;
            self.next = Some((pair[1], end));
            Some(pair[0])
        } else {
            None
        };
        match sample {
            Some(s) => {
                self.last = s;
                self.started = true;
                self.played += 1;
            }
            None if self.started => self.underruns += 1,
            None => return irq, // nothing has ever played: nothing to record
        }
        let rate = self.sample_rate();
        if let Some(sink) = &mut self.sink {
            sink.push(rate, self.last, sample.is_none());
            if ends_buffer {
                sink.mark_boundary();
            }
        }
        irq
    }

    /// DMA 8 bytes (two stereo samples) from the playing buffer. Returns them,
    /// whether they were the buffer's last, and whether the waiting buffer started.
    /// Every part of RDRAM the next `tick` could read (both buffers, also where
    /// a late carry would move the first one).
    pub fn ram_ranges(&self) -> [(u32, usize); 3] {
        let b0 = &self.fifo[0];
        let carried = (b0.addr + 0x2000) & 0xFF_E000 | (b0.addr & 0x1FFF);
        let len = |b: &Buffer| b.len as usize + 16;
        [(b0.addr & 0xFF_FFF8, len(b0)), (carried & 0xFF_FFF8, len(b0)), (self.fifo[1].addr & 0xFF_FFF8, len(&self.fifo[1]))]
    }

    fn fetch(&mut self, rdram: &[u8]) -> ([[i16; 2]; 2], bool, bool) {
        let b = &mut self.fifo[0];
        // The late carry from the previous fetch arrives now.
        if self.carry {
            b.addr = (b.addr + 0x2000) & 0xFF_E000 | (b.addr & 0x1FFF);
            self.carry = false;
        }
        let a = (b.addr & 0xFF_FFF8) as usize;
        let mut bytes = [0u8; 8];
        if a + 8 <= rdram.len() {
            bytes.copy_from_slice(&rdram[a..a + 8]);
        }
        let w = |i: usize| i16::from_be_bytes([bytes[i], bytes[i + 1]]);
        let pair = [[w(0), w(2)], [w(4), w(6)]];
        // Step the address: the low 13 bits now, their carry on the next fetch.
        let low = (b.addr + 8) & 0x1FFF;
        self.carry = low == 0;
        b.addr = (b.addr & 0xFF_E000) | low;
        b.len -= 8;
        let mut started = false;
        let end = b.len == 0;
        if end {
            self.fifo[0] = self.fifo[1];
            self.fifo[1] = Buffer::default();
            self.count -= 1;
            started = self.count > 0;
        }
        (pair, end, started)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: u32 = 0x0450_0004;
    const ADDR: u32 = 0x0450_0000;
    const CTRL: u32 = 0x0450_0008;
    const STATUS: u32 = 0x0450_000C;
    const DACRATE: u32 = 0x0450_0010;
    const BITRATE: u32 = 0x0450_0014;

    /// An AI with DMA on, DACRATE 1520 (32 kHz-ish) and a sink.
    fn ai() -> Ai {
        let mut ai = Ai::new();
        ai.write(DACRATE, 1520);
        ai.write(BITRATE, 15);
        ai.write(CTRL, 1);
        ai.sink = Some(AudioSink::new());
        ai
    }

    /// CPU cycles for `n` samples at the AI's current rate, rounded up.
    fn cycles_for(ai: &Ai, n: u64) -> u64 {
        ((ai.dacrate as u64 + 1) * CPU_HZ * n).div_ceil(ai.clock_hz)
    }

    /// RDRAM where the 16-bit word at byte offset i holds i/2 (so samples are easy to check).
    fn ramp_ram() -> Vec<u8> {
        let mut ram = vec![0u8; 0x10000];
        for i in (0..ram.len()).step_by(2) {
            ram[i..i + 2].copy_from_slice(&((i / 2) as u16).to_be_bytes());
        }
        ram
    }

    fn queue(ai: &mut Ai, addr: u32, len: u32) -> (bool, bool) {
        ai.write(ADDR, addr);
        ai.write(LEN, len)
    }

    #[test]
    fn status_busy_and_full() {
        let mut ai = ai();
        assert_eq!(ai.read(STATUS), 0x0310_0000, "idle, DMA enabled: bits 25, 24, 20");
        assert_eq!(queue(&mut ai, 0x1000, 0x100), (true, false), "first buffer starts: interrupt");
        assert_eq!(ai.read(STATUS), 0x4310_0000, "busy");
        assert_eq!(queue(&mut ai, 0x2000, 0x100), (false, false), "second buffer waits: no interrupt");
        assert_eq!(ai.read(STATUS), 0xC310_0001, "busy + full (bits 31 and 0)");
        // A third is ignored.
        queue(&mut ai, 0x3000, 0x80);
        assert_eq!(ai.fifo[1], Buffer { addr: 0x2000, len: 0x100 });
        ai.write(CTRL, 0);
        assert_eq!(ai.read(STATUS) & (1 << 25), 0, "bit 25 follows AI_CONTROL");
        // Writing AI_STATUS acknowledges the interrupt.
        assert_eq!(ai.write(STATUS, 0), (false, true));
    }

    #[test]
    fn address_and_length_rules() {
        let mut ai = ai();
        ai.write(ADDR, 0xFFFF_FFFF);
        assert_eq!(ai.dram_addr, 0xFF_FFF8, "24 bits, 8-byte aligned");
        ai.write(LEN, 0xFFFF_FFFF);
        assert_eq!(ai.read(LEN), 0x3_FFF8, "18 bits, multiple of 8: max 0x3FFF8");
        let mut ai = self::ai();
        ai.write(ADDR, 0x1000);
        assert_eq!(ai.write(LEN, 7), (false, false), "length 7 rounds down to 0: nothing queued");
        assert!(!ai.busy());
        assert_eq!(ai.write(LEN, 0x13), (true, false));
        assert_eq!(ai.read(LEN), 0x10);
        // The write-only registers read back as AI_LENGTH.
        for r in [ADDR, CTRL, DACRATE, BITRATE] {
            assert_eq!(ai.read(r), 0x10, "reading {r:08X}");
        }
        assert_eq!(ai.write(DACRATE, 0xFFFF), (false, false));
        assert_eq!(ai.dacrate, 0x3FFF, "14 bits");
        ai.write(BITRATE, 0xFF);
        assert_eq!(ai.bitrate, 0xF, "4 bits");
    }

    #[test]
    fn plays_at_the_dacrate_and_fetches_8_bytes_at_a_time() {
        let ram = ramp_ram();
        let mut ai = ai();
        queue(&mut ai, 0x100, 0x40); // 16 samples
        // Sample rate: 48681812 / 1521 Hz. One sample takes 1521 * 93.75M / 48.68M ≈ 2929.2 CPU cycles.
        assert!((ai.sample_rate() - 32006.452).abs() < 0.001);
        let one = cycles_for(&ai, 1);
        assert_eq!(one, 2930);
        ai.tick(one - 1, &ram);
        assert_eq!(ai.played, 0, "not quite a sample period yet");
        assert_eq!(ai.read(LEN), 0x40);
        ai.tick(1, &ram);
        assert_eq!(ai.played, 1);
        assert_eq!(ai.read(LEN), 0x38, "one 8-byte block fetched for 2 samples");
        ai.tick(one, &ram);
        assert_eq!(ai.played, 2);
        assert_eq!(ai.read(LEN), 0x38, "second sample came from the same block");
        // Samples: 0x100 bytes in = word 0x80: left 0x80, right 0x81, then 0x82, 0x83...
        let s = &ai.sink.as_ref().unwrap().segments[0].samples;
        assert_eq!(&s[..4], &[0x80, 0x81, 0x82, 0x83]);
    }

    #[test]
    fn interrupt_when_the_next_buffer_starts() {
        let ram = ramp_ram();
        let mut ai = ai();
        assert!(queue(&mut ai, 0x0, 0x10).0); // 4 samples
        queue(&mut ai, 0x1000, 0x10);
        let mut irqs = vec![];
        for n in 1..=10 {
            // one sample period at a time
            if ai.tick(cycles_for(&ai, n) - cycles_for(&ai, n - 1), &ram) {
                irqs.push(n);
            }
        }
        // Buffer 1's last block is fetched at sample 3: buffer 2 starts then.
        assert_eq!(irqs, vec![3]);
        assert_eq!(ai.played, 8);
        assert_eq!(ai.underruns, 2, "samples 9 and 10 had nothing to play");
        assert!(!ai.busy());
        let sink = ai.sink.as_ref().unwrap();
        let s = &sink.segments[0].samples;
        assert_eq!(s.len(), 20);
        assert_eq!(&s[..8], &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(&s[8..16], &[0x800, 0x801, 0x802, 0x803, 0x804, 0x805, 0x806, 0x807]);
        assert_eq!(&s[16..], &[0x806, 0x807, 0x806, 0x807], "a gap holds the last sample");
        assert_eq!(sink.boundaries, vec![4, 8], "buffer ends, counted in stereo frames");
        assert_eq!(sink.gap_frames, 2);
    }

    #[test]
    fn exact_timing_over_a_second() {
        // Integer clocks: one second of CPU cycles plays exactly rate samples (rounded down).
        let ram = vec![0u8; 0x40000];
        let mut ai = ai();
        ai.sink = None;
        queue(&mut ai, 0, 0x3_FFF8);
        queue(&mut ai, 0, 0x3_FFF8);
        let mut t = 0;
        while t < CPU_HZ {
            ai.tick(7, &ram);
            t += 7;
        }
        // 93.75M cycles = 1 s (plus up to 6 cycles); 48681812 / 1521 = 32006.45
        assert_eq!(ai.played, 32006);
        // PAL: 49656530 / 1521 = 32647.3
        let mut ai = self::ai();
        ai.set_tv(Tv::Pal);
        queue(&mut ai, 0, 0x3_FFF8);
        queue(&mut ai, 0, 0x3_FFF8);
        ai.tick(CPU_HZ, &ram);
        assert_eq!(ai.played, 32647);
        let mut ai = self::ai();
        ai.set_tv(Tv::Mpal);
        assert!((ai.sample_rate() - 48_628_316.0 / 1521.0).abs() < 1e-9);
    }

    #[test]
    fn dma_disabled_or_bitrate_zero_stops_fetching() {
        let ram = ramp_ram();
        let mut ai = ai();
        ai.write(CTRL, 0);
        queue(&mut ai, 0, 0x10);
        ai.tick(cycles_for(&ai, 4), &ram);
        assert_eq!(ai.played, 0);
        assert_eq!(ai.read(LEN), 0x10, "nothing fetched with DMA off");
        ai.write(CTRL, 1);
        ai.write(BITRATE, 0);
        ai.tick(cycles_for(&ai, 4), &ram);
        assert_eq!(ai.played, 0, "BITRATE 0 stops the clock");
        ai.write(BITRATE, 15);
        ai.tick(cycles_for(&ai, 4), &ram);
        assert_eq!(ai.played, 4);
        assert!(!ai.busy());
    }

    #[test]
    fn carry_bug_at_an_8kb_boundary() {
        let ram = ramp_ram();
        let mut ai = ai();
        // Buffer 1 ends exactly at 0x2000: buffer 2 (asked for at 0x4000) plays from 0x6000.
        queue(&mut ai, 0x1FF0, 0x10);
        queue(&mut ai, 0x4000, 0x10);
        ai.tick(cycles_for(&ai, 8), &ram);
        let s = &ai.sink.as_ref().unwrap().segments[0].samples;
        assert_eq!(&s[..8], &[0xFF8, 0xFF9, 0xFFA, 0xFFB, 0xFFC, 0xFFD, 0xFFE, 0xFFF]);
        assert_eq!(&s[8..16], &[0x3000, 0x3001, 0x3002, 0x3003, 0x3004, 0x3005, 0x3006, 0x3007]);

        // Crossing 0x2000 INSIDE a buffer carries normally (one fetch late, but before it's used).
        let mut ai = self::ai();
        queue(&mut ai, 0x1FF8, 0x10);
        queue(&mut ai, 0x4000, 0x8);
        ai.tick(cycles_for(&ai, 6), &ram);
        let s = &ai.sink.as_ref().unwrap().segments[0].samples;
        assert_eq!(&s[..8], &[0xFFC, 0xFFD, 0xFFE, 0xFFF, 0x1000, 0x1001, 0x1002, 0x1003]);
        assert_eq!(&s[8..12], &[0x2000, 0x2001, 0x2002, 0x2003], "next buffer is where it was asked for");
    }

    #[test]
    fn interrupt_goes_through_the_mi() {
        use crate::bus::Bus;
        use crate::mi;
        use crate::pif::{Eeprom, Pif};
        let mut bus = Bus::new(vec![0; 0x1000], 0x10_0000, Pif::new(Eeprom::None));
        bus.write32(DACRATE, 1520);
        bus.write32(BITRATE, 15);
        bus.write32(CTRL, 1);
        bus.write32(ADDR, 0x1000);
        bus.write32(LEN, 0x10);
        assert!(bus.mi.intr & mi::AI != 0, "a buffer starting raises MI_INTR bit 2");
        bus.write32(STATUS, 0);
        assert_eq!(bus.mi.intr & mi::AI, 0, "writing AI_STATUS clears it");
        bus.write32(ADDR, 0x2000);
        bus.write32(LEN, 0x10);
        assert_eq!(bus.mi.intr & mi::AI, 0, "queued behind another: no interrupt yet");
        assert_eq!(bus.read32(STATUS) >> 30, 3, "busy and full");
        // The first buffer's last block is fetched at sample 3: the second starts.
        let one = cycles_for(&bus.ai, 1);
        bus.tick(one * 2);
        assert_eq!(bus.mi.intr & mi::AI, 0);
        bus.tick(one);
        assert!(bus.mi.intr & mi::AI != 0, "second buffer started");
        assert_eq!(bus.read32(STATUS) >> 30, 1, "busy, not full");
        bus.write32(STATUS, 0);
        bus.tick(one * 4);
        assert_eq!(bus.read32(STATUS) >> 30, 0, "idle");
        assert_eq!(bus.mi.intr & mi::AI, 0, "running dry is no interrupt");
    }
}

crate::snap!(Buffer { addr, len });
crate::snap_list!(Buffer; [Buffer; 2]);
crate::snap!(Ai { dram_addr, control, dacrate, bitrate, fifo, count, carry, clock_hz, phase, next, last, started, played,
    underruns } skip { sink });

/// The waiting second sample: (left, right, last of its buffer?).
impl crate::state::Snap for Option<([i16; 2], bool)> {
    fn save(&self, out: &mut Vec<u8>) {
        if let Some(([l, r], end)) = self {
            crate::state::Snap::save(&(*l, *r, *end), out);
        }
    }
    fn load(&mut self, data: &[u8]) {
        if data.is_empty() {
            *self = None;
        } else {
            let mut t = (0i16, 0i16, false);
            crate::state::Snap::load(&mut t, data);
            *self = Some(([t.0, t.1], t.2));
        }
    }
}
