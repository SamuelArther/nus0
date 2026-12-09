//! Booting: the built-in (clean-room) boot is the fallback, a genuine pifdata.bin is used
//! when there is one, and the genuine path really starts the CPU at the reset vector
//! inside the boot ROM.
//!
//! NUS0 never has Nintendo's boot ROM, so the "genuine" path is tested with a tiny boot
//! ROM of our own (a few hand-assembled MIPS instructions, below) in its place.

use nus0::boot::{choose_boot_rom_from, keep_a_copy, BootRom, PIF_ROM_SIZE};
use nus0::n64::{N64, RDRAM_8MB};
use std::path::{Path, PathBuf};

fn test_cart() -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/roms/nemu64/n64-systemtest.z64");
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e} (see README: Testing)", p.display()))
}

/// A fresh empty folder for one test.
fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nus0-boot-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Our stand-in boot ROM. At 0xBFC0_0000 it:
///   stores 0x12345678 at RDRAM 0x100       (proves it ran)
///   copies PIF RAM 0x24 to RDRAM 0x104     (the boot word the PIF left for it)
///   writes 0x10 to the PIF command byte    (ROM lockout)
///   reads its own first word into 0x108    (must be 0 now: locked away)
///   loops forever
fn stand_in_boot_rom() -> Vec<u8> {
    let code: [u32; 13] = [
        0x3C08_A000, // lui   t0, 0xA000
        0x3C09_1234, // lui   t1, 0x1234
        0x3529_5678, // ori   t1, t1, 0x5678
        0xAD09_0100, // sw    t1, 0x100(t0)
        0x3C0A_BFC0, // lui   t2, 0xBFC0
        0x8D4B_07E4, // lw    t3, 0x7E4(t2)    PIF RAM 0x24
        0xAD0B_0104, // sw    t3, 0x104(t0)
        0x240C_0010, // addiu t4, zero, 0x10
        0xAD4C_07FC, // sw    t4, 0x7FC(t2)    PIF RAM 0x3C..0x3F: command 0x10
        0x8D4D_0000, // lw    t5, 0(t2)        the boot ROM's first word
        0xAD0D_0108, // sw    t5, 0x108(t0)
        0x1000_FFFF, // b     .  (forever)
        0x0000_0000, // nop
    ];
    let mut rom = vec![0u8; 0x800]; // a 2048-byte dump (ROM + PIF RAM), like most
    for (i, w) in code.iter().enumerate() {
        rom[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
    }
    rom
}

fn word(n64: &N64, a: usize) -> u32 {
    u32::from_be_bytes(n64.bus.rdram[a..a + 4].try_into().unwrap())
}

#[test]
fn genuine_boot_rom_runs_from_the_reset_vector() {
    let dir = temp_dir("genuine");
    let pif = dir.join("pifdata.bin");
    std::fs::write(&pif, stand_in_boot_rom()).unwrap();
    let boot = choose_boot_rom_from(Some(&pif), false, None, None).unwrap();
    let BootRom::Genuine { data, .. } = &boot else { panic!("{boot:?}") };
    assert_eq!(data.len(), PIF_ROM_SIZE);

    let mut n64 = N64::with_boot(test_cart(), RDRAM_8MB, &boot).unwrap();
    assert_eq!(n64.cpu.pc, 0xFFFF_FFFF_BFC0_0000, "the CPU starts at the reset vector");
    n64.run_cycles(20_000);
    assert_eq!(word(&n64, 0x100), 0x1234_5678, "the boot ROM ran");
    // n64-systemtest passes as a 6102: seed 0x3F, flags 0x02
    assert_eq!(word(&n64, 0x104), 0x0002_3F3F, "PIF RAM 0x24 holds the CIC boot word");
    assert!(n64.bus.pif.rom_locked);
    assert_eq!(word(&n64, 0x108), 0, "after ROM lockout the boot ROM reads as 0");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn which_boot_is_chosen() {
    let dir = temp_dir("choose");
    let good = dir.join("good.bin");
    std::fs::write(&good, stand_in_boot_rom()).unwrap();
    let short = dir.join("short.bin");
    std::fs::write(&short, [0u8; 100]).unwrap();
    let home_with = temp_dir("home-with");
    std::fs::write(home_with.join("pifdata.bin"), stand_in_boot_rom()).unwrap();
    let home_bad = temp_dir("home-bad");
    std::fs::write(home_bad.join("pifdata.bin"), [0u8; 5]).unwrap();
    let home_empty = temp_dir("home-empty");
    let genuine = |b: &BootRom| matches!(b, BootRom::Genuine { .. });

    // nothing anywhere: the built-in boot (the fallback)
    assert_eq!(choose_boot_rom_from(None, false, None, Some(&home_empty)).unwrap(), BootRom::Builtin);
    assert_eq!(choose_boot_rom_from(None, false, None, None).unwrap(), BootRom::Builtin);
    // ~/.nus0/pifdata.bin is used when it's there (genuine is the default)...
    assert!(genuine(&choose_boot_rom_from(None, false, None, Some(&home_with)).unwrap()));
    // ...unless --builtin-boot says otherwise
    assert_eq!(choose_boot_rom_from(Some(&good), true, Some(&good), Some(&home_with)).unwrap(), BootRom::Builtin);
    // NUS0_PIF and --pif win over ~/.nus0
    let BootRom::Genuine { path, .. } = choose_boot_rom_from(None, false, Some(&good), Some(&home_empty)).unwrap() else { panic!() };
    assert_eq!(path, good);
    let BootRom::Genuine { path, .. } = choose_boot_rom_from(Some(&good), false, Some(&short), None).unwrap() else { panic!() };
    assert_eq!(path, good);
    // a file you named that isn't a boot ROM is an error...
    assert!(choose_boot_rom_from(Some(&short), false, None, None).is_err());
    assert!(choose_boot_rom_from(Some(&dir.join("missing.bin")), false, None, None).is_err());
    // ...but a broken ~/.nus0/pifdata.bin just falls back to the built-in boot
    assert_eq!(choose_boot_rom_from(None, false, None, Some(&home_bad)).unwrap(), BootRom::Builtin);
    for d in [dir, home_with, home_bad, home_empty] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A boot ROM you give with --pif (or NUS0_PIF) is copied to ~/.nus0/pifdata.bin once,
/// and found there from then on, even after the original is gone.
#[test]
fn a_boot_rom_you_give_is_kept() {
    let dir = temp_dir("give");
    let home = temp_dir("give-home").join(".nus0"); // not made yet
    let good = dir.join("my dump.bin");
    std::fs::write(&good, stand_in_boot_rom()).unwrap();
    let copy = home.join("pifdata.bin");

    // the first time it's copied (the folder is made too), and the original stays
    assert!(matches!(choose_boot_rom_from(Some(&good), false, None, Some(&home)).unwrap(), BootRom::Genuine { .. }));
    assert_eq!(std::fs::read(&copy).unwrap(), stand_in_boot_rom());
    assert!(good.exists(), "the original is never moved");
    // again (or the copy itself): nothing to do
    assert_eq!(keep_a_copy(&good, &home).unwrap(), None);
    assert_eq!(keep_a_copy(&copy, &home).unwrap(), None);
    assert!(!home.join("pifdata.previous.bin").exists());
    // the original deleted: still found, with no flag
    std::fs::remove_file(&good).unwrap();
    let BootRom::Genuine { path, data } = choose_boot_rom_from(None, false, None, Some(&home)).unwrap() else { panic!() };
    assert_eq!((path, data.len()), (copy.clone(), PIF_ROM_SIZE));
    // a different one (2048 bytes, with PIF RAM after it) takes its place; the old one is kept
    let other = dir.join("other.bin");
    let mut other_rom = stand_in_boot_rom();
    other_rom[0] ^= 1;
    other_rom.resize(0x800, 0);
    std::fs::write(&other, &other_rom).unwrap();
    assert_eq!(keep_a_copy(&other, &home).unwrap(), Some(copy.clone()));
    assert_eq!(std::fs::read(&copy).unwrap(), other_rom);
    assert_eq!(std::fs::read(home.join("pifdata.previous.bin")).unwrap(), stand_in_boot_rom());
    // a wrong-size file is refused and nothing is copied
    let empty_home = temp_dir("give-empty");
    let wrong = dir.join("wrong.bin");
    std::fs::write(&wrong, [0u8; 1000]).unwrap();
    assert!(choose_boot_rom_from(Some(&wrong), false, None, Some(&empty_home)).is_err());
    assert!(keep_a_copy(&wrong, &empty_home).is_err());
    assert!(!empty_home.join("pifdata.bin").exists());
    for d in [dir, home.parent().unwrap().to_path_buf(), empty_home] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// The built-in boot hands over to the cartridge's IPL3 in the documented state, and IPL3
/// copies the game into RDRAM and jumps to it.
#[test]
fn builtin_boot_reaches_the_game() {
    let mut n64 = N64::with_boot(test_cart(), RDRAM_8MB, &BootRom::Builtin).unwrap();
    assert_eq!(n64.cpu.pc, 0xFFFF_FFFF_A400_0040, "IPL3 starts in the RSP's DMEM");
    assert_eq!(n64.cpu.gpr[22], 0x3F, "s6 = the CIC seed");
    assert_eq!(n64.cpu.gpr[29], 0xFFFF_FFFF_A400_1FF0, "sp = top of IMEM");
    assert!(n64.bus.pif.rom.is_empty(), "no boot ROM in the built-in boot");
    assert_eq!(&n64.bus.pif.ram[0x24..0x28], &[0x00, 0x02, 0x3F, 0x3F]);
    // IPL3 copies the game to RDRAM and jumps to its entry point: run until the CPU is there
    let entry = n64.cart.entry_point() as u64 | 0xFFFF_FFFF_0000_0000;
    let mut reached = false;
    for _ in 0..40_000_000 {
        n64.step();
        if n64.cpu.pc == entry {
            reached = true;
            break;
        }
    }
    assert!(reached, "IPL3 never jumped to the game's entry point {entry:X}");
    // what's at the entry point is the game's code, copied from the ROM (after IPL3)
    let at = (entry & 0x7F_FFFF) as usize;
    let code = &n64.bus.rdram[at..at + 64];
    assert!(code.iter().any(|&b| b != 0));
    assert!(n64.cart.rom[0x1000..].windows(64).any(|w| w == code), "the code at the entry point isn't from the ROM");
}
