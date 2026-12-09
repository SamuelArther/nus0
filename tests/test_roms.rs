//! Runs free test ROMs on the whole emulator, headless (no window, no sound).
//!
//! The ROMs are downloaded into tests/roms/ (not in git, see README). If a ROM
//! is missing, its test prints a note and passes, so a fresh checkout still builds.
//!
//! - n64-systemtest (thelemmy/nemu64-test): thousands of small checks that were
//!   all confirmed on a real N64. It prints its results over the ISViewer port.
//! - Dillon's n64-tests: one ROM per instruction; register r30 ends up as -1
//!   when every check passed (or the number of the first failed check).
//! - PeterLemon's CPUTest ROMs: they draw PASS/FAIL on screen. We compare our
//!   screen with the screenshot that comes with each ROM.
//! - Samuel's own carts (if present at ~/Games/N64): boot smoke tests only.
//!
//! Run with `cargo test --release --test test_roms -- --nocapture` to see the
//! counts. Each test has a MUST_PASS list: things we know work and must keep working.

use nus0::n64::{N64, RDRAM_8MB};
use nus0::png;
use std::path::{Path, PathBuf};

fn roms_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("roms")
}

fn load(path: &Path) -> Option<N64> {
    let data = std::fs::read(path).ok()?;
    let mut n64 = N64::new(data, RDRAM_8MB).ok()?;
    n64.bus.pi.isv_echo = false; // collect ISViewer text instead of printing it
    Some(n64)
}

fn run_frames(n64: &mut N64, frames: u64) {
    for _ in 0..frames {
        n64.run_frame(6_500_000);
    }
}

// ---------------------------------------------------------------------------
// n64-systemtest
// ---------------------------------------------------------------------------

/// Run n64-systemtest and return (failed, total, all the text it printed).
/// Returns None only if the ROM isn't there. If it never prints its summary
/// (it hung, or ran out of time), that's a failure, not a skip.
fn run_systemtest(path: &Path) -> Option<(u32, u32, String)> {
    let mut n64 = load(path)?;
    // The timing build takes about 1240 frames (20 emulated seconds); give it
    // plenty of room, and stop as soon as the summary is printed.
    for _ in 0..3000 {
        n64.run_frame(6_500_000);
        if n64.bus.pi.isv_text.windows(14).any(|w| w == b"Slowest tests:") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&n64.bus.pi.isv_text).into_owned();
    // The summary looks like "Base: Failed 5 of 4637 tests (99% success rate)".
    let skip = text.chars().count().saturating_sub(2000);
    let tail: String = text.chars().skip(skip).collect();
    let line = text
        .lines()
        .find(|l| l.contains("Failed ") && l.contains(" tests"))
        .unwrap_or_else(|| panic!("{} printed no summary; it ended with:\n{tail}", path.display()));
    let i = line.find("Failed ").unwrap();
    let nums: Vec<u32> = line[i..]
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|s| s.parse().ok())
        .collect();
    Some((nums[0], nums[1], text))
}

/// Names of the tests that failed, from the printed log.
fn failed_tests(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("Test '"))
        .filter_map(|l| l.split('\'').next())
        .map(|s| s.to_string())
        .collect();
    out.dedup();
    out
}

/// The n64-systemtest failures we accept (none left: the RDP and RSP pass too).
const SYSTEMTEST_ALLOWED_FAILURES: &[&str] = &[];

/// The "timing" build of n64-systemtest also measures how many cycles things take
/// (CPU pipeline stalls, FPU, caches, memory, RSP and RDP clocks). Every one of
/// them must pass too.
const SYSTEMTEST_TIMING_ALLOWED_FAILURES: &[&str] = &[];

/// Find "<label>: Failed X of Y tests" in the summary and return (X, Y).
fn summary_numbers(text: &str, label: &str) -> Option<(u32, u32)> {
    let line = text.lines().find(|l| l.contains(label) && l.contains("Failed "))?;
    let rest = &line[line.find(label)?..];
    let rest = &rest[rest.find("Failed ")?..];
    let nums: Vec<u32> = rest.split(|c: char| !c.is_ascii_digit()).filter_map(|s| s.parse().ok()).collect();
    Some((nums[0], nums[1]))
}

