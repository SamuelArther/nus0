//! Sound from Samuel's own carts (skipped if the files aren't at ~/Games/N64).
//!
//! Each test runs a game for a while with the AI recording, then checks the
//! sound by measuring it (nobody listens to it):
//! - it isn't silent, and it isn't clipping all the time;
//! - the AI never ran dry while the game was feeding it (see `game_gaps`);
//! - no clicks where one AI buffer hands over to the next;
//! - the recording lasts exactly as long as the emulated time it covers.
//!
//! Set NUS0_AUDIO_OUT=<folder> to also save each recording there as a .wav.
//! `cargo test --release --test audio_carts -- --nocapture` prints the numbers.

use nus0::ai::CPU_HZ;
use nus0::audio::{self, AudioSink};
use nus0::n64::{N64, RDRAM_8MB};
use std::path::PathBuf;

fn cart_path(name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let p = PathBuf::from(home).join("Games").join("N64").join(name);
    p.exists().then_some(p)
}

struct Recording {
    sink: AudioSink,
    samples: Vec<i16>,
    rate: f64,
    /// Emulated seconds from power-on to the first sample.
    start: f64,
    /// Emulated seconds in total.
    total: f64,
}

/// Run `frames` frames of a cart with the AI recording. None if the cart isn't there.
fn record(file: &str, frames: u64) -> Option<Recording> {
    let Some(path) = cart_path(file) else {
        eprintln!("skipping {file}: not found");
        return None;
    };
    let mut n64 = N64::new(std::fs::read(&path).unwrap(), RDRAM_8MB).unwrap();
    n64.bus.ai.sink = Some(AudioSink::new());
    let mut start = None;
    for _ in 0..frames {
        n64.run_frame(6_500_000);
        if start.is_none() && n64.bus.ai.started {
            // the sink knows how many samples went by since the first one
            let s = n64.bus.ai.sink.as_ref().unwrap();
            start = Some(n64.bus.now as f64 / CPU_HZ as f64 - s.duration());
        }
    }
    let total = n64.bus.now as f64 / CPU_HZ as f64;
    let sink = n64.bus.ai.sink.take().unwrap();
    if let Some(dir) = std::env::var_os("NUS0_AUDIO_OUT") {
        let out = PathBuf::from(dir).join(file.replace(".z64", ".wav"));
        let (rate, n) = sink.write_wav(&out).unwrap();
        eprintln!("{file}: wrote {} ({n} frames at {rate} Hz)", out.display());
        // and where each AI buffer ended (frame numbers), for looking at joins
        let list: Vec<String> = sink.boundaries.iter().map(|b| b.to_string()).collect();
        std::fs::write(out.with_extension("buffers.txt"), list.join("\n")).unwrap();
    }
    let rate = sink.segments.first().map_or(0.0, |s| s.rate);
    Some(Recording { samples: sink.all_samples(), rate, start: start.unwrap_or(total), total, sink })
}

/// How close (in seconds) a long gap must come to the time a game's list says.
const GAP_TIME_SLACK: f64 = 0.02;
/// After a long gap, the next this-many buffers may each end a little early...
const CATCH_UP_BUFFERS: usize = 2;
/// ...by at most this many sample frames.
const CATCH_UP_FRAMES: usize = 16;

/// Sort the gaps (times the AI had nothing to play) into ones the GAME chose
/// and ones that would be our fault.
///
/// A game that's running feeds the AI one buffer per audio frame (a frame or
/// two of video). Games stop on purpose sometimes: before their sound thread
/// gets going, while they reset the sound system between scenes, or when they
/// skip a frame of sound while loading ("lost frame"). Then the AI runs dry for
/// at least half a buffer. Each test lists exactly when its game does that
/// (`expected`, seconds since power-on, each proven from the game's own code;
/// see the tests), and a long gap anywhere else fails, as does a listed one
/// that doesn't happen. Right after a long gap the game catches up, and because
/// it plans its buffers a frame ahead, the next `CATCH_UP_BUFFERS` buffers can
/// end up to `CATCH_UP_FRAMES` frames early. Any other short gap is ours (the
/// AI playing too fast, or the game's timing being off would show up as those).
///
/// Returns (the game's gaps, the rest, the listed gaps that didn't happen).
fn game_gaps(r: &Recording, expected: &[f64]) -> (Vec<(usize, usize)>, Vec<(usize, usize)>, Vec<f64>) {
    let b = &r.sink.boundaries;
    let mut sizes: Vec<usize> = b.windows(2).map(|w| w[1] - w[0]).collect();
    sizes.sort_unstable();
    let typical = sizes.get(sizes.len() / 2).copied().unwrap_or(0);
    let (mut game, mut ours) = (Vec::new(), Vec::new());
    let mut unused: Vec<f64> = expected.to_vec();
    let mut last_long_end = None;
    for &(start, len) in &r.sink.gaps {
        if len * 2 >= typical {
            let when = r.start + start as f64 / r.rate;
            match unused.iter().position(|&t| (t - when).abs() <= GAP_TIME_SLACK) {
                Some(i) => {
                    unused.remove(i);
                    game.push((start, len));
                }
                None => ours.push((start, len)),
            }
            last_long_end = Some(start + len);
            continue;
        }
        // Which buffer since the long gap ended just before this one? (A gap
        // starts where a buffer ended.)
        let nth = last_long_end.map(|e| b.iter().filter(|&&x| x > e && x <= start).count());
        if len <= CATCH_UP_FRAMES && nth.is_some_and(|n| (1..=CATCH_UP_BUFFERS).contains(&n)) {
            game.push((start, len));
        } else {
            ours.push((start, len));
        }
    }
    (game, ours, unused)
}

