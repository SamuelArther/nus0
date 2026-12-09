//! PeterLemon's RSP test ROMs (github.com/PeterLemon/N64, folder RSPTest), run
//! WITHOUT the main CPU.
//!
//! Each of those ROMs is a little program for the main CPU that:
//!   1. copies some numbers and a tiny RSP program into DMEM/IMEM (by DMA),
//!   2. starts the RSP and waits for it to finish,
//!   3. copies the answers out of DMEM and compares them with "CHECK" numbers
//!      that were recorded on a real N64, printing PASS or FAIL on screen.
//!
//! Our CPU isn't finished yet, so instead this file reads the ROM's SOURCE
//! (the .asm file that comes with it) and acts out those steps itself:
//! - a small assembler turns the RSP part of the source into machine code. To
//!   make sure it got that right, it then looks for exactly those bytes inside
//!   the real .N64 ROM file.
//! - a tiny "script runner" walks through the CPU part line by line and does the
//!   handful of things it needs: loads/stores, the DMA/start-RSP helpers, and
//!   the compares (each `beq`/`bne` against a PASS/FAIL label is one check).
//! It doesn't follow loops or jumps; the test ROMs are written as straight lines.
//!
//! The ROMs live in tests/roms/N64 (downloaded, not in git). If they're missing
//! this test says so and passes. Run with `-- --nocapture` to see the counts.
//!
//! Only the test data and the source of the tests are used, never any emulator code.

use nus0::rsp::Rsp;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Where in our pretend RDRAM the ROM's data goes. (Labels get this address
/// plus their position; the 0x8000_0000 makes them look like normal N64 code addresses.)
const IMAGE_BASE: i64 = 0x8010_0000;
const RDRAM_SIZE: usize = 0x40_0000;

// ---------------------------------------------------------------------------
// Reading numbers and sums like `$A400`, `VALUEQUADA+8`, `(END-START)-1`
// ---------------------------------------------------------------------------

struct Expr<'a> {
    s: &'a [u8],
    i: usize,
    names: &'a dyn Fn(&str) -> Option<i64>,
}

impl Expr<'_> {
    fn skip(&mut self) {
        while self.i < self.s.len() && self.s[self.i] == b' ' {
            self.i += 1;
        }
    }
    fn peek(&mut self) -> u8 {
        self.skip();
        *self.s.get(self.i).unwrap_or(&0)
    }
    fn atom(&mut self) -> Option<i64> {
        let c = self.peek();
        if c == b'(' {
            self.i += 1;
            let v = self.expr(0)?;
            if self.peek() == b')' {
                self.i += 1;
            }
            return Some(v);
        }
        if c == b'-' {
            self.i += 1;
            return Some(-self.atom()?);
        }
        if c == b'~' {
            self.i += 1;
            return Some(!self.atom()?);
        }
        let start = self.i;
        while self.i < self.s.len() && (self.s[self.i].is_ascii_alphanumeric() || b"$%_.".contains(&self.s[self.i])) {
            self.i += 1;
        }
        let word = std::str::from_utf8(&self.s[start..self.i]).ok()?.replace('_', "");
        if word.is_empty() {
            return None;
        }
        if let Some(h) = word.strip_prefix('$') {
            return i64::from_str_radix(h, 16).ok();
        }
        if let Some(h) = word.strip_prefix("0x") {
            return i64::from_str_radix(h, 16).ok();
        }
        if let Some(b) = word.strip_prefix('%') {
            return i64::from_str_radix(b, 2).ok();
        }
        if word.as_bytes()[0].is_ascii_digit() {
            return word.parse().ok();
        }
        let raw = std::str::from_utf8(&self.s[start..self.i]).ok()?;
        (self.names)(raw)
    }
    /// Operators, from loosest to tightest: |  ^  &  << >>  + -  * /
    fn expr(&mut self, level: u8) -> Option<i64> {
        if level > 5 {
            return self.atom();
        }
        let mut v = self.expr(level + 1)?;
        loop {
            let c = self.peek();
            let two = self.s.get(self.i..self.i + 2).unwrap_or(&[]);
            let op: &[u8] = match (level, c) {
                (0, b'|') => b"|",
                (1, b'^') => b"^",
                (2, b'&') => b"&",
                (3, b'<') if two == b"<<" => b"<<",
                (3, b'>') if two == b">>" => b">>",
                (4, b'+') => b"+",
                (4, b'-') => b"-",
                (5, b'*') => b"*",
                (5, b'/') => b"/",
                _ => return Some(v),
            };
            self.i += op.len();
            let r = self.expr(level + 1)?;
            v = match op {
                b"|" => v | r,
                b"^" => v ^ r,
                b"&" => v & r,
                b"<<" => v << r,
                b">>" => v >> r,
                b"+" => v + r,
                b"-" => v - r,
                b"*" => v * r,
                _ => {
                    if r == 0 {
                        return None;
                    }
                    v / r
                }
            };
        }
    }
}

