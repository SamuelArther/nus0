//! NUS0's command line.
//!
//!   nus0                        pick a game from your games folder, then play it
//!   nus0 romdir [folder]        show (or change) where your games are
//!   nus0 play <rom> [options]   play it in a window, with sound and controllers
//!                               (see src/frontend/mod.rs for the keys; `nus0 play`
//!                               with --hidden never shows the window or plays sound)
//!   nus0 pads [--watch]         list USB N64 controller adapters (and show what they press)
//!   nus0 bench <rom> [--frames N] how fast does it run? (headless; prints fps and a hash, see bench.rs)
//!
//!   nus0 <rom> [--frames N] [--dump out.png] [--dump-dir DIR] [--wav out.wav] [--save FILE] [--pak FILE] [--rumble] [--trace] [--4mb] [--cycles N] [--quiet]
//!
//! Runs headless (no window, no sound): it runs N frames, then can save what
//! the VI is showing as a PNG. ISViewer text (test ROM output) goes to stdout.
//!
//!   --wav out.wav           record everything the AI played into a .wav (16-bit stereo,
//!                           at the game's own sample rate; 48000 Hz if the game changed rate)
//!   --dump-dir DIR          save EVERY frame as DIR/frame_00000.png ... (for making videos)
//!   --save FILE             the cartridge's save memory (EEPROM/SRAM/FlashRAM): loaded from
//!                           FILE at the start if it exists, written back to FILE at the end
//!   --pak FILE              plug a Controller Pak into controller 1, kept in FILE the same way
//!   --rumble                plug a Rumble Pak into controller 1 instead
//!   --pif FILE              boot with your own console's PIF boot ROM dump
//!   --builtin-boot          boot with NUS0's clean-room boot even if a pifdata.bin is
//!                           found (default: NUS0_PIF, then ~/.nus0/pifdata.bin, else
//!                           the built-in boot; see src/boot.rs)
//!   --netplay-view P        split-screen netplay: show only player P's (1-4) own view,
//!                           drawn again full size (needs the game's file in patches/).
//!                           All 4 controllers are plugged in. The game runs exactly the same.
//!   NUS0_PAD="start@300,a@400-405,sdown@500-510,2:a@600"
//!                           pretend controller presses: button@frame or button@from-to,
//!                           "2:" in front for controller port 2 (1-4; port 1 if left out).
//!                           Buttons: a b z start l r up down left right cu cd cl cr,
//!                           and the stick pushed all the way: sup sdown sleft sright.

use nus0::n64::{N64, RDRAM_4MB, RDRAM_8MB};
use std::path::PathBuf;