// Two builds of n64-systemtest are checked, each in a base and a timing version:
// - tests/roms/nemu64 and nemu64-timing: the older ROMs (built 2026-11-16).
// - tests/roms/nemu64-new and nemu64-new-timing: built from the newer source in
//   tests/roms/nemu64-src (`cargo run --release` and
//   `cargo run --release --features timing,cycle`, see that README).
// Both must pass. If the two ever expect different things, the NEWER ROM wins,
// because its numbers were measured again on a real N64 (for example an
// uncached RDRAM read averages 32.54 cycles there, 34.07 in the older ROM).

#[test]
fn n64_systemtest_timing() {
    check_systemtest_timing("nemu64-timing");
}

#[test]
fn n64_systemtest_timing_new() {
    check_systemtest_timing("nemu64-new-timing");
}

fn check_systemtest_timing(dir: &str) {
    let path = roms_dir().join(dir).join("n64-systemtest.z64");
    let Some((_, _, text)) = run_systemtest(&path) else {
        eprintln!("skipping n64-systemtest (timing): {} not found", path.display());
        return;
    };
    let fails = failed_tests(&text);
    for label in ["Base:", "Timing:", "Cycle:"] {
        if let Some((failed, total)) = summary_numbers(&text, label) {
            eprintln!("n64-systemtest ({dir}) {label} {} of {} passed", total - failed, total);
        }
    }
    for f in &fails {
        eprintln!("  failed: {f}");
    }
    let unexpected: Vec<&String> = fails
        .iter()
        .filter(|f| {
            !SYSTEMTEST_ALLOWED_FAILURES.contains(&f.as_str())
                && !SYSTEMTEST_TIMING_ALLOWED_FAILURES.contains(&f.as_str())
        })
        .collect();
    assert!(unexpected.is_empty(), "n64-systemtest timing tests that must pass failed: {unexpected:?}");
    let (_, timing_total) = summary_numbers(&text, "Timing:").expect("no Timing summary");
    assert!(timing_total >= 1600, "only {timing_total} timing tests ran");
    let (cycle_failed, _) = summary_numbers(&text, "Cycle:").expect("no Cycle summary");
    assert_eq!(cycle_failed, 0, "cycle-accurate tests failed");
}

#[test]
fn n64_systemtest() {
    check_systemtest("nemu64");
}

#[test]
fn n64_systemtest_new() {
    check_systemtest("nemu64-new");
}

fn check_systemtest(dir: &str) {
    let path = roms_dir().join(dir).join("n64-systemtest.z64");
    let Some((failed, total, text)) = run_systemtest(&path) else {
        eprintln!("skipping n64-systemtest: {} not found", path.display());
        return;
    };
    let fails = failed_tests(&text);
    eprintln!("n64-systemtest ({dir}): {} of {} passed", total - failed, total);
    for f in &fails {
        eprintln!("  failed: {f}");
    }
    let unexpected: Vec<&String> =
        fails.iter().filter(|f| !SYSTEMTEST_ALLOWED_FAILURES.contains(&f.as_str())).collect();
    assert!(unexpected.is_empty(), "n64-systemtest tests that must pass failed: {unexpected:?}");
    assert!(total >= 4600, "n64-systemtest ran only {total} tests");
}

// ---------------------------------------------------------------------------
// Dillon's n64-tests
// ---------------------------------------------------------------------------

/// Every one of Dillon's ROMs must pass.
const DILLON_MUST_PASS: &[&str] = &[
    "addiu", "addu", "and", "andi", "basic", "daddiu", "dsll", "dsll32", "dsllv", "dsra32", "nor",
    "or", "ori", "sll", "sllv", "slt", "slti", "sltiu", "sltu", "sra", "srav", "srl", "srlv",
    "subu", "xor", "xori",
];