/// The checks every game's sound must pass. Returns the stats for game-specific checks.
fn check(file: &str, r: &Recording, expected_gaps: &[f64]) -> audio::Stats {
    let st = audio::analyze(&r.samples);
    let clicks = audio::boundary_clicks(&r.samples, &r.sink.boundaries, 32, 2.0, 200);
    let when = |gaps: &[(usize, usize)]| -> Vec<String> {
        gaps.iter().take(12).map(|&(f, n)| format!("{:.3}s+{n}", r.start + f as f64 / r.rate)).collect()
    };
    let (game, ours, missing) = game_gaps(r, expected_gaps);
    eprintln!(
        "{file}: sound from {:.3}s to {:.3}s at {:.1} Hz ({} rate segments); {} frames, {} buffers; \
         peak {}, rms {:.0}, non-zero frames {:.1}%; biggest step {} (99.9th pct {}); \
         {} gap frames: the game's {:?}, others {:?}; {} clicks at buffer joins {:?}",
        r.start,
        r.total,
        r.rate,
        r.sink.segments.len(),
        st.frames,
        r.sink.boundaries.len(),
        st.peak,
        st.rms,
        100.0 * st.nonzero_frames as f64 / st.frames.max(1) as f64,
        st.max_jump,
        st.jump_p999,
        r.sink.gap_frames,
        when(&game),
        when(&ours),
        clicks.len(),
        &clicks[..clicks.len().min(10)]
    );
    assert!(st.frames > 0, "{file}: the AI never played anything");
    assert!(st.peak > 1000 && st.rms > 100.0, "{file}: sound is (nearly) silent");
    let clipped = r.samples.iter().filter(|&&s| s == i16::MAX || s == i16::MIN).count();
    assert!(clipped * 1000 < r.samples.len(), "{file}: {clipped} samples clipped");
    assert!(ours.is_empty(), "{file}: the AI ran out of samples while the game was feeding it: {:?}", when(&ours));
    assert!(missing.is_empty(), "{file}: the game should have stopped its sound at {missing:?} s");
    assert!(clicks.is_empty(), "{file}: clicks at buffer joins: {clicks:?}");
    // The sound covers exactly the emulated time since it started (to within one sample).
    let covered = r.sink.duration();
    assert!(
        (r.start + covered - r.total).abs() < 1.0 / r.rate + 1e-9,
        "{file}: {covered:.6}s of sound for {:.6}s of emulated time",
        r.total - r.start
    );
    st
}

#[test]
fn sm64_title_has_sound() {
    // 600 frames (10 s): the title, "It's-a me, Mario!" and the face screen's "Hello!".
    let Some(r) = record("Super Mario 64 (NA).z64", 600) else { return };
    // SM64 stops its sound on purpose 5 times in these 10 s:
    // - 0.372 and 0.389 s: its first two buffers are short dummies, played
    //   before the sound thread makes real frames.
    // - 2.492 s: a "lost frame". The game thread (woken by its own COUNT timer
    //   at 2.4854 s) takes gAudioLoadLock (RDRAM 0x80335004 = 0x19710515) and
    //   loads 38.8 KB of sound banks and a sequence from the cart; it lets go
    //   (0x76557364) at 2.4974 s. The VI at 2.4895 s lands inside, and the sound
    //   thread skips any frame while the lock is held (the decomp's "DAC:Lost 1
    //   Frame"). This doesn't hang on our cart speed: to let go before that VI,
    //   all 38.8 KB would have to load in 4.1 ms, 9.5 MB/s, but SM64's cart
    //   timing (latency 0x40, pulse 0x12, release 3) can't go past
    //   62.5 MHz / 23 * 2 bytes = 5.4 MB/s on any console.
    // - 2.710 and 7.340 s: sound resets (into the intro and the Mario head
    //   screen), where it also writes DACRATE again.
    check("Super Mario 64", &r, &[0.372, 0.389, 2.492, 2.710, 7.340]);
    // SM64 plays at 32 kHz: DACRATE = 48681812 / 32000 - 1 = 1520 (rounded).
    assert_eq!(r.sink.segments.len(), 1);
    assert!((r.rate - 48_681_812.0 / 1521.0).abs() < 1e-6, "rate {}", r.rate);
    // 600 NTSC frames is about 10 s; the sound must cover most of it.
    assert!((r.total - 10.0).abs() < 0.1, "emulated {:.3}s", r.total);
    assert!(r.start < 3.0, "sound only started at {:.2}s", r.start);
}

#[test]
fn goldeneye_has_sound() {
    // GoldenEye never lets the AI run dry in its first 15 s.
    let Some(r) = record("GoldenEye 007 (NA).z64", 900) else { return };
    check("GoldenEye 007", &r, &[]);
}

#[test]
fn smash_bros_has_sound() {
    let Some(r) = record("Super Smash Bros. (NA).z64", 900) else { return };
    // 1.092 s: going from the Nintendo logo to the intro, the game thread asks
    // the sound thread to reset (it writes 0x48 to 0x8003CB6D and 1 to
    // 0x8003CB1C at 1.056 s, then spins until that flag goes back to 0). The
    // sound thread queues its last buffer at 1.069 s, clears its heap (bzero,
    // 11.5 ms) and loads 124 KB of sound data from the cart, making no frames
    // meanwhile. It clears the flag at 1.1072 s and queues its next buffer
    // right after. The AI only had 22.7 ms of sound queued, and at Smash's cart
    // timing (0x40/0x12/7/3, 5.4 MB/s at most) the loads alone take 22.9 ms, so
    // a real console runs dry here too.
    check("Super Smash Bros.", &r, &[1.092]);
}
