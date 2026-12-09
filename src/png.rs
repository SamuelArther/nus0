//! Tiny picture file helpers: write PPM and PNG, read PNG.
//!
//! Used by the `--dump` option and by the test ROM runner (which compares our pictures
//! with reference screenshots). PNG squeezes the pixels with "deflate" compression; for
//! writing we cheat and use deflate's "stored" (uncompressed) blocks, but for reading
//! we need the real decompressor ("inflate"), which is below.

use std::io::Write;
use std::path::Path;

/// A decoded picture: RGB bytes, 3 per pixel.
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
}

/// Save as PPM: a tiny header and then the raw RGB bytes.
pub fn write_ppm(path: &Path, width: usize, height: usize, rgb: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    write!(f, "P6\n{width} {height}\n255\n")?;
    f.write_all(rgb)
}

/// Save as PNG or PPM depending on the file name.
pub fn write_image(path: &Path, width: usize, height: usize, rgb: &[u8]) -> std::io::Result<()> {
    let is_png = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if is_png { write_png(path, width, height, rgb) } else { write_ppm(path, width, height, rgb) }
}

// ---------- checksums ----------

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    b << 16 | a
}

/// Save as PNG (8-bit RGB, no compression).
pub fn write_png(path: &Path, width: usize, height: usize, rgb: &[u8]) -> std::io::Result<()> {
    // Each row starts with a "filter" byte; 0 = none.
    let mut raw = Vec::with_capacity((width * 3 + 1) * height);
    for row in rgb.chunks(width * 3) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    // zlib stream made of stored deflate blocks (up to 65535 bytes each).
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, block) in blocks.iter().enumerate() {
        z.push((i == blocks.len() - 1) as u8);
        let len = block.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(block);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8 bits, RGB, deflate, normal filters, not interlaced
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    std::fs::write(path, out)
}

// ---------- reading PNG ----------

/// Reads bits from the compressed data, lowest bit first (deflate's order).
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
}

impl Bits<'_> {
    fn get(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for i in 0..n {
            let byte = *self.data.get(self.pos).ok_or("compressed data ended early")?;
            v |= (((byte >> self.bit) & 1) as u32) << i;
            self.bit += 1;
            if self.bit == 8 { self.bit = 0; self.pos += 1; }
        }
        Ok(v)
    }
}

/// A Huffman code table: for each code length, how many codes, and the symbols in order.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut counts = [0u16; 16];
        for &l in lengths { counts[l as usize] += 1; }
        counts[0] = 0;
        let mut offsets = [0u16; 16];
        for i in 1..16 { offsets[i] = offsets[i - 1] + counts[i - 1]; }
        let mut symbols = vec![0; lengths.len()];
        for (s, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[offsets[l as usize] as usize] = s as u16;
                offsets[l as usize] += 1;
            }
        }
        Huffman { counts, symbols }
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.get(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("bad Huffman code".into())
    }
}

const LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

/// Undo deflate compression (the zlib stream inside a PNG, minus its 2-byte header).
fn inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut bits = Bits { data, pos: 0, bit: 0 };
    let mut out = Vec::new();
    loop {
        let last = bits.get(1)?;
        let kind = bits.get(2)?;
        match kind {
            0 => {
                // stored: skip to a byte boundary, then a length and raw bytes
                if bits.bit != 0 { bits.bit = 0; bits.pos += 1; }
                let p = bits.pos;
                let len = u16::from_le_bytes([data[p], data[p + 1]]) as usize;
                out.extend_from_slice(data.get(p + 4..p + 4 + len).ok_or("stored block too short")?);
                bits.pos = p + 4 + len;
            }
            1 | 2 => {
                let (lit, dist) = if kind == 1 {
                    // the fixed, built-in codes
                    let mut l = [0u8; 288];
                    for (i, x) in l.iter_mut().enumerate() {
                        *x = match i { 0..=143 => 8, 144..=255 => 9, 256..=279 => 7, _ => 8 };
                    }
                    (Huffman::new(&l), Huffman::new(&[5u8; 30]))
                } else {
                    // codes sent at the start of the block (themselves compressed)
                    let hlit = bits.get(5)? as usize + 257;
                    let hdist = bits.get(5)? as usize + 1;
                    let hclen = bits.get(4)? as usize + 4;
                    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                    let mut cl = [0u8; 19];
                    for &o in ORDER.iter().take(hclen) { cl[o] = bits.get(3)? as u8; }
                    let clh = Huffman::new(&cl);
                    let mut lengths = Vec::with_capacity(hlit + hdist);
                    while lengths.len() < hlit + hdist {
                        let sym = clh.decode(&mut bits)?;
                        match sym {
                            0..=15 => lengths.push(sym as u8),
                            16 => {
                                let prev = *lengths.last().ok_or("repeat with nothing before")?;
                                for _ in 0..3 + bits.get(2)? { lengths.push(prev); }
                            }
                            17 => for _ in 0..3 + bits.get(3)? { lengths.push(0); },
                            _ => for _ in 0..11 + bits.get(7)? { lengths.push(0); },
                        }
                    }
                    (Huffman::new(&lengths[..hlit]), Huffman::new(&lengths[hlit..]))
                };
                loop {
                    let sym = lit.decode(&mut bits)? as usize;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let i = sym - 257;
                        if i >= 29 { return Err("bad length code".into()); }
                        let len = LEN_BASE[i] as usize + bits.get(LEN_EXTRA[i] as u32)? as usize;
                        let d = dist.decode(&mut bits)? as usize;
                        if d >= 30 { return Err("bad distance code".into()); }
                        let back = DIST_BASE[d] as usize + bits.get(DIST_EXTRA[d] as u32)? as usize;
                        if back > out.len() { return Err("distance too far back".into()); }
                        let start = out.len() - back;
                        for k in 0..len { out.push(out[start + k]); }
                    }
                }
            }
            _ => return Err("bad block type".into()),
        }
        if last == 1 { break; }
    }
    Ok(out)
}