#[test]
fn dillon_n64_tests() {
    let dir = roms_dir().join("dillon");
    let mut passed = 0;
    let mut failed = Vec::new();
    let mut found = 0;
    for name in DILLON_MUST_PASS {
        let Some(mut n64) = load(&dir.join(format!("{name}.z64"))) else { continue };
        found += 1;
        // First the ROM copies itself into RAM with one big (2 MB) PI DMA, which
        // takes about 30 million cycles. Then r30 says how the checks went.
        for _ in 0..200 {
            n64.run_cycles(1_000_000);
            if n64.cpu.gpr[30] != 0 {
                break;
            }
        }
        let r30 = n64.cpu.gpr[30] as i64;
        if r30 == -1 {
            passed += 1;
        } else {
            failed.push(format!("{name} (r30 = {r30})"));
        }
    }
    if found == 0 {
        eprintln!("skipping Dillon's tests: none found in {}", dir.display());
        return;
    }
    eprintln!("Dillon n64-tests: {passed} of {found} passed");
    assert!(failed.is_empty(), "failed: {failed:?}");
}

// ---------------------------------------------------------------------------
// PeterLemon's CPUTest ROMs
// ---------------------------------------------------------------------------

fn find_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            find_files(&p, ext, out);
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)) {
            out.push(p);
        }
    }
}

/// Run one PeterLemon ROM and count how many pixels differ from its screenshot.
/// Returns None if there is no screenshot to compare with.
fn peterlemon_diff(rom: &Path, rel: &str) -> Option<(usize, usize)> {
    let dir = rom.parent()?;
    let mut pngs = Vec::new();
    find_files(dir, "png", &mut pngs);
    pngs.retain(|p| p.parent() == Some(dir));
    pngs.sort();
    // Use the screenshots named after the ROM ("X.png", or "X - something.png"
    // when there are several); otherwise the first one in its folder.
    let stem = rom.file_stem()?.to_string_lossy().to_string();
    let mut picks: Vec<&PathBuf> = pngs
        .iter()
        .filter(|p| {
            let s = p.file_stem().unwrap().to_string_lossy();
            s == stem || s.starts_with(&format!("{stem} - "))
        })
        .collect();
    if picks.is_empty() {
        picks.extend(pngs.first());
    }
    let frames = PETERLEMON_SLOW.iter().find(|(r, _)| *r == rel).map_or(30, |(_, f)| *f);
    let mut n64 = load(rom)?;
    run_frames(&mut n64, frames);
    let (w, h, rgb) = n64.bus.vi.framebuffer_rgb(&n64.bus.rdram);
    let (w, h) = (w as usize, h as usize);
    let extra_line = PETERLEMON_CAPTURE_EXTRA_LINE.iter().find(|(r, _)| *r == rel).map(|(_, y)| *y);
    let skip: Vec<(usize, usize, usize, usize)> =
        PETERLEMON_VARIES.iter().filter(|v| v.rom == rel).flat_map(|v| v.rects.iter().copied()).collect::<Vec<_>>();
    // The best match against any of its screenshots counts.
    picks
        .iter()
        .filter_map(|pick| {
            let reference = png::read_png(pick).ok()?;
            Some(screen_diff(w, h, &rgb, &reference, &skip, extra_line))
        })
        .min()
}

/// How many pixels differ between our picture and a screenshot.
fn screen_diff(
    w: usize,
    h: usize,
    rgb: &[u8],
    reference: &png::Image,
    skip: &[(usize, usize, usize, usize)],
    extra_line: Option<usize>,
) -> (usize, usize) {
    let (rw, rh) = (reference.width, reference.height);
    let total = rw * rh;
    // The screenshots are of the TV picture: a 240-line picture may be shown
    // doubled to 480 lines, and the VI shows a few lines less than the
    // screenshot (e.g. 237 of 240). Compare the part both have.
    let fx = ((rw + w / 2) / w.max(1)).max(1);
    let fy = ((rh + h / 2) / h.max(1)).max(1);
    if w * fx != rw || h * fy > rh || h * fy + 8 * fy < rh {
        return (total, total);
    }
    let mut diff = 0;
    for y in 0..h * fy {
        // A capture with an extra TV line: skip it, and look one line up below it.
        let oy = match extra_line {
            Some(e) if y == e => continue,
            Some(e) if y > e => y - 1,
            _ => y,
        };
        for x in 0..rw {
            if skip.iter().any(|&(sx, sy, sw, sh)| x >= sx && x < sx + sw && y >= sy && y < sy + sh) {
                continue;
            }
            let a = &rgb[((oy / fy) * w + x / fx) * 3..][..3];
            let b = &reference.rgb[(y * rw + x) * 3..][..3];
            // Allow tiny colour differences (5-bit to 8-bit colour conversion).
            if a.iter().zip(b).any(|(p, q)| p.abs_diff(*q) > 8) {
                diff += 1;
            }
        }
    }
    (diff, total)
}

