//! Loading a cartridge ROM file, and figuring out what's in it.
//!
//! N64 ROM dumps come in three byte orders, depending on the tool that made them:
//! - .z64: "big endian", the real order (first bytes 80 37 12 40)
//! - .v64: every pair of bytes swapped (37 80 40 12)
//! - .n64: every group of 4 bytes reversed (40 12 37 80)
//!
//! We look at the first 4 bytes (the "magic") instead of trusting the file name.
//!
//! The ROM header (first 0x40 bytes) has the game's name, its entry point and
//! the region. Bytes 0x40-0xFFF are the IPL3 boot code, which must match the
//! CIC security chip on the cartridge; we identify the CIC from a checksum of it.

use crate::pif::Eeprom;

/// The CIC (security chip) types. They differ in the boot code and in the "seed".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cic {
    Cic6101,
    Cic6102, // also 7101 (PAL): same boot code
    Cic7102,
    Cic6103, // also 7103
    Cic6105, // also 7105
    Cic6106, // also 7106
}

impl Cic {
    /// The 8-bit seed the CIC sends to the PIF at boot (n64brew: PIF-NUS).
    pub fn seed(self) -> u8 {
        match self {
            Cic::Cic6101 | Cic::Cic6102 | Cic::Cic7102 => 0x3F,
            Cic::Cic6103 => 0x78,
            Cic::Cic6105 => 0x91,
            Cic::Cic6106 => 0x85,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Cic::Cic6101 => "6101",
            Cic::Cic6102 => "6102/7101",
            Cic::Cic7102 => "7102",
            Cic::Cic6103 => "6103/7103",
            Cic::Cic6105 => "6105/7105",
            Cic::Cic6106 => "6106/7106",
        }
    }
}

/// TV standard, from the region byte in the header.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tv {
    Pal = 0,
    Ntsc = 1,
    Mpal = 2,
}

pub struct Cart {
    /// The ROM, always in the real (big endian, .z64) byte order.
    pub rom: Vec<u8>,
    pub cic: Cic,
    /// True if we recognized the boot code (false = guessed 6102).
    pub cic_known: bool,
    pub tv: Tv,
    pub name: String,
    /// The 4-character game code (like "NSME" for Super Mario 64 USA).
    pub code: String,
    pub eeprom: Eeprom,
    /// The save chip (EEPROM, SRAM or FlashRAM).
    pub save: SaveType,
    /// Does the cartridge have a real-time clock? (Homebrew says so with bit 0
    /// of header byte 0x3F; the only game with one is Doubutsu no Mori.)
    pub rtc: bool,
}

/// Our own CRC-32 (the same one ZIP files use), for recognizing boot code.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Put a ROM into .z64 byte order. Returns None if it doesn't look like an N64 ROM.
pub fn to_big_endian(mut data: Vec<u8>) -> Option<Vec<u8>> {
    if data.len() < 0x1000 {
        return None;
    }
    match [data[0], data[1], data[2], data[3]] {
        [0x80, 0x37, 0x12, 0x40] => {}
        [0x37, 0x80, 0x40, 0x12] => {
            for pair in data.chunks_exact_mut(2) {
                pair.swap(0, 1);
            }
        }
        [0x40, 0x12, 0x37, 0x80] => {
            for quad in data.chunks_exact_mut(4) {
                quad.reverse();
            }
        }
        // Some homebrew uses other PI timing bytes; accept anything starting with 0x80.
        [0x80, ..] => {}
        _ => return None,
    }
    Some(data)
}

/// Identify the CIC from the CRC-32 of the boot code (bytes 0x40..0x1000).
pub fn detect_cic(rom: &[u8]) -> (Cic, bool) {
    match crc32(&rom[0x40..0x1000]) {
        0x6170_A4A1 => (Cic::Cic6101, true),
        0x90BB_6CB5 => (Cic::Cic6102, true),
        0x009E_9EA3 => (Cic::Cic7102, true),
        0x0B05_0EE0 => (Cic::Cic6103, true),
        0x98BC_2C86 => (Cic::Cic6105, true),
        0xACC8_580A => (Cic::Cic6106, true),
        // Unknown (homebrew like libdragon's IPL3 is made to pass as a 6102).
        _ => (Cic::Cic6102, false),
    }
}

/// Games that save to EEPROM, by game code (first 3 letters; the 4th is the region).
/// The cartridge doesn't say what save chip it has, so emulators need a list.
/// This list grows as we test Samuel's carts.
const EEPROM_4K: &[&str] = &["NSM", "NMK", "NGE", "NWR", "NMV", "NFX", "NPW", "NKT", "NTW", "NSU"];
const EEPROM_16K: &[&str] = &["NPD", "NYS", "NDO", "NB7", "NRZ", "NUB", "NCW", "NBV"];
/// Games with 256 Kbit SRAM: Ocarina of Time, Smash Bros., F-Zero X, Ogre
/// Battle 64, Resident Evil 2, Harvest Moon 64.
const SRAM_256K: &[&str] = &["NZL", "CZL", "NAL", "NFZ", "NOB", "NRE", "NYW"];
/// Dezaemon 3D: three banks of SRAM (768 Kbit).
const SRAM_768K: &[&str] = &["CDZ"];
/// Games with FlashRAM: Majora's Mask, Paper Mario, Pokemon Stadium 2, Pokemon
/// Snap, Pokemon Puzzle League, Jet Force Gemini, Command & Conquer.
const FLASH: &[&str] = &["NZS", "NMQ", "NP3", "NPF", "NPN", "NJF", "NCC", "NAF"];

