//! Save states: a snapshot of every chip at one instant, so you can jump back to it later.
//!
//! The file is a tree of NAMED pieces: "cpu" holds "pc", "regs", "hi" and so on. Every value
//! is stored with its name and its size. Loading looks each name up, so:
//!   - a field that's new since the state was made just keeps its normal starting value,
//!   - a field that no longer exists is skipped,
//!   - nothing depends on the order things are stored in.
//!
//! Loading an older state in a newer NUS0:
//!   - Because everything goes by name, adding fields never breaks old states.
//!   - If a field is ever renamed, moved or changes meaning, bump VERSION and add a step to
//!     `upgrade` that turns the old layout into the new one. Old states get upgraded, never
//!     refused. (Only a state from a NEWER NUS0 is refused.)
//!   - (PSXP keeps a version-1 state in its repo to prove this. NUS0 can't: a state holds the
//!     game's RAM, and game data never goes in the repo.)
//!
//! A state is the whole machine except the cartridge ROM (and the PIF boot ROM): CPU (with
//! its caches and TLB), RDRAM, the RSP, the RDP (with TMEM and the hidden RDRAM bits), the
//! VI/AI/PI/SI/MI, the PIF (controllers, accessories, EEPROM, clock) and the cartridge's
//! save memory. Loading it and running gives exactly what running on from the save gives
//! (tests/savestate.rs checks that frame for frame).
//!
//! Every chip lists its fields with `snap!` (at the bottom of its own file). The list has to
//! name EVERY field, either to save it or to skip it: if someone adds a field to a chip and
//! forgets the list, the program doesn't compile. That's how save states stay complete.

use std::collections::VecDeque;

pub const VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"NUS0STAT";
/// The same, not squashed: bigger, but much quicker to make (for rewind and netplay,
/// which save every frame and never write the file anywhere).
const MAGIC_RAW: &[u8; 8] = b"NUS0STRW";

/// Something that can be put in a save state and read back.
pub trait Snap {
    fn save(&self, out: &mut Vec<u8>);
    /// Read it back. If the data doesn't fit (wrong size: it was something else in an older
    /// version), leave the value as it is.
    fn load(&mut self, data: &[u8]);
}

/// Plain numbers: stored as their little-endian bytes.
pub trait Prim: Copy {
    const SIZE: usize;
    fn put(&self, out: &mut Vec<u8>);
    fn get(b: &[u8]) -> Self;
}

macro_rules! prim {
    ($($t:ty),*) => {$(
        impl Prim for $t {
            const SIZE: usize = std::mem::size_of::<$t>();
            fn put(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
            fn get(b: &[u8]) -> Self { <$t>::from_le_bytes(b[..Self::SIZE].try_into().unwrap()) }
        }
    )*};
}
prim!(u8, u16, u32, u64, i8, i16, i32, i64, f32, f64);

impl Prim for bool {
    const SIZE: usize = 1;
    fn put(&self, out: &mut Vec<u8>) { out.push(*self as u8); }
    fn get(b: &[u8]) -> Self { b[0] != 0 }
}
impl Prim for usize {
    const SIZE: usize = 8;
    fn put(&self, out: &mut Vec<u8>) { (*self as u64).put(out); }
    fn get(b: &[u8]) -> Self { u64::get(b) as usize }
}
impl<A: Prim, B: Prim> Prim for (A, B) {
    const SIZE: usize = A::SIZE + B::SIZE;
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); self.1.put(out); }
    fn get(b: &[u8]) -> Self { (A::get(b), B::get(&b[A::SIZE..])) }
}
impl<A: Prim, B: Prim, C: Prim> Prim for (A, B, C) {
    const SIZE: usize = A::SIZE + B::SIZE + C::SIZE;
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); self.1.put(out); self.2.put(out); }
    fn get(b: &[u8]) -> Self { (A::get(b), B::get(&b[A::SIZE..]), C::get(&b[A::SIZE + B::SIZE..])) }
}
impl<A: Prim, B: Prim, C: Prim, D: Prim, E: Prim> Prim for (A, B, C, D, E) {
    const SIZE: usize = A::SIZE + B::SIZE + C::SIZE + D::SIZE + E::SIZE;
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); self.1.put(out); self.2.put(out); self.3.put(out); self.4.put(out); }
    fn get(b: &[u8]) -> Self {
        let mut o = 0;
        let a = A::get(&b[o..]); o += A::SIZE;
        let bb = B::get(&b[o..]); o += B::SIZE;
        let c = C::get(&b[o..]); o += C::SIZE;
        let d = D::get(&b[o..]); o += D::SIZE;
        (a, bb, c, d, E::get(&b[o..]))
    }
}

