//! Netplay own view.
//!
//! Split-screen GoldenEye and Perfect Dark with 2, 3 and 4 players, each on
//! "their own PC". Two machines run the same scripted input, one after the
//! other: the first shows the normal picture, the second also runs the
//! own-view renderer of every player at once. The test checks that:
//! - both machines' whole state (all of RDRAM, CPU, RSP, RDP, clocks) is the
//!   same on EVERY frame: the own view can't make netplay go out of step;
//! - each player's own view is a full-size picture, and shrunk back down it
//!   looks like that player's part of the normal split-screen picture (and
//!   not like anyone else's).
//!
//! GoldenEye runs both machines from switch-on. Perfect Dark's menus take over
//! a minute of game time, so to keep each test short: one machine plays the
//! menus once, up to just before players 2-4 join, and saves its state (the
//! 2, 3 and 4 player tests share it). From there the plain machine plays on, and
//! the own-view machine starts as a copy of it a little before the split screen
//! appears; the two are compared on every frame from there, through the split
//! screen coming on and a few hundred frames of play.
//!
//! The games aren't in the repo. A missing one is reported as MISSING (not a
//! pass); with FROM0_STRICT=1 it fails the test, naming the file.
//!
//! NUS0_NETPLAY_OUT=<folder> saves the pictures (split screen and each player's).

use nus0::n64::{N64, RDRAM_8MB};
use nus0::netplay::{self, PadScript, Patch};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

type Picture = (usize, usize, Vec<u8>);

/// The game's file in ~/Games/N64. If it isn't there: MISSING (printed, and a failure
/// with FROM0_STRICT=1).
fn cart_path(name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let p = PathBuf::from(home).join("Games").join("N64").join(name);
    if p.exists() {
        return Some(p);
    }
    let strict = std::env::var("FROM0_STRICT").is_ok_and(|v| v == "1");
    assert!(!strict, "MISSING input: {} (FROM0_STRICT=1)", p.display());
    eprintln!("MISSING: {} - this test did NOT run (FROM0_STRICT=1 makes that a failure)", p.display());
    None
}

/// What one machine saw from frame `from` on: its state hash on every frame
/// and, at each of the `shots` frames, the split screen and (with views) every
/// player's own view.
struct Run {
    from: u64,
    hashes: Vec<u64>,
    split: Vec<Picture>,
    views: Vec<Vec<Picture>>,
    /// For each player: on which frames (from `from`) their own view was on.
    on: [Vec<bool>; 4],
    /// The machine's save state just before frame `save_at`.
    saved: Option<Vec<u8>>,
}

/// Where a run starts: switched on (`state` None, frame 0), or from a save
/// state made just before `frame`.
#[derive(Clone, Copy)]
struct Start<'a> {
    state: Option<&'a [u8]>,
    frame: u64,
}

const SWITCH_ON: Start = Start { state: None, frame: 0 };

/// Run a game up to (not including) frame `end`, with `g.pads` controllers
/// plugged in, following `script`, with or without the own-view renderers of
/// all `g.players` players.
fn run(rom: &[u8], g: &Game, script: &PadScript, start: Start, end: u64, views: bool, save_at: Option<u64>) -> Run {
    let mut n64 = N64::new(rom.to_vec(), RDRAM_8MB).unwrap();
    for p in n64.bus.pif.pads.iter_mut().take(g.pads) {
        p.connected = true;
    }
    let shadows: Vec<_> = if views {
        let patch = Patch::for_cart(&n64.cart).expect("netplay patch");
        (0..g.players).map(|p| netplay::attach(&mut n64, patch.clone(), p)).collect()
    } else {
        Vec::new()
    };
    // (Loading a state keeps whoever listens to the RDP: the own views.)
    if let Some(state) = start.state {
        n64.load_state(state).unwrap();
    }
    let mut r = Run {
        from: start.frame,
        hashes: Vec::new(),
        split: Vec::new(),
        views: Vec::new(),
        on: Default::default(),
        saved: None,
    };
    for f in start.frame..=end {
        if save_at == Some(f) {
            r.saved = Some(n64.save_state_raw());
        }
        if f == end {
            break;
        }
        script.apply(f, &mut n64.bus.pif.pads);
        n64.run_frame(6_500_000);
        r.hashes.push(netplay::state_hash(&n64));
        let pics: Vec<Option<Picture>> = shadows.iter().map(|s| s.lock().unwrap().picture(&n64.bus.vi)).collect();
        for (p, pic) in pics.iter().enumerate() {
            r.on[p].push(pic.is_some());
        }
        if g.shots.contains(&f) {
            // The views count from the screen picture's top left pixel; the
            // VI may show it from a little way in.
            let start = shadows.first().and_then(|s| s.lock().unwrap().shown_start(&n64.bus.vi));
            r.split.push(screen(&n64, start.unwrap_or(n64.bus.vi.origin)));
            if views {
                r.views.push(pics.into_iter().map(|p| p.expect("own view on at a screenshot frame")).collect());
            }
        }
    }
    r
}