/// What a cartridge keeps its saves in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SaveType {
    None,
    Eeprom4k,
    Eeprom16k,
    Sram256k,
    /// Three 32 KB banks.
    Sram768k,
    Sram1m,
    Flash,
}

impl SaveType {
    /// Work out the save chip. Homebrew can say it in the header (libdragon's
    /// "advanced homebrew header": game code starting "ED", then the top 4 bits
    /// of byte 0x3F); commercial games are looked up by game code.
    pub fn detect(rom: &[u8]) -> SaveType {
        if rom.len() >= 0x40 && &rom[0x3C..0x3E] == b"ED" {
            return match rom[0x3F] >> 4 {
                1 => SaveType::Eeprom4k,
                2 => SaveType::Eeprom16k,
                3 => SaveType::Sram256k,
                4 => SaveType::Sram768k,
                5 => SaveType::Flash,
                6 => SaveType::Sram1m,
                _ => SaveType::None,
            };
        }
        let code: String = rom[0x3B..0x3E].iter().map(|&b| b as char).collect();
        let id3 = code.as_str();
        if EEPROM_4K.contains(&id3) {
            SaveType::Eeprom4k
        } else if EEPROM_16K.contains(&id3) {
            SaveType::Eeprom16k
        } else if SRAM_256K.contains(&id3) {
            SaveType::Sram256k
        } else if SRAM_768K.contains(&id3) {
            SaveType::Sram768k
        } else if FLASH.contains(&id3) {
            SaveType::Flash
        } else {
            SaveType::None
        }
    }

    /// The chip on the PI bus at 0x0800_0000 for this save type (fresh, empty).
    pub fn backup(self) -> crate::pi::Backup {
        use crate::pi::{Backup, Flash};
        match self {
            // Fresh SRAM has no defined contents; zeros are what most dumps show.
            SaveType::Sram256k => Backup::Sram { data: vec![0; 0x8000], banked: false },
            SaveType::Sram768k => Backup::Sram { data: vec![0; 0x1_8000], banked: true },
            SaveType::Sram1m => Backup::Sram { data: vec![0; 0x2_0000], banked: false },
            SaveType::Flash => Backup::Flash(Flash::new()),
            _ => Backup::None,
        }
    }
}

impl Cart {
    pub fn load(data: Vec<u8>) -> Result<Cart, String> {
        let rom = to_big_endian(data).ok_or("not an N64 ROM (unknown header magic)")?;
        let (cic, cic_known) = detect_cic(&rom);
        let name = String::from_utf8_lossy(&rom[0x20..0x34]).trim_end_matches(['\0', ' ']).to_string();
        let code: String = rom[0x3B..0x3F].iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect();
        let tv = match rom[0x3E] {
            b'D' | b'F' | b'I' | b'P' | b'S' | b'U' | b'X' | b'Y' | b'H' | b'L' | b'W' => Tv::Pal,
            b'B' => Tv::Mpal,
            _ => Tv::Ntsc,
        };
        // The game code is: category (N = cartridge), two letters for the game, region.
        let save = SaveType::detect(&rom);
        let eeprom = match save {
            SaveType::Eeprom4k => Eeprom::K4,
            SaveType::Eeprom16k => Eeprom::K16,
            _ => Eeprom::None,
        };
        let homebrew = &rom[0x3C..0x3E] == b"ED";
        let rtc = (homebrew && rom[0x3F] & 1 != 0) || &rom[0x3B..0x3E] == b"NAF";
        Ok(Cart { rom, cic, cic_known, tv, name, code, eeprom, save, rtc })
    }

    /// The entry point from the header (where IPL3 jumps when it's done).
    pub fn entry_point(&self) -> u32 {
        u32::from_be_bytes([self.rom[8], self.rom[9], self.rom[10], self.rom[11]])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn byte_orders() {
        let mut z = vec![0u8; 0x1000];
        z[..8].copy_from_slice(&[0x80, 0x37, 0x12, 0x40, 1, 2, 3, 4]);
        let mut v = z.clone();
        for p in v.chunks_exact_mut(2) {
            p.swap(0, 1);
        }
        let mut n = z.clone();
        for q in n.chunks_exact_mut(4) {
            q.reverse();
        }
        assert_eq!(to_big_endian(v).unwrap(), z);
        assert_eq!(to_big_endian(n).unwrap(), z);
        assert_eq!(to_big_endian(z.clone()).unwrap(), z);
    }
}
