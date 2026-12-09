//! Booting: getting from power-on to the cartridge's own boot code (IPL3).
//!
//! There are two ways, and `choose_boot_rom` picks one:
//!
//! 1. GENUINE (the default when you have one): your own console's PIF boot ROM, dumped
//!    to a file (`pifdata.bin`: `--pif FILE`, or NUS0_PIF, or ~/.nus0/pifdata.bin). The
//!    CPU starts at the reset vector 0xBFC0_0000 and runs it, exactly like a console.
//!    NUS0 never comes with that file (it's Nintendo's code) and never looks inside it.
//!    One given with `--pif` or NUS0_PIF is copied to ~/.nus0/pifdata.bin (`keep_a_copy`).
//! 2. BUILT-IN (the fallback, and what every test uses): `hle_pif_boot` below. It's a
//!    clean-room replacement written only from public documentation (n64brew's "PIF-NUS"
//!    and "Initial Program Load" pages, the CIC seed table, and libdragon's documented
//!    IPL3 entry contract). No Nintendo code was looked at or copied: it doesn't run any
//!    boot ROM code at all, it just leaves the machine in the documented state.
//!    `--builtin-boot` forces it even when a pifdata.bin is there.
//!
//! The built-in boot ("HLE" = high-level emulation):
//!
//! On a real N64, power-on runs code inside the PIF chip (IPL1 and IPL2). That
//! code belongs to Nintendo, so we don't use it. Instead we leave the machine in
//! the same state IPL2 leaves it in, and start running the cartridge's own boot
//! code (IPL3, bytes 0x40-0xFFF of the ROM) from the RSP's DMEM at 0xA400_0040,
//! exactly where IPL2 would jump. IPL3 then does the rest, just like on a console.
//!
//! What IPL1+IPL2 leave behind (n64brew: Initial Program Load, PIF-NUS; and the
//! IPL3 register contract documented by libdragon's open-source IPL3):
//! - Status = 0x2410_00E0, Config = 0x0006_E463 and other COP0 leftovers (see below)
//! - s3 = ROM type (0 = cartridge), s4 = TV type (0 PAL, 1 NTSC, 2 MPAL),
//!   s5 = reset type (0 = power on), s6 = the CIC seed, s7 = version
//! - sp = 0xA400_1FF0 (top of IMEM), t3 = 0xA400_0040 (IPL3's address)
//! - DMEM holds the first 0x1000 bytes of the ROM
//! - PI domain 1 timing set from the first 4 bytes of the ROM header
//!
//! RDRAM setup: the real IPL3 measures and configures the RDRAM chips itself,
//! which needs an electrical model of RDRAM we don't have. Like the libdragon
//! docs suggest for emulators, we mark RDRAM as already set up (RI_SELECT != 0),
//! so IPL3 takes its "warm boot" path and finds the memory size by testing RAM.
//! We also store the memory size at 0x8000_0318 (0x8000_03F0 for CIC 6105),
//! where IPL3 would leave it for the game.

use crate::cart::{Cart, Cic};
use crate::cpu::Cpu;
use crate::bus::Bus;
use std::path::{Path, PathBuf};

/// How the console boots (see the top of this file).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootRom {
    /// NUS0's own clean-room boot (`hle_pif_boot`).
    Builtin,
    /// A genuine PIF boot ROM from a file: its first 0x7C0 bytes (IPL1 + IPL2).
    Genuine { data: Vec<u8>, path: PathBuf },
}

/// The PIF boot ROM is 0x7C0 bytes; dumps are that, or 0x800 with the 64 bytes of
/// PIF RAM after it.
pub const PIF_ROM_SIZE: usize = 0x7C0;

impl BootRom {
    pub fn describe(&self) -> String {
        match self {
            BootRom::Builtin => "NUS0's built-in boot (clean-room; no pifdata.bin found)".into(),
            BootRom::Genuine { path, .. } => format!("genuine PIF boot ROM from {}", path.display()),
        }
    }
}