/// The script without the presses of controllers whose player isn't playing.
/// They must all come after `shared_until`, so the shared menus are the same
/// whatever the number of players.
fn for_players(script: &str, players: usize, shared_until: u64) -> String {
    let mut kept = Vec::new();
    for item in script.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let port = item.split_once(':').map_or(1, |(p, _)| p.parse::<usize>().unwrap());
        if port <= players {
            kept.push(item);
            continue;
        }
        let when: u64 = item.rsplit_once('@').unwrap().1.split('-').next().unwrap().parse().unwrap();
        assert!(when >= shared_until, "{item}: a press in the shared menus for a player who isn't playing");
    }
    kept.join(",")
}

/// The whole 16-bit framebuffer starting at `start` (screen width x 240),
/// straight from RDRAM.
fn screen(n64: &N64, start: u32) -> Picture {
    let vi = &n64.bus.vi;
    let (w, h) = (vi.width as usize, 240);
    let mut out = Vec::with_capacity(w * h * 3);
    for i in 0..w * h {
        let a = (start as usize & 0xFF_FFFF) + i * 2;
        let p = u16::from_be_bytes([n64.bus.rdram[a], n64.bus.rdram[a + 1]]);
        let c5 = |v: u16| ((v & 31) << 3 | (v & 31) >> 2) as u8;
        out.extend_from_slice(&[c5(p >> 11), c5(p >> 6), c5(p >> 1)]);
    }
    (w, h, out)
}

/// Mean difference (0-255) between a player's own view shrunk by 2 and the
/// same rectangle of the split-screen picture.
fn quarter_difference(own: &Picture, split: &Picture, x0: usize, y0: usize) -> f64 {
    let (w, h, px) = own;
    let (sw, _, spx) = split;
    let mut total = 0u64;
    let mut n = 0u64;
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            for c in 0..3 {
                let mut sum = 0u32;
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    sum += px[((2 * y + dy) * w + 2 * x + dx) * 3 + c] as u32;
                }
                let a = (sum / 4) as i64;
                let b = spx[((y0 + y) * sw + x0 + x) * 3 + c] as i64;
                total += (a - b).unsigned_abs();
                n += 1;
            }
        }
    }
    total as f64 / n as f64
}

fn save(dir: &Option<std::ffi::OsString>, name: &str, p: &Picture) {
    if let Some(d) = dir {
        let d = PathBuf::from(d);
        std::fs::create_dir_all(&d).unwrap();
        nus0::png::write_image(&d.join(name), p.0, p.1, &p.2).unwrap();
    }
}

/// One game's split-screen test: menus to a match, then everyone moves about.
struct Game {
    cart: &'static str,
    patch: &'static str,
    /// Short name for saved pictures.
    tag: &'static str,
    /// For all 4 controllers; the presses of players who aren't playing are left out.
    script: &'static str,
    /// Roughly when the match starts (the own views come on within 100 frames).
    match_from: u64,
    frames: u64,
    shots: &'static [u64],
    /// How many players play (and have an own view).
    players: usize,
    /// How many controllers are plugged in. GoldenEye splits the screen for the
    /// controllers plugged in, Perfect Dark for the players who join.
    pads: usize,
    /// The menus up to this frame are the same for any number of players: played
    /// once by a plain machine, the tests for each number of players go on from
    /// its save state. 0 = every test plays from switch-on.
    shared_until: u64,
    /// The own-view machine starts as a copy of the plain machine at this frame
    /// (0 = both run from the start).
    views_from: u64,
}