/// Screens that only show their final picture after a few seconds (they wait
/// for Count to reach Compare several times, about 0.36 s each): (ROM, frames).
const PETERLEMON_SLOW: &[(&str, u64)] = &[
    ("CP0/COP0Cause/COP0Cause.N64", 120),
    ("Exceptions/Compare/ExceptionCompareDisabled.n64", 160),
    ("Exceptions/Compare/ExceptionCompareRegisters.n64", 60),
    ("Exceptions/VIIntr/ExceptionVIIntrDisabled.n64", 160),
];

/// A part of a screenshot that real consoles don't agree on.
struct Varies {
    rom: &'static str,
    /// (x, y, width, height) in screenshot pixels: these pixels aren't compared.
    rects: &'static [(usize, usize, usize, usize)],
}

/// Parts of screenshots that show power-on junk or a free-running counter.
/// Every one is PROVEN to differ between real consoles (or between two boots of
/// the same console): another hardware screenshot in the same test set shows a
/// different value in the same register at the same point. Everything else on
/// these screens must still match exactly.
///
/// Text rows are 8 pixels tall (row N starts at y = 8 * N). In the Exceptions
/// screens the "before" column starts at x = 112, "during" at 188, "after" at
/// 264, each 8 characters (64 pixels) wide.
const PETERLEMON_VARIES: &[Varies] = &[
    // The register dump loops forever, so the screenshot catches Random and
    // Count at whatever moment it was taken: the two hardware screenshots show
    // Random 15 vs 17 and Count 0C194129 vs 20AB0C65. EntryLo1 is power-on junk
    // (19BEFF2F here, but 19BEFF3F / 1BBEFFBF / 3BFFFFFF / 19BEFFBF in the TLB
    // screenshots), and so is Cause's exception code (78 here, 7C / 74 / 3C in
    // the Exceptions screenshots).
    Varies { rom: "CP0/COP0Register/COP0Register.N64", rects: &[(16, 24, 64, 8), (16, 40, 64, 8), (16, 88, 64, 8), (16, 120, 64, 8)] },
    // TLB screens: the "before" Cause, EntryHi (and the ASID it keeps during
    // and after) and both EntryLo registers are power-on junk. The six hardware
    // screenshots show: Cause 30000074 / B000007C / B0000074 / B000007C /
    // B000007C / B000003C; EntryHi DEF5E0AB / FFF7E0BF / DEF5E0AB / DEF1E0AB /
    // FEF5E0AB / FEF5E0AB; EntryLo0 01FBFFE3 / 15FFFFF7 / 01FBFFE3 / 05FBFFE3 /
    // 15FFFFE3 / 01FBFFE3; EntryLo1 19BEFF3F / 3BFFFFFF / 19BEFF3F / 19BEFF3F /
    // 1BBEFFBF / 19BEFFBF.
    Varies { rom: "Exceptions/TLB/ExceptionTLBReadMiss.n64", rects: TLB_JUNK },
    Varies { rom: "Exceptions/TLB/ExceptionTLBReadMissDelay.n64", rects: TLB_JUNK },
    Varies { rom: "Exceptions/TLB/ExceptionTLBReadMissNested.n64", rects: TLB_JUNK },
    Varies { rom: "Exceptions/TLB/ExceptionTLBReadMissNestedDelay.n64", rects: TLB_JUNK },
    Varies { rom: "Exceptions/TLB/ExceptionTLBWriteMiss.n64", rects: TLB_JUNK },
    Varies { rom: "Exceptions/TLB/ExceptionTLBWriteMissDelay.n64", rects: TLB_JUNK },
    // Two things in this screenshot can't come from this ROM on any console:
    // - "1->0 15b" (y = 140, 640x480 screenshot): it shows the same 28 bytes as
    //   the "2->0" row with a green PASS, but this ROM only prints PASS for the
    //   hash of the "0->0" bytes (0x39CF16; the 2->0 bytes hash to 0x785CE5).
    //   So the screenshot was taken with a different build or a different cart.
    //   n64-systemtest (passing on hardware) shows PI_CART_ADDR drops bit 0,
    //   so a DMA from ...101 reads from ...100: the 0->0 bytes, which we show.
    // - The first PI_DRAM_ADDR on the "double write" line (y = 180) reads
    //   80024408, but the PASS next to it needs the very same register, read
    //   again a moment later with no PI activity between, to be 00024408. So
    //   that first character was a one-off glitch on that console.
    Varies { rom: "DMAAlignment-PI-cart/DMAAlignment-PI-ROM-FROM.N64", rects: &[(104, 140, 448, 16), (10, 180, 8, 16)] },
    // Cause is power-on junk here too: this console booted with Cause = 0
    // (CE = 0), while the COP0Cause screenshot needs CE = 3 to print PASS and
    // the Exceptions screenshots show B000007C. Only the junk characters are
    // skipped (the first, and the last two); the interrupt bits are compared.
    Varies {
        rom: "Exceptions/VIIntr/ExceptionVIIntrDisabled.n64",
        rects: &[(200, 48, 8, 8), (248, 48, 16, 8), (160, 80, 8, 8), (208, 80, 16, 8), (240, 80, 8, 8), (288, 80, 16, 8), (200, 112, 8, 8), (248, 112, 16, 8)],
    },
    // This screenshot was taken from a different build of the ROM: it shows
    // Cause 0000000C with "PASS" during and after the exception, but this ROM
    // only prints PASS when it reads 8000000C (the store is in a branch delay
    // slot, so BD must be set, as in ExceptionTLBReadMissDelay's screenshot).
    Varies { rom: "Exceptions/TLB/ExceptionTLBWriteMissDelay.n64", rects: &[(188, 80, 140, 8)] },
    // BadVAddr (and Context, made from it) left over from power-on: FDFFFFFF
    // here, FFFFFFFF in the other Syscall and in the TLB/CP0 screenshots.
    // A syscall doesn't change either register, so all three columns show it.
    Varies { rom: "Exceptions/Syscall/ExceptionSyscallDelay2.n64", rects: &[(112, 112, 216, 8), (112, 128, 216, 8)] },
    // Same junk in the "before" column: FDFFFFFD / 007EFFF0 here, FFFFFFFF /
    // 007FFFF0 in ExceptionUnalignedDelay's screenshot.
    Varies { rom: "Exceptions/Unaligned/ExceptionUnaligned.n64", rects: &[(112, 112, 64, 8), (112, 128, 64, 8)] },
];