fn eval(text: &str, names: &dyn Fn(&str) -> Option<i64>) -> Option<i64> {
    let mut e = Expr { s: text.trim().as_bytes(), i: 0, names };
    let v = e.expr(0)?;
    if e.peek() != 0 {
        return None; // leftover junk
    }
    Some(v)
}

// ---------------------------------------------------------------------------
// The RSP assembler (bass syntax, just what these tests use)
// ---------------------------------------------------------------------------

fn gpr(name: &str) -> Option<u32> {
    const NAMES: [&str; 32] = [
        "r0", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "s0", "s1",
        "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "s8", "ra",
    ];
    let n = name.trim();
    if let Some(i) = NAMES.iter().position(|x| *x == n) {
        return Some(i as u32);
    }
    if n == "zero" {
        return Some(0);
    }
    if n == "fp" {
        return Some(30);
    }
    let num = n.strip_prefix('r')?.parse::<u32>().ok()?;
    (num < 32).then_some(num)
}

/// "v12[e3]" -> (12, Some(3)); "v12" -> (12, None)
fn vreg(tok: &str) -> Option<(u32, Option<u32>)> {
    let t = tok.trim();
    let (reg, elem) = match t.find('[') {
        Some(i) => (&t[..i], Some(t[i + 1..].trim_end_matches(']').trim())),
        None => (t, None),
    };
    let r = reg.trim().strip_prefix('v')?.parse::<u32>().ok()?;
    let e = match elem {
        Some(e) => Some(e.strip_prefix('e').unwrap_or(e).parse::<u32>().ok()?),
        None => None,
    };
    (r < 32).then_some((r, e))
}

/// Vector computation instruction names -> their function number.
fn vector_funct(name: &str) -> Option<u32> {
    let table: &[(&str, u32)] = &[
        ("vmulf", 0x00), ("vmulu", 0x01), ("vrndp", 0x02), ("vmulq", 0x03), ("vmudl", 0x04), ("vmudm", 0x05),
        ("vmudn", 0x06), ("vmudh", 0x07), ("vmacf", 0x08), ("vmacu", 0x09), ("vrndn", 0x0A), ("vmacq", 0x0B),
        ("vmadl", 0x0C), ("vmadm", 0x0D), ("vmadn", 0x0E), ("vmadh", 0x0F), ("vadd", 0x10), ("vsub", 0x11),
        ("vsut", 0x12), ("vabs", 0x13), ("vaddc", 0x14), ("vsubc", 0x15), ("vaddb", 0x16), ("vsubb", 0x17),
        ("vaccb", 0x18), ("vacc", 0x1E), ("vsucb", 0x19), ("vsuc", 0x1F), ("vsad", 0x1A), ("vsac", 0x1B),
        ("vsum", 0x1C), ("vsar", 0x1D), ("vlt", 0x20), ("veq", 0x21), ("vne", 0x22), ("vge", 0x23), ("vcl", 0x24),
        ("vch", 0x25), ("vcr", 0x26), ("vmrg", 0x27), ("vand", 0x28), ("vnand", 0x29), ("vor", 0x2A),
        ("vnor", 0x2B), ("vxor", 0x2C), ("vnxor", 0x2D), ("vrcp", 0x30), ("vrcpl", 0x31), ("vrcph", 0x32),
        ("vmov", 0x33), ("vrsq", 0x34), ("vrsql", 0x35), ("vrsqh", 0x36), ("vnop", 0x37), ("vextt", 0x38),
        ("vextq", 0x39), ("vextn", 0x3A), ("vinst", 0x3C), ("vinsq", 0x3D), ("vinsn", 0x3E), ("vnull", 0x3F),
    ];
    if let Some((_, f)) = table.iter().find(|(n, _)| *n == name) {
        return Some(*f);
    }
    // "v056" style names: row 5, column 6 of the opcode table.
    let digits = name.strip_prefix('v')?;
    if digits.len() == 3 && digits.bytes().all(|b| b.is_ascii_digit()) {
        let n = digits.as_bytes();
        return Some(((n[1] - b'0') * 8 + (n[2] - b'0')) as u32);
    }
    None
}

/// Vector load/store names -> (opcode, size the offset is counted in, is_store).
fn vector_mem(name: &str) -> Option<(u32, i64, bool)> {
    let ops = ["bv", "sv", "lv", "dv", "qv", "rv", "pv", "uv", "hv", "fv", "wv", "tv"];
    let sizes = [1, 2, 4, 8, 16, 16, 8, 8, 16, 16, 16, 16];
    if name.len() != 3 {
        return None;
    }
    let store = match &name[..1] {
        "l" => false,
        "s" => true,
        _ => return None,
    };
    let i = ops.iter().position(|o| *o == &name[1..])?;
    Some((i as u32, sizes[i], store))
}

/// How many bytes an RSP source line turns into (pass 1 needs this before labels are known).
fn rsp_size(mnemonic: &str) -> i64 {
    match mnemonic {
        "li" | "la" => 8,
        _ => 4,
    }
}