fn usage() -> ! {
    eprintln!("{}", nus0::frontend::CREDIT);
    eprintln!("usage: nus0 play <rom.z64|.v64|.n64> [options]   (play it in a window; nus0 play --help)");
    eprintln!("       nus0                                        (pick a game from your games folder and play it)");
    eprintln!("       nus0 romdir [folder]                        (show or change where your games are)");
    eprintln!("       nus0 pads [--watch]                         (list USB N64 controller adapters)");
    eprintln!("       nus0 <rom.z64|.v64|.n64> [--frames N] [--dump out.png] [--dump-dir DIR] [--wav out.wav] [--save FILE] [--pak FILE] [--rumble] [--pif FILE | --builtin-boot] [--netplay-view P] [--trace] [--4mb] [--cycles N] [--quiet]");
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("play") if args.iter().any(|a| a == "-h" || a == "--help") => {
            eprintln!("{}", nus0::frontend::CREDIT);
            eprintln!("{}", nus0::frontend::USAGE);
            std::process::exit(2);
        }
        Some("play") => return nus0::frontend::play(&args[1..]),
        Some("romdir") => return nus0::frontend::romdir_command(&args[1..]),
        None => return nus0::frontend::play(&[]), // just `nus0`: pick a game and play it
        Some("pads") => return nus0::frontend::pads_command(&args[1..]),
        Some("bench") => return nus0::bench::command(&args[1..]),
        _ => {}
    }
    let mut rom_path = None;
    let mut frames: u64 = 60;
    let mut cycles: Option<u64> = None;
    let mut dump: Option<PathBuf> = None;
    let mut dump_dir: Option<PathBuf> = None;
    let mut wav: Option<PathBuf> = None;
    let mut save: Option<PathBuf> = None;
    let mut pak: Option<PathBuf> = None;
    let mut rumble = false;
    let mut trace = false;
    let mut ram = RDRAM_8MB;
    let mut quiet = false;
    let mut netplay_view: Option<usize> = None;
    let mut pif: Option<PathBuf> = None;
    let mut builtin_boot = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut value = || {
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| usage())
        };
        match a {
            "--frames" => frames = value().parse().unwrap_or_else(|_| usage()),
            "--cycles" => cycles = Some(value().parse().unwrap_or_else(|_| usage())),
            "--dump" => dump = Some(PathBuf::from(value())),
            "--dump-dir" => dump_dir = Some(PathBuf::from(value())),
            "--wav" => wav = Some(PathBuf::from(value())),
            "--save" => save = Some(PathBuf::from(value())),
            "--pak" => pak = Some(PathBuf::from(value())),
            "--rumble" => rumble = true,
            "--pif" => pif = Some(PathBuf::from(value())),
            "--builtin-boot" => builtin_boot = true,
            "--trace" => trace = true,
            "--4mb" => ram = RDRAM_4MB,
            "--quiet" => quiet = true,
            "--netplay-view" => {
                netplay_view = Some(value().parse().ok().filter(|p| (1..=4).contains(p)).unwrap_or_else(|| usage()))
            }
            "-h" | "--help" => usage(),
            _ if rom_path.is_none() && !a.starts_with("--") => rom_path = Some(PathBuf::from(a)),
            _ => usage(),
        }
        i += 1;
    }
    let Some(rom_path) = rom_path else { usage() };
    let data = std::fs::read(&rom_path).unwrap_or_else(|e| {
        eprintln!("can't read {}: {e}", rom_path.display());
        std::process::exit(1);
    });
    let boot = nus0::boot::choose_boot_rom(pif.as_deref(), builtin_boot).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    if !quiet && boot != nus0::boot::BootRom::Builtin {
        eprintln!("boot: {}", boot.describe());
    }
    let mut n64 = N64::with_boot(data, ram, &boot).unwrap_or_else(|e| {
        eprintln!("{}: {e}", rom_path.display());
        std::process::exit(1);
    });
    n64.cpu.trace = trace;
    if let Some(path) = &save {
        if let Ok(data) = std::fs::read(path) {
            n64.bus.load_save(&data);
        }
    }
    if let Some(path) = &pak {
        n64.bus.insert_pak(0, std::fs::read(path).ok().as_deref());
    }
    if rumble {
        n64.bus.insert_rumble_pak(0);
    }
    // A cartridge clock shows the computer's local time.
    if let (Some(rtc), Some(t)) = (n64.bus.pif.rtc.as_mut(), nus0::frontend::local_time_since_1900()) {
        *rtc = nus0::pif::Rtc::new(t);
    }
    // Netplay own view: everyone's controllers are plugged in, and a second
    // RDP draws this player's part of the screen big (see src/netplay.rs).
    let shadow = netplay_view.map(|p| {
        let Some(patch) = nus0::netplay::Patch::for_cart(&n64.cart) else {
            eprintln!("no netplay patch for {} [{}]", n64.cart.name, n64.cart.code);
            std::process::exit(1);
        };
        for pad in n64.bus.pif.pads.iter_mut() {
            pad.connected = true;
        }
        nus0::netplay::attach(&mut n64, patch, p - 1)
    });
    if wav.is_some() {
        n64.bus.ai.sink = Some(nus0::audio::AudioSink::new());
    }
    if !quiet {
        eprintln!(
            "{} [{}]  CIC {}{}  {:?}  entry {:08X}  RAM {} MB",
            n64.cart.name,
            n64.cart.code,
            n64.cart.cic.name(),
            if n64.cart.cic_known { "" } else { " (guessed)" },
            n64.cart.tv,
            n64.cart.entry_point(),
            ram >> 20
        );
    }
    let start = std::time::Instant::now();
    if let Some(c) = cycles {
        n64.run_cycles(c);
    } else {
        let script = nus0::netplay::PadScript::parse(&std::env::var("NUS0_PAD").unwrap_or_default())
            .unwrap_or_else(|e| {
                eprintln!("NUS0_PAD: {e}");
                std::process::exit(2);
            });
        if let Some(d) = &dump_dir {
            std::fs::create_dir_all(d).unwrap_or_else(|e| {
                eprintln!("can't make {}: {e}", d.display());
                std::process::exit(1);
            });
        }
        for f in 0..frames {
            // hold whatever the script says is held on this frame
            script.apply(f, &mut n64.bus.pif.pads);
            // A frame is about 1.56 million CPU cycles; if the VI is never set up, give up after 4x that.
            n64.run_frame(6_500_000);
            if let Some(d) = &dump_dir {
                let (w, h, rgb) = nus0::netplay::present(&n64, shadow.as_ref());
                if w > 0 && h > 0 {
                    let path = d.join(format!("frame_{f:05}.png"));
                    if let Err(e) = nus0::png::write_image(&path, w as usize, h as usize, &rgb) {
                        eprintln!("can't write {}: {e}", path.display());
                        std::process::exit(1);
                    }
                }
            }
        }
    }
    if !quiet {
        eprintln!(
            "ran {} frames, {} CPU cycles in {:.2}s; PC = {:016X}",
            n64.bus.vi.frames,
            n64.cpu.cycles,
            start.elapsed().as_secs_f64(),
            n64.cpu.pc
        );
    }
    if let Some(path) = &save {
        match n64.bus.save_data() {
            Some(data) => write_or_die(path, &data),
            None if !quiet => eprintln!("this cartridge has no save memory; {} not written", path.display()),
            None => {}
        }
    }
    if let (Some(path), Some(data)) = (&pak, n64.bus.pak_data(0)) {
        write_or_die(path, data);
    }
    if let Some(path) = &wav {
        let sink = n64.bus.ai.sink.take().unwrap_or_default();
        match sink.write_wav(path) {
            Ok((rate, frames)) => {
                if !quiet {
                    let st = nus0::audio::analyze(&sink.all_samples());
                    eprintln!(
                        "saved {:.2}s of sound ({frames} frames at {rate} Hz) to {}; peak {}, rms {:.0}, \
                         {} buffers, {} gap frames",
                        frames as f64 / rate as f64,
                        path.display(),
                        st.peak,
                        st.rms,
                        sink.boundaries.len(),
                        sink.gap_frames
                    );
                }
            }
            Err(e) => {
                eprintln!("can't write {}: {e}", path.display());
                std::process::exit(1);
            }
        }
    }
    if let Some(path) = dump {
        let (w, h, rgb) = nus0::netplay::present(&n64, shadow.as_ref());
        match nus0::png::write_image(&path, w as usize, h as usize, &rgb) {
            Ok(()) => {
                if !quiet {
                    eprintln!("saved {}x{} picture to {}", w, h, path.display());
                }
            }
            Err(e) => {
                eprintln!("can't write {}: {e}", path.display());
                std::process::exit(1);
            }
        }
    }
}

fn write_or_die(path: &std::path::Path, data: &[u8]) {
    if let Err(e) = std::fs::write(path, data) {
        eprintln!("can't write {}: {e}", path.display());
        std::process::exit(1);
    }
}
