//! RSP tests against results recorded on a real Nintendo 64.
//!
//! rasky's r64emu project has a set of "golden" RSP tests: for each one there's
//! - `<name>.rsp`: a tiny RSP program (already assembled)
//! - `<name>.toml`: a list of test cases, each with the input words for DMEM
//! - `<name>.golden`: what a real N64 wrote back to DMEM for each case
//!
//! We only use their test DATA (the programs, inputs and the recorded answers),
//! never their emulator code. They're downloaded into tests/roms/r64emu (that
//! folder isn't in git). If it's missing, the test just says so and passes.
//!
//! The recipe for each case is the same as on the real machine:
//! put the program in IMEM, the inputs at DMEM 0, start the RSP at PC 0,
//! wait for it to BREAK, then compare DMEM from 0x800 onwards with the recording.
//! The RSP is NOT reset between cases of one file (the hardware wasn't either).
//!
//! Run with `cargo test --test rsp_vectors -- --nocapture` to see the counts.

use nus0::rsp::Rsp;
use std::fs;
use std::path::Path;

/// One test file, read from its .toml.
struct Suite {
    output_size: usize,
    cases: Vec<(String, Vec<u32>)>,
}

/// How many bytes one entry of input_desc/output_desc takes ("v128:x" = 16, "u32:x" = 4).
fn desc_size(desc: &str) -> usize {
    match desc.split(':').next().unwrap_or("") {
        "v128" => 16,
        "u32" => 4,
        "u16" => 2,
        "u8" => 1,
        other => panic!("unknown desc type {other}"),
    }
}

/// Read a number like 0x1234_5678 or 42.
fn parse_number(word: &str) -> Option<u32> {
    let w = word.trim().replace('_', "");
    if w.is_empty() {
        return None;
    }
    if let Some(hex) = w.strip_prefix("0x").or_else(|| w.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        w.parse::<i64>().ok().map(|v| v as u32)
    }
}

/// A tiny reader for just the bits of TOML these files use.
fn parse_suite(text: &str) -> Suite {
    let mut output_size = 0;
    let mut cases: Vec<(String, Vec<u32>)> = Vec::new();
    // Which list we're in the middle of reading, if any.
    #[derive(PartialEq)]
    enum In {
        Nothing,
        OutputDesc,
        OtherList,
        Input,
        Code,
    }
    let mut state = In::Nothing;
    for raw in text.lines() {
        let line = raw.trim();
        if state == In::Code {
            if line.contains("\"\"\"") {
                state = In::Nothing;
            }
            continue;
        }
        // Drop comments (only outside of the program text, which we skip anyway).
        let line = match line.find('#') {
            Some(i) => line[..i].trim(),
            None => line,
        };
        match state {
            In::Nothing => {
                if line.starts_with("rsp_code") {
                    // The program's source: skip it, unless it opens and closes on one line.
                    if line.matches("\"\"\"").count() < 2 {
                        state = In::Code;
                    }
                } else if line.starts_with("output_desc") {
                    state = In::OutputDesc;
                } else if line.starts_with("input_desc") {
                    state = In::OtherList;
                } else if line == "[[test]]" {
                    cases.push((String::new(), Vec::new()));
                } else if line.starts_with("name") {
                    let name = line.split('"').nth(1).unwrap_or("").to_string();
                    cases.last_mut().expect("name outside a test").0 = name;
                } else if line.starts_with("input") {
                    state = In::Input;
                    let after = &line[line.find('[').unwrap() + 1..];
                    let (body, closed) = match after.find(']') {
                        Some(i) => (&after[..i], true),
                        None => (after, false),
                    };
                    for w in body.split(',') {
                        if let Some(n) = parse_number(w) {
                            cases.last_mut().unwrap().1.push(n);
                        }
                    }
                    if closed {
                        state = In::Nothing;
                    }
                }
                // Lists that open and close on the same line.
                if (state == In::OutputDesc || state == In::OtherList) && line.contains(']') {
                    if state == In::OutputDesc {
                        for part in line.split('"').skip(1).step_by(2) {
                            output_size += desc_size(part);
                        }
                    }
                    state = In::Nothing;
                }
            }
            In::OutputDesc | In::OtherList => {
                if state == In::OutputDesc {
                    for part in line.split('"').skip(1).step_by(2) {
                        output_size += desc_size(part);
                    }
                }
                if line.contains(']') {
                    state = In::Nothing;
                }
            }
            In::Input => {
                let (body, closed) = match line.find(']') {
                    Some(i) => (&line[..i], true),
                    None => (line, false),
                };
                for w in body.split(',') {
                    if let Some(n) = parse_number(w) {
                        cases.last_mut().unwrap().1.push(n);
                    }
                }
                if closed {
                    state = In::Nothing;
                }
            }
            In::Code => unreachable!(),
        }
    }
    Suite { output_size, cases }
}

/// Run one suite. Returns (passed, total) and prints the first few differences.
fn run_suite(dir: &Path, name: &str) -> (usize, usize) {
    let toml = fs::read_to_string(dir.join(format!("{name}.toml"))).unwrap();
    let code = fs::read(dir.join(format!("{name}.rsp"))).unwrap();
    let golden = fs::read(dir.join(format!("{name}.golden"))).unwrap();
    let suite = parse_suite(&toml);
    assert!(suite.output_size > 0, "{name}: no outputs?");
    assert_eq!(golden.len(), suite.output_size * suite.cases.len(), "{name}: golden size");

    let mut rsp = Rsp::new();
    rsp.imem_mut()[..code.len()].copy_from_slice(&code);
    let mut passed = 0;
    let mut shown = 0;
    for (n, (case_name, input)) in suite.cases.iter().enumerate() {
        for (i, w) in input.iter().enumerate() {
            rsp.write_mem(4 * i as u32, *w);
        }
        rsp.set_pc(0);
        rsp.write_reg(0x0404_0010, 1 | (1 << 2), &mut []); // clear HALT and BROKE
        rsp.run_until_halt(&mut [], 1_000_000);
        let want = &golden[n * suite.output_size..(n + 1) * suite.output_size];
        let got = &rsp.dmem()[0x800..0x800 + suite.output_size];
        if want == got {
            passed += 1;
        } else if shown < 3 {
            shown += 1;
            println!("  {name} / {case_name}: MISMATCH");
            for (k, (w, g)) in want.chunks(4).zip(got.chunks(4)).enumerate() {
                if w != g {
                    println!("    offset 0x{:03X}: want {:02X?} got {:02X?}", k * 4, w, g);
                }
            }
        }
    }
    (passed, suite.cases.len())
}

#[test]
fn rasky_golden_vectors() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/roms/r64emu/tests/gengolden");
    if !dir.exists() {
        println!("skipping: {} not downloaded", dir.display());
        return;
    }
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            // Only the .toml files that come with a program and a recording.
            if p.extension()? != "toml" || !p.with_extension("golden").exists() {
                return None;
            }
            Some(p.file_stem()?.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    let (mut all_pass, mut all_total, mut suites_ok) = (0, 0, 0);
    for name in &names {
        let (p, t) = run_suite(&dir, name);
        println!("{name:>10}: {p}/{t}");
        all_pass += p;
        all_total += t;
        if p == t {
            suites_ok += 1;
        }
    }
    println!("rasky golden RSP vectors: {all_pass}/{all_total} cases, {suites_ok}/{} suites fully passing", names.len());
    assert_eq!(all_pass, all_total);
}
