# NUS0

> Part of **[fROM0](https://github.com/SamuelArther/fROM0)**, Samuel's family of from-scratch emulators: every console, built from zero. Website: https://samuelarther.github.io/fROM0/ · Status: **Beta** (playable, still closing its last gaps)

A from-scratch Nintendo 64 emulator by Samuel, named after NUS-001, the N64's model number
(Nintendo Ultra Sixty-four). Part of the same family as [Sprite0](https://github.com/SamuelArther/Sprite0) (NES),
[Mode7](https://github.com/SamuelArther/mode7) (SNES) and [PSXP](https://github.com/SamuelArther/psxp) (PlayStation).

The same rules as the rest of the family: our own code, accuracy proven by testing, and stable enough to trust.

Work in progress.

## Playing

**Download the beta:** ready-to-run builds (no Rust needed) are on the [Releases page](https://github.com/SamuelArther/nus0/releases). Windows has the full emulator; the Linux and macOS builds run headless for now.

    cargo build --release
    target/release/nus0 play game.z64
    nus0                          # no game named: pick one from a list of your games
    nus0 romdir D:\Games\N64      # where that list comes from (just `nus0 romdir` shows it)

The games folder starts out as `~/Games/N64` and is kept in `~/.nus0/config.json`. In the list, type a
game's number to play it, or part of its name to search.

A window with the game, sound out of the speakers, and controllers. Keys:

| Key | N64 |
| --- | --- |
| arrows | analog stick (hold Left Shift for a gentle push) |
| X / C | A / B |
| Z or Space | Z |
| A / S | L / R |
| Enter | Start |
| I J K L | C up / left / down / right |
| T F G H | d-pad up / left / down / right |

P or Pause = pause, Tab (held) = fast-forward, F2 = reset (power off and on),
F3 (or F7) = picture shape, F11 or Alt+Enter = fullscreen, F12 = screenshot
(~/.nus0/screenshots), Esc = quit. F5 = save state, F9 = load it (one per game, in
~/.nus0/states/<game>.state; loading never undoes the game's own saves). The game's own
saves are kept automatically in ~/.nus0/saves/<game>.sav (and a Controller Pak in
<game>.mpk; `--rumble` plugs in a Rumble Pak instead).

The picture is always sharp (nearest-neighbour, no smoothing or CRT filter).
`--aspect 4:3` (the default) shows it the shape a TV would; `--aspect native` makes
every N64 pixel square. F3 flips between them while playing.

Controllers: an Xbox-style controller works by position (bottom button = A, left = B,
right = C-down, top = C-left, right stick = C buttons, LT = Z, LB/RB = L/R). Original N64
controllers on a USB adapter work too: raphnet, Mayflash (both versions and the MF103)
and Hyperkin adapters are known; anything else gets the raphnet layout. The first N64
controller is player 1 (together with the keyboard), the next ones players 2-4, then the
Xbox-style ones. `nus0 pads` lists the adapters it finds, `nus0 pads --watch` shows what
each button reports, and `nus0 pads --all` lists every USB input device. Your own layout
goes in ~/.nus0/controllers.txt:

    [289B:0063]          # vendor:product (hex), from `nus0 pads`
    name = my adapter
    a = b1               # HID button 1
    cup = b7 -rz         # button 7, or the Rz axis pushed up
    dup = b11 hat-up
    stick = x -y         # stick axes (- = flipped)
    range = 80           # how far the N64 stick goes at a full push

`nus0 play game.z64 --hidden` runs the same thing without ever showing the window,
playing sound or reading controllers (for tests): with `--frames N`, `--dump N,N`,
`--dump-dir DIR`, `--wav FILE`, `--uncapped`, NUS0_PAD and `--keys 120:F3,300:P`
(pretend key presses).

## Booting

NUS0 boots with your own console's PIF boot ROM if you have a dump of it: put it at
~/.nus0/pifdata.bin, or use `--pif FILE` / NUS0_PIF once: NUS0 checks its size and keeps a copy
at ~/.nus0/pifdata.bin, so it's found from then on with no flag, even if you delete the original.
The CPU then starts at the reset vector and runs it like a real console. NUS0 never comes with
that file, and the copy never leaves your computer.

Without one, NUS0 uses its own built-in boot (`--builtin-boot` forces it, and every test
uses it). It's clean-room: written only from public documentation (n64brew's PIF-NUS and
Initial Program Load pages, the CIC seeds, libdragon's documented IPL3 entry state), with
no Nintendo code looked at or copied. It leaves the machine exactly as the PIF's boot code
would when it hands over to the cartridge's own boot code (IPL3), which then starts the
game. See `src/boot.rs`; `tests/boot.rs` checks both ways. How it was made clean-room:
[CLEANROOM.md](CLEANROOM.md).

## Running it headless

    target/release/nus0 game.z64 --frames 300 --dump screen.png

It runs headless (no window, no sound): it plays N frames, then can save the
framebuffer as a PNG. `--trace` prints every CPU instruction, `--4mb` takes the
Expansion Pak out. Test ROMs print their text (ISViewer) to the terminal.

## Speed

    target/release/nus0 bench game.z64 --frames 600

runs a game headless as fast as it can and prints the speed (60 fps = a real N64) and
three fingerprints: of every frame's picture, of all the sound, and of the machine at
the end. Making NUS0 faster must never change them: the same game always comes out
exactly the same, bit for bit. (NUS0_PAD works here too.)

How it's fast without cutting corners (each one gives exactly the same results):
- the release build is optimised as one piece (`lto`, one codegen unit);
- the bus only does work when something is due (a scanline, a sample, a DMA, the RSP's
  turn); in between it just counts the cycles and catches up in one go;
- the CPU remembers its last address translation for each kind of access, and the
  common case of an instruction or data cache hit is done right away;
- an idle loop ("b ." waiting for an interrupt) skips ahead to just before the next
  thing that can happen, changing exactly what running it would (time, Count, Random).
- the RDP draws its pixels on a second thread. The main thread still runs every
  command at the right moment (the timing only depends on the shapes), and anything
  that touches memory the RDP hasn't finished drawing waits for it first
  (`src/rdp/thread.rs` explains how). `NUS0_RDP_THREAD=0` turns it off.

## Recording sound

NUS0 never plays sound out loud, but it can record everything the game played:

    target/release/nus0 "Super Mario 64 (NA).z64" --frames 600 --wav mario.wav

That runs 600 frames (about 10 seconds of game time) and saves the sound as a
16-bit stereo .wav. It's exactly what the N64's audio interface (AI) sent to its
DAC, at the game's own sample rate (Super Mario 64 picks 32006 Hz, GoldenEye
22048 Hz). Nothing is resampled, unless the game changes its sample rate part-way:
then the whole file is converted to 48000 Hz (straight-line interpolation) so it
all plays at the right speed. When the game falls behind and the AI has nothing to
play, the last sample is held, so the file always lasts as long as the game time it
covers. The terminal shows the length, peak and loudness, and how many "gap" samples
there were. Add `--dump-dir` to also save every frame, for making a video with sound.

`cargo test --release --test audio_carts -- --nocapture` records Super Mario 64 and
GoldenEye (if they're in `~/Games/N64`) and checks the sound by measuring it: not
silent, no clicks where one sound buffer hands over to the next, no gaps the game
didn't cause itself, and the right length. Set `NUS0_AUDIO_OUT=<folder>` to keep the
.wav files.

## Saves and controller accessories

    target/release/nus0 game.z64 --frames 3000 --save game.sav --pak mempak.mpk

- `--save FILE`: the cartridge's own save memory (EEPROM, SRAM or FlashRAM; worked out
  from the game code, or from the header for homebrew). It's loaded from FILE at the
  start if the file exists and written back at the end. The file is the raw memory.
- `--pak FILE`: a Controller Pak in controller 1, kept in FILE the same way.
- `--rumble`: a Rumble Pak in controller 1 instead.
- Cartridges with a real-time clock (Doubutsu no Mori, homebrew that asks for one)
  get a clock that starts at the computer's local time and then ticks with game time.

FlashRAM is busy for as long as the real chip says it can take (280 ms to erase a
sector, 300 us to write a page).

## Testing

Test ROMs go in `tests/roms/` (not in git): n64-systemtest (from thelemmy/nemu64-test),
PeterLemon's N64 CPUTest folder and Dillon's n64-tests. n64-systemtest is checked twice:
the older ROMs in `nemu64/` and `nemu64-timing/`, and newer ones built from its source in
`nemu64-src/` (`cargo run --release`, and `--features timing,cycle` for the timing one) and
copied to `nemu64-new/` and `nemu64-new-timing/`. If they disagree, the newer ROM wins. Then:

    cargo test --release --test test_roms -- --nocapture

Results so far (CPU + bus + boot):

- n64-systemtest: 4637 of 4637 pass.
- n64-systemtest, timing build (it also measures how many cycles things take):
  Base 4637 of 4637, Timing 1604 of 1604, Cycle 13 of 13. The same for both the older
  and the newer builds.
- Dillon's n64-tests: 26 of 26.
- PeterLemon CPUTest: 111 of 112 screens match the screenshot exactly. A few spots
  are masked because they show things that change from console to console or from
  one run to the next on real hardware (each mask has its proof written next to it in
  `tests/test_roms.rs`). The one left (ExceptionCompareDisabled: 2 of its 5 timer runs)
  depends on the exact cycle a timer interrupt lands inside a 6-instruction loop.

## How it's made

**Samuel is the author.** fROM0 and everything in it are his ideas: which consoles to build and in what order, the rules (every accuracy test must pass, a clean-room BIOS, no ROMs in the repo, sharp pixels, own-view netplay), the features, and the design. He reviews the results and catches the bugs.

The code is written with **[Claude Code](https://claude.com/claude-code)** (AI coding agents) working under his rules. A change only lands when the full test suite passes in a clean copy of the code. For the whole mission, see the **[fROM0 README](https://github.com/SamuelArther/fROM0#readme)**.

## License

**GPL-3.0** (see [LICENSE](LICENSE)). You're free to use, study, share and change it. If you share a version built on it, it has to stay under the GPL with its full source code, and it has to keep the "© fROM0, Samuel Arther 2026" copyright. Nobody can turn it into a closed-source product or pass it off as their own.

---

© fROM0, Samuel Arther 2026