/// Main menu -> multiplayer (4 players, Temple, rockets) -> start; the
/// match starts at about frame 1340, then all four walk, turn and fire.
const GOLDENEYE: Game = Game {
    cart: "GoldenEye 007 (NA).z64",
    patch: include_str!("../patches/goldeneye_usa.txt"),
    tag: "ge",
    script: "start@400,start@700,start@1000,sdown@1150-1153,a@1180,start@1250,\
        sup@1450-1520,z@1530,2:sright@1450-1490,2:sup@1500-1560,3:sdown@1450-1500,3:z@1510,\
        4:sleft@1450-1480,4:sup@1490-1600,sleft@1540-1640,3:sright@1560-1640,z@1650,2:z@1660,3:z@1700",
    match_from: 1300,
    frames: 1800,
    shots: &[1600, 1799],
    players: 4,
    pads: 4,
    shared_until: 0,
    views_from: 0,
};

/// START taps skip the logos and the intro -> new agent "Dark" saved to the
/// Game Pak -> Combat Simulator -> players 2-4 join -> Quick Start, Players
/// Only -> everyone Start Game. The match (Skedar, pistols) starts at about
/// frame 2570, then everyone walks and turns.
const PERFECT_DARK: Game = Game {
    cart: "Perfect Dark (NA, Rev 1).z64",
    patch: include_str!("../patches/perfect_dark_usa.txt"),
    tag: "pd",
    script: "start@200,start@300,start@400,start@500,start@600,start@700,start@800,start@900,start@1000,\
        start@1100,start@1200,start@1300,start@1400,start@1500,a@1650,a@1750,\
        sdown@1900-1903,sdown@1915-1918,a@1950,2:start@2000,3:start@2010,4:start@2020,\
        sdown@2050-2053,sdown@2065-2068,a@2100,a@2200,a@2300,a@2400,2:a@2450,3:a@2460,4:a@2470,\
        4:sleft@2650-2710,4:sup@2650-2850,sright@2670-2750,sup@2650-2850,3:sup@2650-2800,\
        2:sright@2700-2770,2:sup@2780-2850",
    match_from: 2550,
    frames: 2850,
    shots: &[2750, 2849],
    players: 4,
    pads: 4,
    shared_until: 1995,
    views_from: 2510,
};

/// The same with 2 and 3 players: GoldenEye (2 or 3 controllers plugged in)
/// and Perfect Dark (2 or 3 players join) then split the screen in two strips
/// or three quarters (the fourth stays empty).
const GOLDENEYE_2P: Game = Game { tag: "ge2", players: 2, pads: 2, frames: 1600, shots: &[1500, 1599], ..GOLDENEYE };
const GOLDENEYE_3P: Game = Game { tag: "ge3", players: 3, pads: 3, frames: 1600, shots: &[1500, 1599], ..GOLDENEYE };
const PERFECT_DARK_3P: Game = Game { tag: "pd3", players: 3, ..PERFECT_DARK };
const PERFECT_DARK_2P: Game = Game { tag: "pd2", players: 2, ..PERFECT_DARK };

#[test]
fn goldeneye_4p_own_views_stay_in_step() {
    split_screen(&GOLDENEYE);
}

#[test]
fn goldeneye_2p_own_views_stay_in_step() {
    split_screen(&GOLDENEYE_2P);
}

#[test]
fn goldeneye_3p_own_views_stay_in_step() {
    split_screen(&GOLDENEYE_3P);
}

#[test]
fn perfect_dark_4p_own_views_stay_in_step() {
    split_screen(&PERFECT_DARK);
}

#[test]
fn perfect_dark_3p_own_views_stay_in_step() {
    split_screen(&PERFECT_DARK_3P);
}

#[test]
fn perfect_dark_2p_own_views_stay_in_step() {
    split_screen(&PERFECT_DARK_2P);
}

/// The games take minutes each: run them one at a time, not side by side.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The save states of the shared menus, by cart.
static SHARED_MENUS: Mutex<Option<HashMap<&'static str, Vec<u8>>>> = Mutex::new(None);