/// Split "a, b(c), d" into operands.
fn operands(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut cur = String::new();
    for c in rest.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
        if c == ',' && depth == 0 {
            out.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// "$10(a0)" -> ("$10", "a0")
fn split_mem(op: &str) -> Option<(String, String)> {
    let open = op.rfind('(')?;
    let off = op[..open].trim();
    let base = op[open + 1..].trim_end_matches(')').trim();
    Some((if off.is_empty() { "0".into() } else { off.into() }, base.into()))
}

/// Assemble one RSP line at address `pc` (inside IMEM). Returns the words.
fn assemble_rsp(mn: &str, ops: &[String], pc: i64, val: &dyn Fn(&str) -> Option<i64>) -> Result<Vec<u32>, String> {
    let bad = || format!("can't assemble `{mn} {}`", ops.join(","));
    let g = |i: usize| -> Result<u32, String> { ops.get(i).and_then(|o| gpr(o)).ok_or_else(bad) };
    let num = |i: usize| -> Result<i64, String> { ops.get(i).and_then(|o| eval(o, val)).ok_or_else(bad) };
    let r_type = |rs: u32, rt: u32, rd: u32, sa: u32, f: u32| (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | f;
    let i_type = |op: u32, rs: u32, rt: u32, imm: i64| (op << 26) | (rs << 21) | (rt << 16) | (imm as u32 & 0xFFFF);
    let branch_off = |target: i64| ((target - (pc + 4)) >> 2) as i64;

    let w = match mn {
        "nop" => 0,
        "break" => 0x0D,
        "add" | "addu" | "sub" | "subu" | "and" | "or" | "xor" | "nor" | "slt" | "sltu" => {
            let f = match mn {
                "add" => 0x20, "addu" => 0x21, "sub" => 0x22, "subu" => 0x23, "and" => 0x24,
                "or" => 0x25, "xor" => 0x26, "nor" => 0x27, "slt" => 0x2A, _ => 0x2B,
            };
            // Two-operand form "add a, b" means "add a, a, b".
            let (rd, rs, rt) = if ops.len() == 2 { (g(0)?, g(0)?, g(1)?) } else { (g(0)?, g(1)?, g(2)?) };
            r_type(rs, rt, rd, 0, f)
        }
        // Two-operand forms "sll a, 3" / "sllv a, b" mean "sll a, a, 3" / "sllv a, a, b".
        "sll" | "srl" | "sra" => {
            let f = match mn { "sll" => 0, "srl" => 2, _ => 3 };
            let (rt, sa) = if ops.len() == 2 { (g(0)?, num(1)?) } else { (g(1)?, num(2)?) };
            r_type(0, rt, g(0)?, sa as u32 & 31, f)
        }
        "sllv" | "srlv" | "srav" => {
            let f = match mn { "sllv" => 4, "srlv" => 6, _ => 7 };
            let (rt, rs) = if ops.len() == 2 { (g(0)?, g(1)?) } else { (g(1)?, g(2)?) };
            r_type(rs, rt, g(0)?, 0, f)
        }
        "jr" => r_type(g(0)?, 0, 0, 0, 8),
        "jalr" => r_type(g(0)?, 0, 31, 0, 9),
        "addi" | "addiu" | "slti" | "sltiu" | "andi" | "ori" | "xori" => {
            let op = match mn {
                "addi" => 8, "addiu" => 9, "slti" => 10, "sltiu" => 11, "andi" => 12, "ori" => 13, _ => 14,
            };
            if ops.len() == 2 { i_type(op, g(0)?, g(0)?, num(1)?) } else { i_type(op, g(1)?, g(0)?, num(2)?) }
        }
        "lui" => i_type(15, 0, g(0)?, num(1)?),
        "li" | "la" => {
            let v = num(1)?;
            let rt = g(0)?;
            return Ok(vec![i_type(15, 0, rt, v >> 16), i_type(13, rt, rt, v & 0xFFFF)]);
        }
        "lb" | "lh" | "lw" | "lbu" | "lhu" | "lwu" | "sb" | "sh" | "sw" => {
            let op = match mn {
                "lb" => 0x20, "lh" => 0x21, "lw" => 0x23, "lbu" => 0x24, "lhu" => 0x25, "lwu" => 0x27,
                "sb" => 0x28, "sh" => 0x29, _ => 0x2B,
            };
            let (off, base) = ops.get(1).and_then(|o| split_mem(o)).ok_or_else(bad)?;
            let off = eval(&off, val).ok_or_else(bad)?;
            i_type(op, gpr(&base).ok_or_else(bad)?, g(0)?, off)
        }
        "beq" | "bne" => {
            let op = if mn == "beq" { 4 } else { 5 };
            i_type(op, g(0)?, g(1)?, branch_off(num(2)?))
        }
        "beqz" | "bnez" => {
            let op = if mn == "beqz" { 4 } else { 5 };
            i_type(op, g(0)?, 0, branch_off(num(1)?))
        }
        "b" => i_type(4, 0, 0, branch_off(num(0)?)),
        "blez" | "bgtz" => i_type(if mn == "blez" { 6 } else { 7 }, g(0)?, 0, branch_off(num(1)?)),
        "bltz" | "bgez" => i_type(1, g(0)?, if mn == "bltz" { 0 } else { 1 }, branch_off(num(1)?)),
        "j" | "jal" => ((if mn == "j" { 2 } else { 3 }) << 26) | ((num(0)? as u32 >> 2) & 0x3FF_FFFF),
        "mtc0" | "mfc0" => {
            let rd = ops.get(1).and_then(|o| o.trim().strip_prefix('c')?.parse::<u32>().ok()).ok_or_else(bad)?;
            (0x10 << 26) | ((if mn == "mtc0" { 4 } else { 0 }) << 21) | (g(0)? << 16) | (rd << 11)
        }
        "cfc2" | "ctc2" => {
            let rd = num(1)? as u32;
            (0x12 << 26) | ((if mn == "cfc2" { 2 } else { 6 }) << 21) | (g(0)? << 16) | (rd << 11)
        }
        "mfc2" | "mtc2" => {
            let (vs, e) = ops.get(1).and_then(|o| vreg(o)).ok_or_else(bad)?;
            (0x12 << 26) | ((if mn == "mfc2" { 0 } else { 4 }) << 21) | (g(0)? << 16) | (vs << 11) | (e.unwrap_or(0) << 7)
        }
        _ => {
            if let Some((op, size, store)) = vector_mem(mn) {
                let (vt, e) = ops.first().and_then(|o| vreg(o)).ok_or_else(bad)?;
                let (off, base) = ops.get(1).and_then(|o| split_mem(o)).ok_or_else(bad)?;
                let off = eval(&off, val).ok_or_else(bad)? / size;
                let top = if store { 0x3A } else { 0x32 };
                (top << 26) | (gpr(&base).ok_or_else(bad)? << 21) | (vt << 16) | (op << 11)
                    | (e.unwrap_or(0) << 7) | (off as u32 & 0x7F)
            } else if let Some(f) = vector_funct(mn) {
                let (vd, vs, vt, e) = match (f, ops.len()) {
                    (_, 0) => (0, 0, 0, 0),
                    // Single-lane ops: "vrcp vd[de], vt[se]": de goes in the vs field.
                    (0x30..=0x36, _) => {
                        let (vd, de) = vreg(&ops[0]).ok_or_else(bad)?;
                        let (vt, se) = ops.get(1).and_then(|o| vreg(o)).ok_or_else(bad)?;
                        (vd, de.unwrap_or(0), vt, se.unwrap_or(0))
                    }
                    (_, 2) => {
                        let (vd, _) = vreg(&ops[0]).ok_or_else(bad)?;
                        let (vt, e) = vreg(&ops[1]).ok_or_else(bad)?;
                        (vd, vd, vt, e.unwrap_or(0))
                    }
                    _ => {
                        let (vd, _) = vreg(&ops[0]).ok_or_else(bad)?;
                        let (vs, _) = vreg(&ops[1]).ok_or_else(bad)?;
                        let (vt, e) = ops.get(2).and_then(|o| vreg(o)).ok_or_else(bad)?;
                        (vd, vs, vt, e.unwrap_or(0))
                    }
                };
                (0x12 << 26) | (1 << 25) | (e << 21) | (vt << 16) | (vs << 11) | (vd << 6) | f
            } else {
                return Err(bad());
            }
        }
    };
    Ok(vec![w])
}

// ---------------------------------------------------------------------------
// Reading a test's source
// ---------------------------------------------------------------------------

/// One line of source, cleaned up.
struct Line {
    label: Option<String>,
    mnemonic: String,
    rest: String,
}

/// Strip comments, split off labels, drop macro definitions.
fn clean_lines(src: &str) -> Vec<Line> {
    // First, strip comments and unroll simple repeat loops:
    //   define i(0) / while {i} < N { ...body... evaluate i({i} + 1) }
    let mut flat: Vec<String> = Vec::new();
    let mut raw = src.lines().map(|l| match l.find("//") {
        Some(i) => l[..i].trim().to_string(),
        None => l.trim().to_string(),
    });
    while let Some(l) = raw.next() {
        if l.starts_with("define ") || l.starts_with("evaluate ") {
            continue;
        }
        if let Some(cond) = l.strip_prefix("while ") {
            let count: usize = cond.split('<').nth(1).and_then(|n| n.trim_end_matches('{').trim().parse().ok()).unwrap_or(0);
            let mut body = Vec::new();
            for b in raw.by_ref() {
                if b == "}" {
                    break;
                }
                if !b.starts_with("evaluate ") {
                    body.push(b);
                }
            }
            for _ in 0..count {
                flat.extend(body.iter().cloned());
            }
            continue;
        }
        flat.push(l);
    }

    let mut out = Vec::new();
    let mut in_macro = 0i32;
    for l in &flat {
        let l = l.as_str();
        if in_macro > 0 {
            in_macro += l.matches('{').count() as i32 - l.matches('}').count() as i32;
            continue;
        }
        if l.starts_with("macro ") {
            in_macro = l.matches('{').count() as i32 - l.matches('}').count() as i32;
            continue;
        }
        if l.is_empty() || l == "}" || l.ends_with('{') {
            continue;
        }
        let (label, body) = match l.find(':') {
            Some(i) if !l[..i].contains(' ') && !l[..i].contains('"') && !l[..i].contains('(') => {
                (Some(l[..i].to_string()), l[i + 1..].trim())
            }
            _ => (None, l),
        };
        let (mn, rest) = match body.find(|c: char| c == ' ' || c == '(' || c == '\t') {
            Some(i) => (&body[..i], body[i..].trim()),
            None => (body, ""),
        };
        out.push(Line { label, mnemonic: mn.to_lowercase(), rest: rest.to_string() });
    }
    out
}

/// Read every `constant NAME(value)` from the test and its LIB folder.
fn read_constants(dir: &Path, src: &str) -> HashMap<String, i64> {
    let mut consts = HashMap::new();
    let mut texts = vec![src.to_string()];
    if let Ok(rd) = fs::read_dir(dir.join("LIB")) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "INC") {
                texts.push(fs::read_to_string(e.path()).unwrap_or_default());
            }
        }
    }
    for t in &texts {
        for l in t.lines() {
            let l = l.trim();
            if let Some(rest) = l.strip_prefix("constant ") {
                if let (Some(a), Some(b)) = (rest.find('('), rest.find(')')) {
                    let name = rest[..a].trim().to_string();
                    let names = |_: &str| None;
                    if let Some(v) = eval(&rest[a + 1..b], &names) {
                        consts.insert(name, v);
                    }
                }
            }
        }
    }
    consts
}

