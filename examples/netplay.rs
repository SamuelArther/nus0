//! Netplay test harness: runs a game with controllers plugged in and a
//! scripted input for each port, and saves pictures along the way.
//!
//!   cargo run --release --example netplay -- <rom> [--frames N] [--every K] [--out DIR]
//!         [--view P] [--log-frame F] [--ram-at F] [--hash] [--players N]
//!
//!   NUS0_PADS="start@300,2:a@400-405,4:sdown@500-510"
//!       like NUS0_PAD, but "2:" in front means controller port 2 (default port 1).
//!   --view P      also run the own-view renderer for player P (1-4) and save its picture
//!   --log-frame F print every RDP command of frames F to F+7 (stderr)
//!   --ram-at F    save RDRAM to DIR/ram_F.bin at frame F (repeatable)
//!   --hash        print a hash of the whole machine state every frame
//!   --players N   plug in controllers 1 to N only (default 4)

use nus0::n64::{N64, RDRAM_8MB};
use nus0::netplay::{self, PadScript};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut rom = None;
    let mut frames = 600u64;
    let mut every = 0u64;
    let mut out = PathBuf::from(".");
    let mut view: Option<usize> = None;
    let mut log_frame: Option<u64> = None;
    let mut ram_at: Vec<u64> = Vec::new();
    let mut hash = false;
    let mut players = 4usize;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].clone();
        let mut val = || {
            i += 1;
            args[i].clone()
        };
        match a.as_str() {
            "--frames" => frames = val().parse().unwrap(),
            "--every" => every = val().parse().unwrap(),
            "--out" => out = PathBuf::from(val()),
            "--view" => view = Some(val().parse().unwrap()),
            "--log-frame" => log_frame = Some(val().parse().unwrap()),
            "--ram-at" => ram_at.push(val().parse().unwrap()),
            "--hash" => hash = true,
            "--players" => players = val().parse().unwrap(),
            _ => rom = Some(PathBuf::from(&a)),
        }
        i += 1;
    }
    let rom = rom.expect("usage: netplay <rom> ...");
    std::fs::create_dir_all(&out).unwrap();
    let script = PadScript::parse(&std::env::var("NUS0_PADS").unwrap_or_default()).unwrap_or_else(|e| {
        eprintln!("NUS0_PADS: {e}");
        std::process::exit(2);
    });
    let mut n64 = N64::new(std::fs::read(&rom).unwrap(), RDRAM_8MB).unwrap();
    for p in n64.bus.pif.pads.iter_mut().take(players) {
        p.connected = true;
    }
    let shadow = view.map(|p| {
        let patch = netplay::Patch::for_cart(&n64.cart).expect("no netplay patch for this game");
        netplay::attach(&mut n64, patch, p - 1)
    });
    let t0 = std::time::Instant::now();
    for f in 0..frames {
        script.apply(f, &mut n64.bus.pif.pads);
        n64.bus.rdp.log = log_frame.is_some_and(|l| f >= l && f < l + 8);
        n64.run_frame(6_500_000);
        if hash {
            println!("{f} {:016X}", netplay::state_hash(&n64));
        }
        if ram_at.contains(&f) {
            std::fs::write(out.join(format!("ram_{f:05}.bin")), &n64.bus.rdram).unwrap();
        }
        if every > 0 && f % every == 0 || f + 1 == frames {
            let (w, h, rgb) = n64.bus.vi.framebuffer_rgb(&n64.bus.rdram);
            nus0::png::write_image(&out.join(format!("f{f:05}.png")), w as usize, h as usize, &rgb).unwrap();
            if let Some(s) = &shadow {
                if let Some((w, h, rgb)) = s.lock().unwrap().picture(&n64.bus.vi) {
                    nus0::png::write_image(&out.join(format!("f{f:05}_p{}.png", view.unwrap())), w, h, &rgb).unwrap();
                }
            }
        }
    }
    eprintln!("{} frames in {:.1}s", frames, t0.elapsed().as_secs_f64());
}