fn split_screen(g: &Game) {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = cart_path(g.cart) else {
        eprintln!("skipping: {} not found", g.cart);
        return;
    };
    let rom = std::fs::read(path).unwrap();
    let script = PadScript::parse(&for_players(g.script, g.players, g.shared_until)).unwrap();
    let time = std::time::Instant::now();

    // The plain machine (one machine at a time: quiet mode, no fans).
    let mut shared = SHARED_MENUS.lock().unwrap_or_else(|e| e.into_inner());
    let shared = shared.get_or_insert_with(HashMap::new);
    let start = if g.shared_until > 0 {
        let menus = shared.entry(g.cart).or_insert_with(|| {
            let all = PadScript::parse(&for_players(g.script, 4, g.shared_until)).unwrap();
            run(&rom, g, &all, SWITCH_ON, g.shared_until, false, Some(g.shared_until)).saved.unwrap()
        });
        Start { state: Some(menus.as_slice()), frame: g.shared_until }
    } else {
        SWITCH_ON
    };
    assert!(g.views_from == 0 || g.views_from >= g.shared_until);
    let plain = run(&rom, g, &script, start, g.frames, false, (g.views_from > 0).then_some(g.views_from));
    // The own-view machine: a copy of the plain one at `views_from`.
    let copy = plain.saved.as_deref().filter(|_| g.views_from > 0);
    let viewed = run(&rom, g, &script, Start { state: copy, frame: g.views_from }, g.frames, true, None);
    eprintln!("{}: both machines in {:.0?}", g.tag, time.elapsed());

    // 1. The machines are in exactly the same state on every single frame
    // (all of RDRAM, so the split screens too).
    let skip = (viewed.from - plain.from) as usize;
    if let Some(i) = (0..viewed.hashes.len()).find(|&i| plain.hashes[skip + i] != viewed.hashes[i]) {
        panic!("the machine with own views went out of step at frame {}", viewed.from + i as u64);
    }

    // 2. The own views: full size, and each is its own player's quarter.
    let out = std::env::var_os("NUS0_NETPLAY_OUT");
    let patch = Patch::parse(g.patch).unwrap();
    let layout = patch.layouts.iter().find(|l| l.views.len() == g.players).expect("a layout for this many players");
    // (Everything is checked before failing, so one run shows all problems.)
    let mut problems: Vec<String> = Vec::new();
    for (k, &f) in g.shots.iter().enumerate() {
        let split = &viewed.split[k];
        save(&out, &format!("{}_{f}_split.png", g.tag), split);
        for p in 0..g.players {
            let own = &viewed.views[k][p];
            save(&out, &format!("{}_{f}_p{}.png", g.tag, p + 1), own);
            let v = layout.views[p];
            let s = layout.scale as usize;
            if (own.0, own.1) != (v.w() as usize * s, v.h() as usize * s) {
                problems.push(format!("frame {f} player {}: own view is {}x{}", p + 1, own.0, own.1));
                continue;
            }
            let diffs: Vec<f64> =
                layout.views.iter().map(|q| quarter_difference(own, split, q.x0 as usize, q.y0 as usize)).collect();
            eprintln!("frame {f} player {}: difference to each quarter {diffs:.1?}", p + 1);
            // Shrunk down it's close to its own quarter (not exact: it was
            // drawn again with 4x the detail), and clearly closer to it than
            // to any other player's.
            let mine = diffs[p];
            if mine >= 12.0 {
                problems.push(format!("frame {f} player {}: own view doesn't match its quarter ({mine:.1})", p + 1));
            }
            for (q, d) in diffs.iter().enumerate() {
                if q != p && *d * 0.75 <= mine {
                    problems.push(format!("frame {f} player {}: own view looks like player {}'s", p + 1, q + 1));
                }
            }
        }
    }
    // The own view was off in the menus, came on as the match started, and
    // then stayed on for every frame.
    for p in 0..g.players {
        let on = &viewed.on[p];
        let first = on.iter().position(|&o| o).expect("own view never came on");
        let first_frame = viewed.from + first as u64;
        eprintln!("player {}: own view on from frame {first_frame}", p + 1);
        if !(g.match_from..g.match_from + 100).contains(&first_frame) {
            problems.push(format!("player {}: own view came on at frame {first_frame}", p + 1));
        }
        if let Some(off) = on[first..].iter().position(|&o| !o) {
            problems.push(format!("player {}: own view went off at frame {}", p + 1, first_frame + off as u64));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