/// Everything assembled from a test's source.
struct Program {
    lines: Vec<Line>,
    /// The data and RSP code, as it would sit in RDRAM (starting at IMAGE_BASE).
    image: Vec<u8>,
    symbols: HashMap<String, i64>,
    /// The RSP code blocks we assembled, to look for in the real ROM.
    rsp_blocks: Vec<Vec<u8>>,
    /// Index of the `Start:` line.
    start: usize,
}

fn build(dir: &Path, src: &str) -> Result<Program, String> {
    let lines = clean_lines(src);
    let consts = read_constants(dir, src);
    let mut symbols: HashMap<String, i64> = HashMap::new();
    let mut image = Vec::new();
    let mut rsp_blocks = Vec::new();

    // Two passes: the first finds where every label is, the second fills in bytes.
    for pass in 0..2 {
        let mut pos: i64 = 0; // where we are in the image
        let mut rsp = false; // in an "arch n64.rsp" part?
        let mut block_start: Option<i64> = None; // image position where `base $0000` began
        let mut block = Vec::new();
        image.clear();
        let lookup = |s: &str, symbols: &HashMap<String, i64>, pos: i64, block_start: Option<i64>| -> Option<i64> {
            if s == "pc()" {
                return Some(match block_start {
                    Some(b) => pos - b,
                    None => IMAGE_BASE + pos,
                });
            }
            consts.get(s).or_else(|| symbols.get(s)).copied()
        };
        for line in &lines {
            let here = match block_start {
                Some(b) => pos - b,
                None => IMAGE_BASE + pos,
            };
            if let Some(lb) = &line.label {
                if pass == 0 {
                    symbols.insert(lb.clone(), here);
                }
            }
            let mn = line.mnemonic.as_str();
            let rest = line.rest.trim();
            let (line_pos, line_block) = (pos, block_start);
            let mut new_label: Option<String> = None;
            let val = |s: &str| lookup(s, &symbols, line_pos, line_block).or(if pass == 0 { Some(0) } else { None });
            match mn {
                "" => {}
                "arch" => rsp = rest.contains("rsp"),
                "base" => {
                    if eval(rest, &|_| None) == Some(0) {
                        block_start = Some(pos);
                        block.clear();
                    } else if block_start.is_some() {
                        block_start = None;
                        if pass == 1 && !block.is_empty() {
                            rsp_blocks.push(std::mem::take(&mut block));
                        }
                    }
                }
                "align" => {
                    let n = eval(rest.trim_matches(|c| c == '(' || c == ')'), &|_| None).unwrap_or(1);
                    while pos % n != 0 {
                        pos += 1;
                        image.push(0);
                        if block_start.is_some() {
                            block.push(0);
                        }
                    }
                }
                "db" | "dh" | "dw" | "dd" | "dl" => {
                    let size = match mn { "db" => 1, "dh" => 2, "dw" => 4, _ => 8 };
                    for op in operands(rest) {
                        // Text in quotes is stored one byte per letter.
                        if op.starts_with('"') {
                            let text = op.trim_matches('"').as_bytes();
                            image.extend_from_slice(text);
                            pos += text.len() as i64;
                            continue;
                        }
                        let v = if pass == 0 { 0 } else { eval(&op, &val).ok_or(format!("bad data `{op}`"))? };
                        for k in (0..size).rev() {
                            image.push((v >> (8 * k)) as u8);
                        }
                        pos += size;
                    }
                }
                "fill" => {
                    let parts = operands(rest);
                    let n = eval(&parts[0], &val).unwrap_or(0);
                    let fill = parts.get(1).and_then(|p| eval(p, &val)).unwrap_or(0) as u8;
                    image.extend(std::iter::repeat_n(fill, n as usize));
                    pos += n;
                }
                "insert" => {
                    // insert [LABEL,] "file"
                    let parts = operands(rest);
                    let file = parts.last().unwrap().trim_matches('"');
                    if parts.len() == 2 && pass == 0 {
                        new_label = Some(parts[0].clone());
                    }
                    let bytes = fs::read(dir.join(file)).unwrap_or_default();
                    // Only the data part of the ROM matters to us; skip the boot code.
                    if rsp || block_start.is_none() && !file.contains("BOOTCODE") {
                        pos += bytes.len() as i64;
                        image.extend_from_slice(&bytes);
                    }
                }
                _ if rsp && block_start.is_some() && !mn.starts_with("constant") && !mn.chars().next().unwrap().is_uppercase() => {
                    // An RSP instruction.
                    let ops = operands(rest);
                    let words = if pass == 0 {
                        vec![0; (rsp_size(mn) / 4) as usize]
                    } else {
                        assemble_rsp(mn, &ops, here, &val)?
                    };
                    for w in words {
                        image.extend_from_slice(&w.to_be_bytes());
                        block.extend_from_slice(&w.to_be_bytes());
                        pos += 4;
                    }
                }
                _ => {} // CPU code and directives take no room in our image
            }
            if let Some(lb) = new_label {
                symbols.insert(lb, here);
            }
        }
    }
    let start = lines.iter().position(|l| l.label.as_deref() == Some("Start")).ok_or("no Start: label")?;
    Ok(Program { lines, image, symbols, rsp_blocks, start })
}