/// Read a pifdata.bin and check that it's the right size.
pub fn load_pif_rom(path: &Path) -> Result<Vec<u8>, String> {
    let data = std::fs::read(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    if data.len() != PIF_ROM_SIZE && data.len() != 0x800 {
        return Err(format!("{} is {} bytes; a PIF boot ROM dump is {} or 2048", path.display(), data.len(), PIF_ROM_SIZE));
    }
    Ok(data[..PIF_ROM_SIZE].to_vec())
}

/// Where a genuine boot ROM would be, in order: `--pif FILE`, NUS0_PIF, ~/.nus0/pifdata.bin.
/// `--builtin-boot` (`force_builtin`) skips them all. A file you named that can't be used
/// is an error; a bad ~/.nus0/pifdata.bin only gets a warning (and the built-in boot).
pub fn choose_boot_rom(explicit: Option<&Path>, force_builtin: bool) -> Result<BootRom, String> {
    let env = std::env::var_os("NUS0_PIF").filter(|v| !v.is_empty()).map(PathBuf::from);
    choose_boot_rom_from(explicit, force_builtin, env.as_deref(), crate::frontend::nus0_dir().as_deref())
}

/// `choose_boot_rom` with the NUS0_PIF value and the ~/.nus0 folder passed in (so tests
/// can try every case without touching the real ones).
pub fn choose_boot_rom_from(explicit: Option<&Path>, force_builtin: bool, env: Option<&Path>, home: Option<&Path>) -> Result<BootRom, String> {
    if force_builtin {
        return Ok(BootRom::Builtin);
    }
    if let Some(path) = explicit.or(env) {
        let data = load_pif_rom(path)?;
        if let Some(home) = home {
            match keep_a_copy(path, home) {
                Ok(Some(copy)) => {
                    eprintln!("[nus0] Saved your boot ROM to {}, so it keeps working even if you delete the original", copy.display())
                }
                Ok(None) => {}
                Err(e) => eprintln!("[nus0] couldn't keep a copy of your boot ROM: {e}"),
            }
        }
        return Ok(BootRom::Genuine { data, path: path.to_path_buf() });
    }
    match home.map(|d| d.join("pifdata.bin")) {
        Some(path) if path.is_file() => match load_pif_rom(&path) {
            Ok(data) => Ok(BootRom::Genuine { data, path }),
            Err(e) => {
                eprintln!("[nus0] {e}; using the built-in boot");
                Ok(BootRom::Builtin)
            }
        },
        _ => Ok(BootRom::Builtin),
    }
}

/// Keep a copy of a boot ROM you gave from somewhere else (`--pif FILE` or NUS0_PIF) as
/// `home`/pifdata.bin, so it's found from then on with no flag, and keeps working even
/// if the original is deleted. The original is never moved or changed. Nothing happens
/// if it's already that file, or an identical copy is already there (Ok(None)). A
/// different boot ROM already there (say, the other TV region's) is kept as
/// pifdata.previous.bin. The file must pass `load_pif_rom`'s check first. The copy stays
/// on this computer: never committed, uploaded, or sent over netplay.
pub fn keep_a_copy(original: &Path, home: &Path) -> Result<Option<PathBuf>, String> {
    load_pif_rom(original)?;
    let copy = home.join("pifdata.bin");
    let same_file = |a: &Path, b: &Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if same_file(original, &copy) {
        return Ok(None);
    }
    let bytes = std::fs::read(original).map_err(|e| format!("can't read {}: {e}", original.display()))?;
    let there = std::fs::read(&copy).ok();
    if there.as_deref() == Some(&bytes[..]) {
        return Ok(None);
    }
    let failed = |e: std::io::Error| format!("can't write {}: {e}", copy.display());
    std::fs::create_dir_all(home).map_err(failed)?;
    if there.is_some() {
        std::fs::rename(&copy, home.join("pifdata.previous.bin")).map_err(failed)?;
    }
    // Written beside it first, then renamed, so there's never half a boot ROM there.
    let part = home.join("pifdata.bin.part");
    std::fs::write(&part, &bytes).map_err(failed)?;
    std::fs::rename(&part, &copy).map_err(failed)?;
    Ok(Some(copy))
}

/// The 4 bytes the PIF's own microcontroller puts at PIF RAM 0x24 before the CPU starts
/// (n64brew "PIF-NUS": the CIC's seed twice, and flags), for both boots.
fn write_boot_word(bus: &mut Bus, cart: &Cart) {
    let seed = cart.cic.seed();
    let version = matches!(cart.cic, Cic::Cic6101 | Cic::Cic7102) as u8;
    bus.pif.ram[0x24] = 0x00;
    bus.pif.ram[0x25] = 0x02 | (version << 2);
    bus.pif.ram[0x26] = seed;
    bus.pif.ram[0x27] = seed;
}

/// Boot with a genuine PIF boot ROM: the console as it is the instant the power comes on.
/// The CPU is in its reset state (`Cpu::new`: PC = 0xBFC0_0000, Status ERL|BEV) and runs
/// the boot ROM from there; the ROM does everything else (copies IPL2, checks the CIC,
/// loads IPL3), and locks itself away with PIF command 0x10 when it's done.
pub fn genuine_pif_boot(cpu: &mut Cpu, bus: &mut Bus, cart: &Cart, rom: &[u8]) {
    bus.pif.rom = rom[..PIF_ROM_SIZE.min(rom.len())].to_vec();
    bus.pif.rom_locked = false;
    write_boot_word(bus, cart);
    // (not part of booting: the cartridge's SRAM / FlashRAM is plugged in, as in hle_pif_boot)
    bus.pi.backup = cart.save.backup();
    cpu.jump_to(0xFFFF_FFFF_BFC0_0000);
}

/// Set up the CPU and bus as if the PIF had just handed over to IPL3.
pub fn hle_pif_boot(cpu: &mut Cpu, bus: &mut Bus, cart: &Cart) {
    // COP0, as the PIF code leaves it when IPL3 starts. These are the values a
    // real console shows at that point (PeterLemon's CP0 and Exceptions test
    // screenshots, taken on hardware, print them):
    // - Status 0x241000E0: COP1 usable, FR=1, SR (reset happened), 64-bit
    //   addressing bits KX/SX/UX on
    // - Config 0x0006E463 (reads back as 0x7006E463 with the clock ratio bits)
    // - EPC, ErrorEPC and BadVAddr all ones, and Context/XContext/EntryHi as an
    //   address error at 0xFFFF_FFFF_FFFF_FFFF would leave them
    // - LLAddr all ones, WatchLo 0xFFFFFFFB, WatchHi 0xF (a watch address
    //   above 4 GB, so it never triggers)
    use crate::cpu::cop0;
    cpu.cop0.write(cop0::STATUS, 0x2410_00E0);
    cpu.cop0.write(cop0::CONFIG, 0x0006_E463);
    cpu.cop0.random = 31;
    cpu.cop0.set_tlb_fault(u64::MAX);
    // Cause: CE is always 3 at this point on hardware (PeterLemon COP0Cause checks
    // it). BD and the exception code are leftovers that vary from boot to boot;
    // 0xB000007C is what the COP0Cause screenshot shows.
    cpu.cop0.cause = 0xB000_007C;
    // More power-on junk the screenshots show. These differ a little from boot
    // to boot on a real console (PeterLemon's TLB screenshots disagree on a few
    // bits), so we use the values seen most often.
    cpu.cop0.index = 0x3F;
    cpu.cop0.page_mask = 0x017F_C000;
    cpu.cop0.entry_hi = 0xFFFF_FFFF_FEF5_E0AB;
    cpu.cop0.entry_lo0 = 0x01FB_FFE3;
    cpu.cop0.entry_lo1 = 0x19BE_FF3F;
    cpu.cop0.epc = u64::MAX;
    cpu.cop0.error_epc = u64::MAX;
    cpu.cop0.lladdr = 0xFFFF_FFFF;
    cpu.cop0.watch_lo = 0xFFFF_FFFB;
    cpu.cop0.watch_hi = 0xF;
    // The TLB holds leftover junk after power-on, which in practice never matches
    // the low addresses programs use (so a first access there is a TLB *miss*,
    // not "invalid"). Our "junk": each entry points into the kseg0 range (which
    // never goes through the TLB) with an ASID nobody is using yet.
    for (i, e) in cpu.cop0.tlb.iter_mut().enumerate() {
        e.mask = 0;
        e.hi = 0x8000_0000 + i as u64 * 0x2000 + 0xFF;
        e.lo = [0, 0];
        e.global = false;
    }

    // Registers IPL3 reads.
    let sx = |v: u32| v as i32 as i64 as u64;
    cpu.gpr = [0; 32];
    cpu.gpr[19] = 0; // s3: ROM type: cartridge
    cpu.gpr[20] = cart.tv as u64; // s4: TV type
    cpu.gpr[21] = 0; // s5: reset type: cold boot
    cpu.gpr[22] = cart.cic.seed() as u64; // s6: CIC seed
    cpu.gpr[23] = 0; // s7: version
    cpu.gpr[29] = sx(0xA400_1FF0); // sp
    cpu.gpr[11] = sx(0xA400_0040); // t3
    cpu.gpr[31] = sx(0xA400_1550); // ra: where IPL2 called from

    // PIF RAM boot information word (offset 0x24): the CIC seeds.
    write_boot_word(bus, cart);

    // Plug in the cartridge's SRAM / FlashRAM (EEPROM is the PIF's job).
    bus.pi.backup = cart.save.backup();

    // IPL3 is executed from DMEM.
    for (i, &b) in cart.rom[..0x1000].iter().enumerate() {
        bus.rsp.mem[i] = b;
    }

    // PI domain 1 timing from the ROM header (what IPL2 does before loading IPL3).
    let h = &cart.rom[0..4];
    bus.pi.dom[0] = [h[3] as u32, h[2] as u32, (h[1] & 0xF) as u32, ((h[1] >> 4) & 3) as u32];

    // VI/AI as IPL1 leaves them.
    bus.vi.v_intr = 0x3FF;

    // RDRAM: mark it as configured (see the note at the top).
    bus.ri = [0x0E, 0x40, 0, 0x14, 0x0006_3634, 0, 0, 0];
    // Because we skip IPL3's RDRAM setup, fill in the RDRAM chip registers with
    // what they read back as on a real console after it (DeviceType, Delay,
    // RefRow). Each 0x40-byte block reads the same.
    for block in bus.rdram_regs.chunks_exact_mut(16) {
        block[0] = 0xB419_0010;
        block[2] = 0x2B3B_1A0B;
        block[6] = 0x101C_0A04;
    }
    let size = bus.rdram.len() as u32;
    let size_addr = if cart.cic == Cic::Cic6105 { 0x3F0 } else { 0x318 };
    bus.write32(size_addr, size);
    bus.write32(0x300, cart.tv as u32); // osTvType
    bus.write32(0x30C, 0); // osResetType

    cpu.jump_to(0xFFFF_FFFF_A400_0040);
}