/// Fixed-size things: one number, or an array (of arrays) of numbers.
pub trait Fixed {
    fn put_all(&self, out: &mut Vec<u8>);
    fn size() -> usize;
    fn get_all(&mut self, b: &[u8]);
}
impl<T: Prim> Fixed for T {
    fn put_all(&self, out: &mut Vec<u8>) { self.put(out); }
    fn size() -> usize { T::SIZE }
    fn get_all(&mut self, b: &[u8]) { *self = T::get(b); }
}
impl<T: Prim, const N: usize> Fixed for [T; N] {
    fn put_all(&self, out: &mut Vec<u8>) { for x in self { x.put(out); } }
    fn size() -> usize { T::SIZE * N }
    fn get_all(&mut self, b: &[u8]) { for (i, x) in self.iter_mut().enumerate() { *x = T::get(&b[i * T::SIZE..]); } }
}
impl<T: Prim, const N: usize, const M: usize> Fixed for [[T; N]; M] {
    fn put_all(&self, out: &mut Vec<u8>) { for a in self { a.put_all(out); } }
    fn size() -> usize { T::SIZE * N * M }
    fn get_all(&mut self, b: &[u8]) { for (i, a) in self.iter_mut().enumerate() { a.get_all(&b[i * T::SIZE * N..]); } }
}
impl<T: Fixed> Snap for T {
    fn save(&self, out: &mut Vec<u8>) { self.put_all(out); }
    fn load(&mut self, data: &[u8]) { if data.len() == T::size() { self.get_all(data); } }
}

/// A list of numbers (RDRAM, TMEM...): all its bytes in a row. Loading keeps the list's
/// length if it has one (RDRAM is 4 or 8 MB), so a bad file can't change it.
impl<T: Prim + Default> Snap for Vec<T> {
    fn save(&self, out: &mut Vec<u8>) { for x in self { x.put(out); } }
    fn load(&mut self, data: &[u8]) { load_list(self, data); }
}
impl<T: Prim + Default> Snap for VecDeque<T> {
    fn save(&self, out: &mut Vec<u8>) { for x in self { x.put(out); } }
    fn load(&mut self, data: &[u8]) {
        let mut v: Vec<T> = Vec::new();
        load_list(&mut v, data);
        *self = v.into();
    }
}
fn load_list<T: Prim + Default>(v: &mut Vec<T>, data: &[u8]) {
    if data.len() % T::SIZE != 0 { return; }
    let n = data.len() / T::SIZE;
    // big memories (RDRAM, DMEM, TMEM) always keep their size
    if v.len() >= 4096 && v.len() != n { return; }
    v.clear();
    v.extend((0..n).map(|i| T::get(&data[i * T::SIZE..])));
}

/// A list of bigger things (like the TLB's 32 entries): each one stored as its own piece.
pub fn save_each<'a, T: Snap + 'a>(items: impl Iterator<Item = &'a T>, out: &mut Vec<u8>) {
    for x in items { piece(out, "", |o| x.save(o)); }
}
pub fn load_each<'a, T: Snap + 'a>(items: impl Iterator<Item = &'a mut T>, data: &[u8]) {
    for (x, (_, d)) in items.zip(pieces(data)) { x.load(d); }
}

/// `snap_list!(Voice; [Voice; 24])`: a fixed array or a VecDeque of a chip's own parts,
/// each one stored as its own piece.
#[macro_export]
macro_rules! snap_list {
    ($t:ty; [$e:ty; $n:expr]) => {
        impl $crate::state::Snap for [$e; $n] {
            fn save(&self, out: &mut Vec<u8>) { $crate::state::save_each(self.iter(), out); }
            fn load(&mut self, data: &[u8]) { $crate::state::load_each(self.iter_mut(), data); }
        }
    };
    ($t:ty; VecDeque<$e:ty>) => {
        impl $crate::state::Snap for std::collections::VecDeque<$e> {
            fn save(&self, out: &mut Vec<u8>) { $crate::state::save_each(self.iter(), out); }
            fn load(&mut self, data: &[u8]) {
                self.clear();
                for (_, d) in $crate::state::pieces(data) {
                    let mut x = <$e>::default();
                    $crate::state::Snap::load(&mut x, d);
                    self.push_back(x);
                }
            }
        }
    };
}