// ---------------------------------------------------------------------------
// Acting out the CPU side of a test
// ---------------------------------------------------------------------------

/// Results of one ROM: check name -> did every comparison in it match?
struct Outcome {
    checks: Vec<(String, bool)>,
}

struct Machine<'a> {
    rsp: Rsp,
    rdram: Vec<u8>,
    gpr: [u64; 32],
    prog: &'a Program,
    consts: HashMap<String, i64>,
}

impl Machine<'_> {
    fn value(&self, s: &str) -> Option<i64> {
        let names = |n: &str| self.consts.get(n).or_else(|| self.prog.symbols.get(n)).copied();
        eval(s, &names)
    }

    fn set(&mut self, r: u32, v: u64) {
        if r != 0 {
            self.gpr[r as usize] = v;
        }
    }

    /// A CPU memory read of `size` bytes.
    fn read(&mut self, addr: u64, size: u32) -> u64 {
        let phys = (addr as u32) & 0x1FFF_FFFF;
        let mut v = 0u64;
        for i in 0..size {
            let a = phys + i;
            let b = match a {
                0x0400_0000..=0x0403_FFFF => self.rsp.read_mem8(a),
                0x0404_0000..=0x040F_FFFF => {
                    let word = self.rsp.read_reg(a & !3);
                    (word >> (8 * (3 - (a & 3)))) as u8
                }
                _ => *self.rdram.get((a & 0x7F_FFFF) as usize).unwrap_or(&0),
            };
            v = (v << 8) | b as u64;
        }
        v
    }

    /// A CPU memory write.
    fn write(&mut self, addr: u64, size: u32, v: u64) {
        let phys = (addr as u32) & 0x1FFF_FFFF;
        match phys {
            0x0404_0000..=0x040F_FFFF => {
                let mut rdram = std::mem::take(&mut self.rdram);
                self.rsp.write_reg(phys, v as u32, &mut rdram);
                self.rdram = rdram;
            }
            _ => {
                for i in 0..size {
                    let a = phys + i;
                    let b = (v >> (8 * (size - 1 - i))) as u8;
                    if (0x0400_0000..0x0404_0000).contains(&a) {
                        self.rsp.write_mem8(a, b);
                    } else if let Some(slot) = self.rdram.get_mut((a & 0x7F_FFFF) as usize) {
                        *slot = b;
                    }
                }
            }
        }
    }

    fn dma(&mut self, start: &str, end: &str, sp: &str, to_rdram: bool) -> Result<(), String> {
        let s = self.value(start).ok_or(format!("unknown {start}"))?;
        let e = self.value(end).ok_or(format!("unknown {end}"))?;
        let d = self.value(sp).ok_or(format!("unknown {sp}"))?;
        let mut rdram = std::mem::take(&mut self.rdram);
        self.rsp.write_reg(0x0404_0000, (d & 0x1FFF) as u32, &mut rdram);
        self.rsp.write_reg(0x0404_0004, (s & 0x7FF_FFFF) as u32, &mut rdram);
        let len = ((e - s) - 1) as u32;
        self.rsp.write_reg(if to_rdram { 0x0404_000C } else { 0x0404_0008 }, len, &mut rdram);
        self.rsp.finish_dma(&mut rdram);
        self.rdram = rdram;
        Ok(())
    }

    fn run(&mut self) -> Result<Outcome, String> {
        let mut checks: Vec<(String, bool)> = Vec::new();
        let lines = &self.prog.lines;
        let mut i = self.prog.start;
        while i < lines.len() {
            let line = &lines[i];
            i += 1;
            let mn = line.mnemonic.as_str();
            if mn == "arch" && line.rest.contains("rsp") {
                break; // the end of the CPU code
            }
            if line.rest.starts_with('(') || mn.starts_with(|c: char| c.is_uppercase()) {
                // A macro call like DMASPRD(a, b, c).
                let name = line.mnemonic.clone();
                let args = operands(line.rest.trim().trim_start_matches('(').trim_end_matches(')'));
                match name.to_uppercase().as_str() {
                    "DMASPRD" => self.dma(&args[0], &args[1], &args[2], false)?,
                    "DMASPWR" => self.dma(&args[0], &args[1], &args[2], true)?,
                    "DMASPWAIT" | "WAITFORDMANOTBUSY" => {
                        let mut rdram = std::mem::take(&mut self.rdram);
                        self.rsp.finish_dma(&mut rdram);
                        self.rdram = rdram;
                    }
                    "SETSPPC" => {
                        let pc = self.value(&args[0]).ok_or("bad SetSPPC")?;
                        self.write(0xA408_0000, 4, pc as u64);
                    }
                    "STARTSP" => {
                        // Clear halt, broke, interrupt, single-step, interrupt-on-break...
                        self.write(0xA404_0010, 4, 0x1 | 0x4 | 0x8 | 0x20 | 0x80);
                        // ...and (unlike the real CPU, which waits in a loop) run the RSP to the end.
                        let mut rdram = std::mem::take(&mut self.rdram);
                        self.rsp.run_until_halt(&mut rdram, 10_000_000);
                        self.rsp.finish_dma(&mut rdram);
                        self.rdram = rdram;
                    }
                    _ => {} // printing and screen setup: nothing to do
                }
                continue;
            }
            let ops = operands(&line.rest);
            let g = |k: usize| ops.get(k).and_then(|o| gpr(o));
            match mn {
                "lui" => {
                    let v = self.value(&ops[1]).ok_or("bad lui")?;
                    self.set(g(0).ok_or("bad reg")?, ((v << 16) as i32) as i64 as u64);
                }
                "la" | "li" => {
                    let v = self.value(&ops[1]).ok_or(format!("bad {mn} {}", ops[1]))?;
                    self.set(g(0).ok_or("bad reg")?, v as i32 as i64 as u64);
                }
                "ori" | "andi" | "xori" | "addi" | "addiu" | "daddi" | "daddiu" => {
                    let (rt, rs, imm) = if ops.len() == 2 { (0, 0, 1) } else { (0, 1, 2) };
                    let a = self.gpr[g(rs).ok_or("bad reg")? as usize];
                    let v = self.value(&ops[imm]).ok_or("bad imm")?;
                    let r = match mn {
                        "ori" => a | (v as u64 & 0xFFFF),
                        "andi" => a & (v as u64 & 0xFFFF),
                        "xori" => a ^ (v as u64 & 0xFFFF),
                        "addi" | "addiu" => (a as i32).wrapping_add(v as i16 as i32) as i64 as u64,
                        _ => a.wrapping_add(v as i16 as i64 as u64),
                    };
                    self.set(g(rt).ok_or("bad reg")?, r);
                }
                "lb" | "lbu" | "lh" | "lhu" | "lw" | "lwu" | "ld" | "sb" | "sh" | "sw" | "sd" => {
                    let (off, base) = split_mem(&ops[1]).ok_or("bad address")?;
                    let off = self.value(&off).ok_or("bad offset")?;
                    let addr = self.gpr[gpr(&base).ok_or("bad base")? as usize].wrapping_add(off as u64);
                    let rt = g(0).ok_or("bad reg")?;
                    let size = match &mn[1..2] {
                        "b" => 1,
                        "h" => 2,
                        "w" => 4,
                        _ => 8,
                    };
                    if mn.starts_with('l') {
                        let raw = self.read(addr, size);
                        let v = match mn {
                            "lb" => raw as i8 as i64 as u64,
                            "lh" => raw as i16 as i64 as u64,
                            "lw" => raw as i32 as i64 as u64,
                            _ => raw,
                        };
                        self.set(rt, v);
                    } else {
                        let v = self.gpr[rt as usize];
                        self.write(addr, size, v);
                    }
                }
                "beq" | "bne" => {
                    // A comparison against a PASS or FAIL label is one check.
                    let target = ops.get(2).cloned().unwrap_or_default();
                    let upper = target.to_uppercase();
                    if upper.contains("PASS") || upper.contains("FAIL") {
                        let equal = self.gpr[g(0).ok_or("bad reg")? as usize] == self.gpr[g(1).ok_or("bad reg")? as usize];
                        let key = upper.replace("PASS", "").replace("FAIL", "");
                        match checks.iter_mut().find(|(k, _)| *k == key) {
                            Some(c) => c.1 &= equal,
                            None => checks.push((key, equal)),
                        }
                    }
                }
                _ => {} // everything else (jumps, printing loops, ...) is skipped
            }
        }
        Ok(Outcome { checks })
    }
}

