//! Save states: saving, loading into a brand-new console and running on must give
//! exactly what running straight through gives: every frame, every sound sample,
//! all of RDRAM, the CPU, the time. Uses Samuel's own carts (skipped if they aren't
//! at ~/Games/N64).
//!
//! Each cart is saved in the middle of a frame (not on a frame boundary), so the
//! things that are half-way through (a DMA, an RSP task, the RDP's work, the
//! audio buffer, the CPU's pipeline) all have to come back exactly.

use nus0::audio::AudioSink;
use nus0::bench::{audio_hash, frame_hash, state_hash};
use nus0::n64::{N64, RDRAM_8MB};
use std::path::PathBuf;

fn cart(name: &str) -> Option<Vec<u8>> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let p = PathBuf::from(home).join("Games").join("N64").join(name);
    std::fs::read(p).ok()
}

fn console(rom: &[u8]) -> N64 {
    let mut n64 = N64::new(rom.to_vec(), RDRAM_8MB).unwrap();
    // the cartridge clock (if any) must not depend on today's date
    if let Some(rtc) = n64.bus.pif.rtc.as_mut() {
        *rtc = nus0::pif::Rtc::new(nus0::pif::days_from_date(2000, 1, 1) * 86_400);
    }
    n64.bus.ai.sink = Some(AudioSink::new());
    n64
}

/// Run `save_at` frames (and a bit), save, then run `after` frames two ways:
/// straight on, and in a new console that loaded the state.
fn replay(file: &str, save_at: u64, after: u64) {
    let Some(rom) = cart(file) else {
        eprintln!("skipping {file}: not found");
        return;
    };
    let mut a = console(&rom);
    for _ in 0..save_at {
        a.run_frame(6_500_000);
    }
    // somewhere in the middle of the next frame
    a.run_cycles(777_777);
    let state = a.save_state();
    a.bus.ai.sink = Some(AudioSink::new());

    let mut b = console(&rom);
    b.run_frame(6_500_000); // it doesn't matter what it was doing before
    b.load_state(&state).unwrap();
    b.bus.ai.sink = Some(AudioSink::new());
    assert_eq!(state_hash(&a), state_hash(&b), "{file}: the loaded console differs");

    let first = frame_hash(&a);
    let mut moving = false;
    for f in 0..after {
        a.run_frame(6_500_000);
        b.run_frame(6_500_000);
        let (ha, hb) = (frame_hash(&a), frame_hash(&b));
        assert_eq!(ha, hb, "{file}: frame {f} after loading differs");
        moving |= ha != first;
    }
    assert!(moving, "{file}: the picture should change in {after} frames");
    let (sa, sb) = (a.bus.ai.sink.take().unwrap(), b.bus.ai.sink.take().unwrap());
    assert!(sa.frames() > 0, "{file}: there should be sound");
    assert_eq!(audio_hash(&sa), audio_hash(&sb), "{file}: the sound differs");
    assert!(a.bus.rdram == b.bus.rdram, "{file}: RDRAM differs");
    assert_eq!(a.bus.now, b.bus.now);
    assert_eq!(a.cpu.pc, b.cpu.pc);
    assert_eq!(state_hash(&a), state_hash(&b));
    // and saving again gives the very same file
    assert!(a.save_state() == b.save_state(), "{file}: the two consoles' states differ");
    // the quick (not squashed) kind holds the same state
    let raw = a.save_state_raw();
    let mut c = console(&rom);
    c.load_state(&raw).unwrap();
    assert!(c.save_state() == a.save_state(), "{file}: a quick state loads back the same");
}

#[test]
fn super_mario_64() {
    replay("Super Mario 64 (NA).z64", 240, 90);
}

#[test]
fn goldeneye() {
    replay("GoldenEye 007 (NA).z64", 300, 90);
}

#[test]
fn ocarina_of_time() {
    replay("The Legend of Zelda - Ocarina of Time (NA, Rev 2).z64", 300, 90);
}

#[test]
fn paper_mario() {
    replay("Paper Mario (NA).z64", 300, 90);
}

#[test]
fn smash_bros() {
    replay("Super Smash Bros. (NA).z64", 300, 90);
}

#[test]
fn perfect_dark() {
    // (the screen stays black until about frame 520, while the game boots)
    replay("Perfect Dark (NA, Rev 1).z64", 500, 120);
}

/// A state from another game, or a broken file, is refused and changes nothing.
#[test]
fn wrong_states_are_refused() {
    let (Some(sm64), Some(ge)) = (cart("Super Mario 64 (NA).z64"), cart("GoldenEye 007 (NA).z64")) else {
        eprintln!("skipping: carts not found");
        return;
    };
    let mut a = console(&sm64);
    a.run_frame(6_500_000);
    let state = a.save_state();
    let mut b = console(&ge);
    b.run_frame(6_500_000);
    let before = state_hash(&b);
    assert!(b.load_state(&state).unwrap_err().contains("another game"));
    assert!(b.load_state(b"not a state").is_err());
    assert!(b.load_state(&state[..state.len() / 2]).is_err() || state_hash(&b) == before);
    assert_eq!(state_hash(&b), before);
    // a 4 MB console can't load an 8 MB state
    let mut c = N64::new(sm64.clone(), nus0::n64::RDRAM_4MB).unwrap();
    assert!(c.load_state(&state).unwrap_err().contains("RDRAM"));
}