/// Load a PNG file (any normal non-interlaced kind) as RGB.
pub fn read_png(path: &Path) -> Result<Image, String> {
    let file = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if file.len() < 8 || &file[..8] != b"\x89PNG\r\n\x1a\n" { return Err("not a PNG".into()); }
    let (mut width, mut height, mut depth, mut color, mut interlace) = (0, 0, 0, 0, 0);
    let mut palette = Vec::new();
    let mut idat = Vec::new();
    let mut p = 8;
    while p + 8 <= file.len() {
        let len = u32::from_be_bytes(file[p..p + 4].try_into().unwrap()) as usize;
        let kind = &file[p + 4..p + 8];
        let body = file.get(p + 8..p + 8 + len).ok_or("chunk runs off the end")?;
        match kind {
            b"IHDR" => {
                width = u32::from_be_bytes(body[0..4].try_into().unwrap()) as usize;
                height = u32::from_be_bytes(body[4..8].try_into().unwrap()) as usize;
                depth = body[8] as usize;
                color = body[9];
                interlace = body[12];
            }
            b"PLTE" => palette = body.to_vec(),
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        p += 12 + len;
    }
    if interlace != 0 { return Err("interlaced PNGs aren't supported".into()); }
    if idat.len() < 2 { return Err("no picture data".into()); }
    let raw = inflate(&idat[2..])?;

    let channels = match color { 0 => 1, 2 => 3, 3 => 1, 4 => 2, 6 => 4, _ => return Err("unknown color type".into()) };
    let bits_per_pixel = channels * depth;
    let stride = (width * bits_per_pixel).div_ceil(8);
    let bpp_bytes = bits_per_pixel.div_ceil(8).max(1);
    let mut prev = vec![0u8; stride];
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        let start = y * (stride + 1);
        let line = raw.get(start..start + stride + 1).ok_or("picture data too short")?;
        let filter = line[0];
        let mut cur = line[1..].to_vec();
        // Undo the row filter (each byte was stored as a difference from its neighbors).
        for i in 0..stride {
            let a = if i >= bpp_bytes { cur[i - bpp_bytes] as i32 } else { 0 };
            let b = prev[i] as i32;
            let c = if i >= bpp_bytes { prev[i - bpp_bytes] as i32 } else { 0 };
            let add = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                4 => {
                    let pp = a + b - c;
                    let (pa, pb, pc) = ((pp - a).abs(), (pp - b).abs(), (pp - c).abs());
                    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
                }
                _ => return Err("bad filter".into()),
            };
            cur[i] = cur[i].wrapping_add(add as u8);
        }
        for x in 0..width {
            // Grab one sample (8 bits, or 1/2/4 bits packed, or the top byte of 16 bits).
            let sample = |n: usize| -> u8 {
                if depth >= 8 {
                    cur[(x * channels + n) * (depth / 8)]
                } else {
                    let bit = (x * channels + n) * depth;
                    let v = (cur[bit / 8] >> (8 - depth - bit % 8)) & ((1 << depth) - 1) as u8;
                    if color == 3 { v } else { (v as u32 * 255 / ((1 << depth) - 1)) as u8 }
                }
            };
            match color {
                0 | 4 => { let g = sample(0); rgb.extend_from_slice(&[g, g, g]); }
                3 => {
                    let i = sample(0) as usize * 3;
                    rgb.extend_from_slice(palette.get(i..i + 3).unwrap_or(&[0, 0, 0]));
                }
                _ => rgb.extend_from_slice(&[sample(0), sample(1), sample(2)]),
            }
        }
        prev = cur;
    }
    Ok(Image { width, height, rgb })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trip() {
        let dir = std::env::temp_dir().join(format!("mode7-png-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.png");
        let (w, h) = (300, 250); // more than 65535 bytes, so several stored blocks
        let rgb: Vec<u8> = (0..w * h * 3).map(|i| (i * 7 % 251) as u8).collect();
        write_png(&path, w, h, &rgb).unwrap();
        let img = read_png(&path).unwrap();
        assert_eq!((img.width, img.height), (w, h));
        assert!(img.rgb == rgb);
        std::fs::remove_dir_all(&dir).ok();
    }
}