/// Screenshots whose capture has one extra (blank) TV line at this y: below it,
/// everything sits one line lower than in the framebuffer.
/// Proof it's the capture, not the console: CPUSW and CPUSD use exactly the
/// same video mode (640x480 interlaced, same VI registers) and draw text on
/// exactly the same framebuffer line (y = 40), and their screenshots show that
/// text on line 40, like our framebuffer does. In the SB and SH screenshots the
/// same line appears at 41, while all lines above it are where they should be.
const PETERLEMON_CAPTURE_EXTRA_LINE: &[(&str, usize)] =
    &[("CPU/LOADSTORE/SB/CPUSB.N64", 40), ("CPU/LOADSTORE/SH/CPUSH.N64", 40)];

/// The TLB screens' junk cells (see PETERLEMON_VARIES).
const TLB_JUNK: &[(usize, usize, usize, usize)] =
    &[(112, 80, 64, 8), (112, 144, 64, 8), (236, 144, 16, 8), (312, 144, 16, 8), (112, 160, 216, 8), (112, 176, 216, 8)];

/// PeterLemon ROMs still being worked on (TODO: this list must end up empty).
/// ExceptionCompareDisabled: runs 1, 4 and 5 match hardware (0x1B, 0x52, 0x45 Count
/// ticks); runs 2 and 3 show 0x05 / 0x1B where hardware shows 0x04 / 0x1F. Those two
/// depend on where a 6-instruction polling loop is when the timer fires, which
/// depends on the exact time of hundreds of RDRAM accesses before it (refresh stalls,
/// write timing) that we don't know exactly yet.
///
/// Checked 2026-12-09: no emulator (ares, gopher64, simple64, cen64, Dillonb's n64,
/// N63.5, kestrel64, neser) says anywhere (READMEs, issues, test-result tables)
/// that it matches this screen exactly. N63.5 lists it as failing; kestrel64's own
/// table gives it 99.86% of pixels; neser only counts the PASS words. A full RDRAM
/// model (open row per bank, refresh at every scanline, timed writes) did not fix it
/// either, and it disagreed with runs 4 and 5. To get it right we need hardware
/// measurements of RDRAM timing that nobody has published yet.
const PETERLEMON_KNOWN_DIFFERENT: &[&str] = &["Exceptions/Compare/ExceptionCompareDisabled.n64"];