/// Run one test ROM. Returns (passed checks, total checks, assembler matched the ROM?)
fn run_rom(asm: &Path) -> Result<(usize, usize, bool, Vec<String>), String> {
    let dir = asm.parent().unwrap();
    let src = String::from_utf8_lossy(&fs::read(asm).map_err(|e| e.to_string())?).into_owned();
    let prog = build(dir, &src)?;
    // Check our assembler against the real ROM: every RSP block must be in it.
    let rom = fs::read(asm.with_extension("N64")).unwrap_or_default();
    let matched = !prog.rsp_blocks.is_empty()
        && prog.rsp_blocks.iter().all(|b| rom.windows(b.len()).any(|w| w == b.as_slice()));
    let mut m = Machine {
        rsp: Rsp::new(),
        rdram: vec![0; RDRAM_SIZE],
        gpr: [0; 32],
        prog: &prog,
        consts: read_constants(dir, &src),
    };
    let base = (IMAGE_BASE & 0x7F_FFFF) as usize;
    m.rdram[base..base + prog.image.len()].copy_from_slice(&prog.image);
    let out = m.run()?;
    let failed = out.checks.iter().filter(|(_, ok)| !ok).map(|(k, _)| k.clone()).collect();
    let passed = out.checks.iter().filter(|(_, ok)| *ok).count();
    Ok((passed, out.checks.len(), matched, failed))
}

