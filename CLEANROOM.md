# Clean-room record: NUS0's built-in boot and its RDP

This file says how NUS0's built-in boot and its RDP (the graphics chip, rewritten
2026-12-09; see the second part) were made, what they were written from, and how they were
checked, so anyone can judge for themselves that they're clean-room.

## What it is

When a real N64 is switched on, the CPU first runs Nintendo's boot code stored in the PIF chip
(IPL1 and IPL2). That code sets up the machine, then hands over to the cartridge's own boot code
(IPL3, which is part of every game ROM), and IPL3 starts the game.

NUS0's built-in boot (`hle_pif_boot` in `src/boot.rs`) replaces the PIF code. It is **not** a
rewritten boot ROM: no boot ROM code runs at all. It puts the machine straight into the state the
PIF code is documented to leave it in, then starts the cartridge's IPL3 exactly where the PIF code
would. That state is:

- the CPU's COP0 registers and TLB as they are at that moment on a real console
- the registers IPL3 reads: ROM type, TV type, reset type, the CIC seed and version (s3-s7), the
  stack pointer, IPL3's address (t3) and the return address
- the boot word in PIF RAM (the CIC seed twice, and flags)
- the first 0x1000 bytes of the cartridge copied into the RSP's DMEM, where IPL3 runs from
- the cartridge bus timing taken from the first 4 bytes of the ROM header
- RDRAM marked as already set up, the RDRAM chip registers as a real console shows them
  afterwards, and the memory size stored where IPL3 would leave it for the game

The CIC seeds (one byte per CIC chip type) are in `src/cart.rs`.

If you have your own dump of the PIF boot ROM (`--pif FILE`, `NUS0_PIF`, or
`~/.nus0/pifdata.bin`), NUS0 runs that instead, from the CPU's reset vector, like a console.
NUS0 only checks its size and never looks inside it. It is not in this repository and never will
be. `--builtin-boot` forces the built-in boot.

## What it was written from

- **n64brew wiki**: "PIF-NUS" (the PIF, its RAM, the boot word and the CIC seeds) and "Initial
  Program Load" (what IPL1 and IPL2 do and the state they leave)
- **libdragon**: the documented entry contract of its open-source IPL3 (which registers IPL3
  expects and what they mean), and its note that emulators can mark RDRAM as already set up so
  IPL3 takes its "warm boot" path
- **Peter Lemon's N64 test ROMs**: their reference screenshots were taken on a real console and
  print the COP0 values after boot (Status, Config, Cause, the TLB registers and others).
  Where those screenshots disagree by a few bits from boot to boot, NUS0 uses the values seen most
  often (noted in the code).

## What was never done

- Nintendo's PIF boot ROM was never disassembled or decompiled.
- Its code and data were never read, looked at or copied. The built-in boot doesn't contain any
  boot ROM code; it only sets documented values.

## How it was checked

Every NUS0 test runs with the built-in boot (`N64::new` always uses it), so every score below is
a score for the built-in boot too. From the README and the test files on `main`:

- `tests/boot.rs`: the built-in boot starts IPL3 in DMEM with the documented registers and PIF
  RAM boot word, and IPL3 then copies the game into RDRAM and jumps to its entry point. The
  "genuine boot ROM" path is tested with a tiny stand-in boot ROM written in the test (a few MIPS
  instructions of our own), not Nintendo's.
- **n64-systemtest**: 4637 of 4637, and its timing build: 4637 of 4637 base, 1604 of 1604
  timing, 13 of 13 cycle.
- **Dillon's n64-tests**: 26 of 26.
- **Peter Lemon's CPU tests**: 111 of 112 screens match the real-console screenshots. The one
  left depends on the exact cycle a timer interrupt lands, not on booting.

## The rule for AI agents

NUS0's code is written by AI coding agents (Claude Code) working under Samuel's rules. For
clean-room code the rule is: **an agent writing clean-room code is never given the real BIOS
bytes or a disassembly of it as input.** It gets the public documentation and black-box results
only.

---

# RDP rewrite 2026-12-09

## Why

NUS0's earlier RDP (`src/rdp/`) turned out to be a port of angrylion's software RDP, not
NUS0's own code. It was deleted and written again from scratch, clean-room, the same way as
the built-in boot above.

## What it was written from