/// A simple enum (no data inside): stored as its position in the list.
#[macro_export]
macro_rules! snap_enum {
    ($t:ident { $($v:ident),* $(,)? }) => {
        impl $crate::state::Snap for $t {
            fn save(&self, out: &mut Vec<u8>) {
                let all = [$($t::$v),*];
                out.push(all.iter().position(|x| x == self).unwrap() as u8);
            }
            fn load(&mut self, data: &[u8]) {
                let all = [$($t::$v),*];
                if data.len() == 1 { if let Some(x) = all.get(data[0] as usize) { *self = *x; } }
            }
        }
    };
}

/// Memories kept in a box (DMEM/IMEM, the ISViewer buffer) are stored like the array itself.
impl<const N: usize> Snap for Box<[u8; N]> {
    fn save(&self, out: &mut Vec<u8>) { (**self).save(out) }
    fn load(&mut self, data: &[u8]) { (**self).load(data) }
}

impl<T: Snap + Default> Snap for Option<T> {
    fn save(&self, out: &mut Vec<u8>) {
        if let Some(x) = self { out.push(1); x.save(out); }
    }
    fn load(&mut self, data: &[u8]) {
        if data.is_empty() { *self = None; return; }
        let mut x = T::default();
        x.load(&data[1..]);
        *self = Some(x);
    }
}

// ---------------- the named pieces ----------------

/// Write one named piece: name length (1 byte), name, data length (4 bytes), data.
pub fn piece(out: &mut Vec<u8>, name: &str, f: impl FnOnce(&mut Vec<u8>)) {
    out.push(name.len() as u8);
    out.extend_from_slice(name.as_bytes());
    let at = out.len();
    out.extend_from_slice(&[0; 4]);
    f(out);
    let len = (out.len() - at - 4) as u32;
    out[at..at + 4].copy_from_slice(&len.to_le_bytes());
}

/// Read back a run of named pieces (stops quietly at anything broken).
pub fn pieces(mut data: &[u8]) -> Vec<(&str, &[u8])> {
    let mut v = Vec::new();
    while !data.is_empty() {
        let n = data[0] as usize;
        if data.len() < 1 + n + 4 { break; }
        let name = std::str::from_utf8(&data[1..1 + n]).unwrap_or("");
        let len = u32::from_le_bytes(data[1 + n..5 + n].try_into().unwrap()) as usize;
        if data.len() < 5 + n + len { break; }
        v.push((name, &data[5 + n..5 + n + len]));
        data = &data[5 + n + len..];
    }
    v
}

/// The piece with this name, if it's there.
pub fn find<'a>(list: &[(&str, &'a [u8])], name: &str) -> Option<&'a [u8]> {
    list.iter().find(|(n, _)| *n == name).map(|(_, d)| *d)
}

/// Lists a struct's fields for save states. Every field must be named: the ones to save,
/// then `skip` and the ones that must NOT be saved (links to files, sound already sent to
/// the speakers...). Forgetting one is a compile error.
#[macro_export]
macro_rules! snap {
    ($t:ident { $($f:ident),* $(,)? } $(skip { $($s:ident),* $(,)? })?) => {
        impl $crate::state::Snap for $t {
            #[allow(unused_variables)]
            fn save(&self, out: &mut Vec<u8>) {
                let $t { $($f,)* $($($s: _,)*)? } = self;
                $( $crate::state::piece(out, stringify!($f), |o| $crate::state::Snap::save($f, o)); )*
            }
            #[allow(unused_variables)]
            fn load(&mut self, data: &[u8]) {
                let list = $crate::state::pieces(data);
                let $t { $($f,)* $($($s: _,)*)? } = self;
                $( if let Some(d) = $crate::state::find(&list, stringify!($f)) { $crate::state::Snap::load($f, d); } )*
            }
        }
    };
}

// ---------------- whole files ----------------

/// The file: "NUS0STAT", the version (4 bytes), then the named pieces, squashed (see pack).
/// A state that isn't squashed (see MAGIC_RAW); `from_file` reads both kinds.
pub fn to_file_raw(body: &[u8]) -> Vec<u8> {
    let mut v = MAGIC_RAW.to_vec();
    v.extend_from_slice(&VERSION.to_le_bytes());
    v.extend_from_slice(body);
    v
}