#[test]
fn peterlemon_cputest() {
    let base = roms_dir().join("peterlemon").join("CPUTest");
    let mut roms = Vec::new();
    find_files(&base, "n64", &mut roms);
    if roms.is_empty() {
        eprintln!("skipping PeterLemon CPUTest: no ROMs in {}", base.display());
        return;
    }
    roms.sort();
    let (mut matched, mut compared) = (0, 0);
    let mut bad = Vec::new();
    for rom in &roms {
        let rel = rom.strip_prefix(&base).unwrap().to_string_lossy().replace('\\', "/");
        let Some((diff, total)) = peterlemon_diff(rom, &rel) else { continue };
        compared += 1;
        if diff == 0 {
            matched += 1;
        } else {
            eprintln!("  differs: {rel} ({diff} of {total} pixels)");
            if !PETERLEMON_KNOWN_DIFFERENT.contains(&rel.as_str()) {
                bad.push(rel);
            }
        }
    }
    eprintln!("PeterLemon CPUTest: {matched} of {compared} screens match the reference exactly");
    assert!(bad.is_empty(), "these must match their screenshot: {bad:?}");
    assert!(compared < 100 || matched >= 89, "only {matched} screens matched");
}

// ---------------------------------------------------------------------------
// Samuel's own carts: boot smoke tests (skipped if the files aren't there)
// ---------------------------------------------------------------------------

fn cart_path(name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let p = PathBuf::from(home).join("Games").join("N64").join(name);
    p.exists().then_some(p)
}

/// Boot a cart and check: the CIC was recognised, IPL3 ran and jumped to the
/// game's entry point, and the game set up the VI.
fn cart_smoke(file: &str, cic: &str) {
    let Some(path) = cart_path(file) else {
        eprintln!("skipping {file}: not found");
        return;
    };
    let mut n64 = load(&path).unwrap();
    assert_eq!(n64.cart.cic.name(), cic, "{file}: CIC");
    assert!(n64.cart.cic_known, "{file}: CIC should be recognised, not guessed");
    let entry = n64.cart.entry_point() as u64;
    let mut reached = false;
    // IPL3 copies the first 1 MB of the game and checksums it: tens of millions of steps.
    for _ in 0..200_000_000u64 {
        n64.step();
        if n64.cpu.pc & 0xFFFF_FFFF == entry & 0xFFFF_FFFF {
            reached = true;
            break;
        }
    }
    assert!(reached, "{file}: never reached the entry point {entry:08X}");
    run_frames(&mut n64, 60);
    let vi = &n64.bus.vi;
    eprintln!(
        "{file}: entry {entry:08X} reached; after 60 frames VI ctrl {:08X} origin {:08X} width {} \
         h_video {:08X} v_video {:08X} x_scale {:08X} y_scale {:08X}; PC {:08X}",
        vi.ctrl, vi.origin, vi.width, vi.h_video, vi.v_video, vi.x_scale, vi.y_scale, n64.cpu.pc as u32
    );
    assert!(n64.bus.vi.ctrl & 3 != 0, "{file}: VI was never switched on");
    assert!(n64.bus.vi.origin != 0, "{file}: no framebuffer address set");
}

#[test]
fn cart_super_mario_64() {
    cart_smoke("Super Mario 64 (NA).z64", "6102/7101");
}

#[test]
fn cart_goldeneye() {
    cart_smoke("GoldenEye 007 (NA).z64", "6102/7101");
}

#[test]
fn cart_perfect_dark() {
    cart_smoke("Perfect Dark (NA, Rev 1).z64", "6105/7105");
}