- **The N64 programming manual** (Nintendo's public developer manual, chapters 12-15 on the
  RDP: the pipeline, the combiner and blender equations, the Z format table, coverage and
  the other modes).
- **n64brew wiki** prose and register pages: "Reality Display Processor" (Commands, Pipeline,
  hazards), "RDP Interface" (the DP registers), Set Convert, Load TLUT, Load Block.
- **n64-systemtest** (a hardware-checked test suite): how the DP registers behave.
- **Peter Lemon's and Lemmy's RDP test ROMs and their screenshots**, taken on a real console.
  Where the documents don't say exactly what the hardware does (rounding, dither, which
  subsample decides a pixel, how a misused Load TLUT lays out TMEM, ...), the behaviour was
  fitted to those screenshots, pixel by pixel, and the code says so next to each such rule.

## What was never done

- The old `src/rdp/` files and their git history were never read. They were removed with
  `git rm` without being opened. The one slip: a single command counted the lines of the
  old `mod.rs` that contain the name `NUS0_RDP_LOG` (it printed "2" and nothing else), to
  check whether that debug switch was an existing feature. No line of the old file was shown.
- No emulator's source was read, locally or on the web: not angrylion-rdp(-plus),
  paraLLEl-RDP, MAME, mupen64plus, simple64, ares, cen64, r64emu or any other, and no code
  snippets quoted on wikis.
- Earlier agents' notes about the old RDP were never read.
- No code was written from memory of another emulator.

## Rules that come from fitting, not from a document

Each of these is marked "fitted" in the source, next to the screenshot it was fitted to:

- RGB dither: the matrix value is a threshold on the 3 bits that get dropped (above it, round
  up). 32-bit pictures round up the same way but otherwise keep their low bits. "No dither"
  just drops the bits.
- Which pixels a triangle draws: the slopes lose their low 3 fraction bits, a subsample
  column counts from the left edge rounded up, and without anti-aliasing a pixel needs its
  top-left subsample covered. FILL and COPY triangles take any subsample and keep their right
  edge. Fitted to the Rotate triangle and line screenshots, which now match exactly.
- Which subscanline the per-row values (shade, depth, texture) are taken at.
- The blender: (P*A + M*B) / 32 without clamping (it wraps), B = 32 - A, an alpha of 255
  counting as a full 32, and the first cycle of a 2-cycle blend seeing the pixel before.
  When B is the memory's coverage (3 bits), A is cut to 3 bits too. 16-bit memory color is
  read as v << 3.
- With both ALPHA_CVG_SELECT and CVG_TIMES_ALPHA, the alpha is coverage times alpha, not
  rounded back to a coverage (AlphaCoverage).
- In the last combiner cycle, TEX1 is the next pixel's TEX0 (RDPTex0And1, CombinerLongTail).
- In 1-cycle mode with bi_lerp_0 = 1, bi_lerp_1 = 0 and the combine (1 - B) * TEX0, the
  texel color comes out multiplied by itself. No document explains this, but the screenshots
  show it clearly.
- YUV conversion: a nonzero K acts as K + 1/2, and a stage that converts doesn't do bilinear
  filtering.
- Clamping a flipped tile (SL > SH) checks the high end first.
- How Load TLUT lays entries out for tile and image sizes the manual doesn't cover.
- A copy rectangle whose top and bottom are the same line, on its last subscanline, draws
  nothing.

## How it was checked

- **Peter Lemon's and Lemmy's RDP tests**: 124 of 129 screenshots match exactly, the same as
  the old renderer. Of the 5 left, 3 have screenshots a real console can't have made (the
  proofs are in `tests/peterlemon_rdp.rs`). The two Cube ROMs are 17 and 16 pixels off: two
  one-row slivers that aren't explained yet. The test says so plainly and won't let the
  number grow.
- The rest of NUS0's tests (CPU, RSP, audio, boot, save states, netplay own views,
  n64-systemtest): all still pass.
- **Games** (SM64, GoldenEye, Ocarina of Time, Paper Mario, Perfect Dark, Smash, Wave Race 64):
  after 1500 frames each, every game's title or intro screen looks the same as with the old
  renderer (the leftover differences are animation and spray). Wave Race 64's title sign
  showed one bug on the way (32-bit Load Block lines), which is fixed.

---

© fROM0, Samuel Arther 2026