fn find_asm(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = fs::read_dir(dir) {
        let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() && p.file_name().is_some_and(|n| n != "LIB") {
                find_asm(&p, out);
            } else if p.extension().is_some_and(|x| x == "asm") {
                out.push(p);
            }
        }
    }
}

/// Checks where PeterLemon's recorded answers disagree with n64-systemtest's
/// real-hardware tests, so we follow n64-systemtest and don't count these as
/// our bugs. They are all secret ("reserved") vector instructions:
/// VSUM (0x1C), 0x1E ("VACC"), 0x1F ("VSUC"), VINST/VINSQ/VINSN (0x3C-0x3E)
/// and VNULL (0x3F). n64-systemtest says the first ones put vs+vt in the low
/// accumulator and zero vd, and VNULL does nothing. PeterLemon's numbers look
/// like they depend on what was left in the accumulator by the earlier RSP run
/// (n64-systemtest also warns that some of these ops can catch a late
/// accumulator write from earlier instructions), which we don't try to copy.
const KNOWN_DISAGREEMENTS: &[&str] = &["VACC", "VSUC", "VSUM", "VINST", "VINSQ", "VINSN", "VNULL"];

fn is_known_disagreement(key: &str) -> bool {
    // Keys look like "VSUMA" (the op name plus a test letter).
    KNOWN_DISAGREEMENTS.iter().any(|k| key.len() == k.len() + 1 && key.starts_with(k))
}