pub fn to_file(body: &[u8]) -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    v.extend_from_slice(&VERSION.to_le_bytes());
    pack(body, &mut v);
    v
}

/// Squash repeated bytes (RDRAM is full of them). A count byte, then:
///   0..127:   that many + 1 bytes copied as they are
///   128..255: one byte, repeated (count - 128 + 3) times
fn pack(data: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    let mut lit = Vec::new();
    let flush = |lit: &mut Vec<u8>, out: &mut Vec<u8>| {
        for c in lit.chunks(128) { out.push(c.len() as u8 - 1); out.extend_from_slice(c); }
        lit.clear();
    };
    while i < data.len() {
        let b = data[i];
        let mut n = 1;
        while i + n < data.len() && data[i + n] == b && n < 130 { n += 1; }
        if n >= 3 {
            flush(&mut lit, out);
            out.push(128 + (n - 3) as u8);
            out.push(b);
        } else {
            lit.extend_from_slice(&data[i..i + n]);
        }
        i += n;
    }
    flush(&mut lit, out);
}

fn unpack(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let c = data[i] as usize;
        if c < 128 {
            out.extend_from_slice(data.get(i + 1..i + 2 + c)?);
            i += 2 + c;
        } else {
            out.extend(std::iter::repeat_n(*data.get(i + 1)?, c - 128 + 3));
            i += 2;
        }
    }
    Some(out)
}

/// Check the header and bring an older state up to date. Gives back the named pieces.
pub fn from_file(file: &[u8]) -> Result<Vec<u8>, String> {
    let raw = file.len() >= 12 && &file[..8] == MAGIC_RAW;
    if file.len() < 12 || (&file[..8] != MAGIC && !raw) { return Err("that's not a NUS0 save state".into()); }
    let version = u32::from_le_bytes(file[8..12].try_into().unwrap());
    if version > VERSION { return Err(format!("that save state is from a newer NUS0 (version {version}): update NUS0 to load it")); }
    let mut body = if raw { file[12..].to_vec() } else { unpack(&file[12..]).ok_or("that save state file is damaged")? };
    for v in version..VERSION { body = upgrade(v, body); }
    Ok(body)
}

/// Turn a version-`v` state into a version-`v+1` one. (Nothing yet: version 1 is the first.)
fn upgrade(v: u32, body: Vec<u8>) -> Vec<u8> {
    match v {
        // 1 => { ...rename a piece, convert a value... }
        _ => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default, PartialEq, Debug)]
    struct Old { a: u32, b: [u16; 3] }
    snap!(Old { a, b });

    #[derive(Default, PartialEq, Debug)]
    struct New { a: u32, b: [u16; 3], c: Vec<u8>, gone: u64 }
    snap!(New { a, b, c } skip { gone });

    /// A state made before a field existed still loads: the new field keeps its default.
    #[test]
    fn fields_go_by_name() {
        let mut out = Vec::new();
        Old { a: 7, b: [1, 2, 3] }.save(&mut out);
        let mut n = New { c: vec![9], gone: 5, ..Default::default() };
        n.load(&out);
        assert_eq!(n, New { a: 7, b: [1, 2, 3], c: vec![9], gone: 5 });
        // and the other way: extra pieces are skipped
        let mut out = Vec::new();
        New { a: 1, b: [4, 5, 6], c: vec![1, 2], gone: 3 }.save(&mut out);
        let mut o = Old::default();
        o.load(&out);
        assert_eq!(o, Old { a: 1, b: [4, 5, 6] });
    }

    #[test]
    fn newer_states_are_refused_older_ones_load() {
        let mut f = to_file(&[]);
        assert!(from_file(&f).is_ok());
        f[8] = (VERSION + 1) as u8;
        assert!(from_file(&f).unwrap_err().contains("newer"));
        assert!(from_file(b"hello").is_err());
    }

    #[test]
    fn squashing_gives_the_same_bytes_back() {
        let mut data = vec![0u8; 5000];
        data.extend((0..=255u8).cycle().take(1000));
        data.extend([7, 7, 1, 1, 1, 2]);
        let f = to_file(&data);
        assert!(f.len() < 1200);
        assert_eq!(from_file(&f).unwrap(), data);
    }
}
