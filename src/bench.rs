//! `nus0 bench`: run a game headless as fast as possible and say how fast it went,
//! plus a fingerprint ("hash") of everything it showed and played.
//!
//!   nus0 bench <rom> [--frames N] [--every K] [--no-hash]
//!
//! The hash covers every frame's picture (what the VI shows, as RGB), every audio
//! sample, and the machine's final state (RDRAM, CPU registers, cycle counts). Any
//! speed-up must leave it exactly the same: that's how we know a faster NUS0 still
//! runs games exactly the same way. NUS0_PAD works here too (see main.rs).
//!
//! Only the time spent emulating is measured (hashing the pictures isn't).

use crate::audio::AudioSink;
use crate::n64::{N64, RDRAM_8MB};
use std::time::{Duration, Instant};

/// A simple, fast 64-bit hash (FNV-1a style, on 8-byte words). Not for security,
/// just for "is this exactly the same as before".
#[derive(Clone, Copy, Debug)]
pub struct Hasher(pub u64);

impl Default for Hasher {
    fn default() -> Self {
        Hasher(0xCBF2_9CE4_8422_2325)
    }
}

impl Hasher {
    #[inline]
    pub fn word(&mut self, w: u64) {
        self.0 = (self.0 ^ w).wrapping_mul(0x0000_0100_0000_01B3).rotate_left(29);
    }

    pub fn bytes(&mut self, b: &[u8]) {
        let mut it = b.chunks_exact(8);
        for c in &mut it {
            self.word(u64::from_le_bytes(c.try_into().unwrap()));
        }
        for &x in it.remainder() {
            self.word(x as u64);
        }
        self.word(b.len() as u64);
    }
}

/// Hash of the picture the VI is showing right now.
pub fn frame_hash(n64: &N64) -> u64 {
    let (w, h, rgb) = n64.bus.vi.framebuffer_rgb(&n64.bus.rdram);
    let mut x = Hasher::default();
    x.word(((w as u64) << 32) | h as u64);
    x.bytes(&rgb);
    x.0
}

/// Hash of the parts of the machine that games can see (memory, registers, time).
pub fn state_hash(n64: &N64) -> u64 {
    let mut x = Hasher::default();
    x.bytes(&n64.bus.rdram);
    for &r in n64.cpu.gpr.iter() {
        x.word(r);
    }
    x.word(n64.cpu.hi);
    x.word(n64.cpu.lo);
    x.word(n64.cpu.pc);
    x.word(n64.cpu.cycles);
    x.word(n64.bus.now);
    x.bytes(&n64.bus.rsp.mem[..]);
    x.0
}

/// Hash of all the sound recorded so far.
pub fn audio_hash(sink: &AudioSink) -> u64 {
    let mut x = Hasher::default();
    for s in &sink.segments {
        x.word(s.rate.to_bits());
        for c in s.samples.chunks(4) {
            let mut w = 0u64;
            for (k, &v) in c.iter().enumerate() {
                w |= (v as u16 as u64) << (16 * k);
            }
            x.word(w);
        }
    }
    x.word(sink.frames() as u64);
    x.0
}

pub struct BenchResult {
    pub frames: u64,
    pub emulated_secs: f64,
    pub wall: Duration,
    pub frames_hash: u64,
    pub audio_hash: u64,
    pub state_hash: u64,
    /// Share of the CPU's cycles that were skipped idle loops.
    pub idle: f64,
}

/// Run `frames` frames of `rom` (built-in boot, 8 MB), hashing every `every`-th frame's
/// picture (0 = none).
pub fn run(rom: Vec<u8>, frames: u64, every: u64, pad: &str) -> Result<BenchResult, String> {
    let mut n64 = N64::new(rom, RDRAM_8MB)?;
    // The cartridge clock (if any) must not depend on today's date.
    if let Some(rtc) = n64.bus.pif.rtc.as_mut() {
        *rtc = crate::pif::Rtc::new(crate::pif::days_from_date(2000, 1, 1) * 86_400);
    }
    n64.bus.ai.sink = Some(AudioSink::new());
    n64.pipelined = true;
    let script = crate::netplay::PadScript::parse(pad)?;
    let mut fh = Hasher::default();
    let mut wall = Duration::ZERO;
    for f in 0..frames {
        script.apply(f, &mut n64.bus.pif.pads);
        let t = Instant::now();
        n64.run_frame(6_500_000);
        wall += t.elapsed();
        if every != 0 && (f + 1) % every == 0 {
            fh.word(frame_hash(&n64));
        }
    }
    n64.finish_drawing();
    let sink = n64.bus.ai.sink.take().unwrap_or_default();
    Ok(BenchResult {
        frames,
        emulated_secs: n64.bus.now as f64 / crate::ai::CPU_HZ as f64,
        wall,
        frames_hash: fh.0,
        audio_hash: audio_hash(&sink),
        state_hash: state_hash(&n64),
        idle: n64.cpu.idle_skipped as f64 / n64.cpu.cycles.max(1) as f64,
    })
}

pub fn command(args: &[String]) {
    let mut rom = None;
    let mut frames = 600u64;
    let mut every = 1u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--frames" => {
                i += 1;
                frames = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(frames);
            }
            "--every" => {
                i += 1;
                every = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(every);
            }
            "--no-hash" => every = 0,
            a if rom.is_none() && !a.starts_with("--") => rom = Some(a.to_string()),
            _ => {
                eprintln!("usage: nus0 bench <rom> [--frames N] [--every K] [--no-hash]");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let Some(rom) = rom else {
        eprintln!("usage: nus0 bench <rom> [--frames N] [--every K] [--no-hash]");
        std::process::exit(2);
    };
    let data = std::fs::read(&rom).unwrap_or_else(|e| {
        eprintln!("can't read {rom}: {e}");
        std::process::exit(1);
    });
    let pad = std::env::var("NUS0_PAD").unwrap_or_default();
    let r = run(data, frames, every, &pad).unwrap_or_else(|e| {
        eprintln!("{rom}: {e}");
        std::process::exit(1);
    });
    let secs = r.wall.as_secs_f64();
    println!(
        "{} frames in {:.2}s = {:.1} fps ({:.0}% of real time, {:.0}% idle); frames {:016X} audio {:016X} state {:016X}",
        r.frames,
        secs,
        r.frames as f64 / secs,
        100.0 * r.emulated_secs / secs,
        100.0 * r.idle,
        r.frames_hash,
        r.audio_hash,
        r.state_hash
    );
}