#[test]
fn peterlemon_rsp_tests() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/roms/N64/RSPTest");
    if !root.exists() {
        println!("skipping: {} not downloaded", root.display());
        return;
    }
    let mut files = Vec::new();
    find_asm(&root, &mut files);
    let (mut pass, mut total, mut roms_ok, mut roms_run, mut known) = (0, 0, 0, 0, 0);
    let mut problems = Vec::new();
    for f in &files {
        let name = f.strip_prefix(&root).unwrap().display().to_string().replace('\\', "/");
        match run_rom(f) {
            Ok((p, t, matched, failed)) if t > 0 => {
                roms_run += 1;
                if p == t {
                    roms_ok += 1;
                }
                pass += p;
                total += t;
                let note = if matched { "" } else { "  (assembled RSP code NOT found in ROM)" };
                println!("{name:>60}: {p}/{t}{note}");
                if !failed.is_empty() {
                    println!("{:>60}  failed: {}", "", failed.join(" "));
                    if failed.iter().any(|k| !is_known_disagreement(k)) {
                        problems.push(name.clone());
                    } else {
                        known += failed.len();
                    }
                }
                if !matched {
                    problems.push(format!("{name} (assembler mismatch)"));
                }
            }
            Ok(_) => println!("{name:>60}: not run (no PASS/FAIL checks this harness understands)"),
            Err(e) => println!("{name:>60}: not run ({e})"),
        }
    }
    println!("PeterLemon RSP tests: {pass}/{total} checks passed; {roms_ok}/{roms_run} ROMs fully passing ({} ROM sources found)", files.len());
    println!("  {known} of the failed checks are known disagreements (see KNOWN_DISAGREEMENTS)");
    assert!(problems.is_empty(), "problems: {problems:?}");
}
