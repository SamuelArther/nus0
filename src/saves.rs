//! Saves: getting a game's save memory in and out, so it can be kept in a file.
//!
//! A cartridge keeps its saves in one of: an EEPROM (512 or 2048 bytes, talked
//! to through the PIF), SRAM (32/96/128 KB on the PI bus) or FlashRAM (128 KB on
//! the PI bus). Controller Paks (32 KB each) plug into the controllers.
//!
//! The files are just the raw memory, byte for byte (the same as other
//! emulators' .eep / .sra / .fla / .mpk files).

use crate::bus::Bus;
use crate::pif::{Accessory, PAK_SIZE};

impl Bus {
    /// The cartridge's save memory, or None if the cartridge can't save.
    pub fn save_data(&self) -> Option<Vec<u8>> {
        if !self.pif.eeprom.is_empty() {
            return Some(self.pif.eeprom.clone());
        }
        self.pi.backup.bytes().map(|b| b.to_vec())
    }

    /// Put a saved file back into the cartridge's save memory. A file that's
    /// too short only fills the start; extra bytes are ignored.
    pub fn load_save(&mut self, data: &[u8]) {
        let mem: &mut [u8] = if !self.pif.eeprom.is_empty() {
            &mut self.pif.eeprom
        } else if let Some(m) = self.pi.backup.bytes_mut() {
            m
        } else {
            return;
        };
        let n = mem.len().min(data.len());
        mem[..n].copy_from_slice(&data[..n]);
    }

    /// Plug a Controller Pak into controller `port` (0-3). `data` is its
    /// contents (None = a brand-new pak, all zeros: games will offer to format it).
    pub fn insert_pak(&mut self, port: usize, data: Option<&[u8]>) {
        let mut pak = vec![0u8; PAK_SIZE];
        if let Some(d) = data {
            let n = PAK_SIZE.min(d.len());
            pak[..n].copy_from_slice(&d[..n]);
        }
        self.pif.paks[port] = Accessory::ControllerPak(pak);
    }

    /// The contents of the Controller Pak in controller `port`, if there is one.
    pub fn pak_data(&self, port: usize) -> Option<&[u8]> {
        match &self.pif.paks[port] {
            Accessory::ControllerPak(data) => Some(data),
            _ => None,
        }
    }

    /// Plug a Rumble Pak into controller `port` (0-3).
    pub fn insert_rumble_pak(&mut self, port: usize) {
        self.pif.paks[port] = Accessory::RumblePak { unlocked: false, motor: false };
    }

    /// Is the Rumble Pak in controller `port` shaking right now?
    pub fn rumble(&self, port: usize) -> bool {
        matches!(self.pif.paks[port], Accessory::RumblePak { motor: true, .. })
    }
}

#[cfg(test)]
mod tests {
    use crate::bus::Bus;
    use crate::cart::SaveType;
    use crate::pif::{Eeprom, Pif};

    fn bus_with(save: SaveType) -> Bus {
        let eeprom = match save {
            SaveType::Eeprom4k => Eeprom::K4,
            SaveType::Eeprom16k => Eeprom::K16,
            _ => Eeprom::None,
        };
        let mut bus = Bus::new(vec![0; 0x1000], 0x10_0000, Pif::new(eeprom));
        bus.pi.backup = save.backup();
        bus
    }

    #[test]
    fn sram_through_the_cpu_bus() {
        let mut bus = bus_with(SaveType::Sram256k);
        bus.write32(0x0800_0010, 0x1234_5678);
        bus.pi.io_countdown = 0; // let the write finish
        assert_eq!(bus.read32(0x0800_0010), 0x1234_5678);
        // 32 KB mirrors.
        assert_eq!(bus.read32(0x0800_8010), 0x1234_5678);
        let s = bus.save_data().unwrap();
        assert_eq!(s.len(), 0x8000);
        assert_eq!(&s[0x10..0x14], &[0x12, 0x34, 0x56, 0x78]);
    }

    #[test]
    fn sram_banks() {
        let mut bus = bus_with(SaveType::Sram768k);
        bus.write32(0x0804_0000, 0xAABB_CCDD); // bank 1
        bus.pi.io_countdown = 0;
        let s = bus.save_data().unwrap();
        assert_eq!(s.len(), 0x1_8000);
        assert_eq!(&s[0x8000..0x8004], &[0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(bus.read32(0x0800_0000), 0);
    }

    /// Send a FlashRAM command the way libultra does: a 32-bit write to 0x0801_0000.
    fn flash_cmd(bus: &mut Bus, cmd: u32) {
        bus.write32(0x0801_0000, cmd);
        bus.pi.io_countdown = 0;
    }

    /// Let the flash chip work for `ms` milliseconds.
    fn wait_ms(bus: &mut Bus, ms: u64) {
        bus.pi.tick(93_750 * ms);
    }

    #[test]
    fn flash_id_erase_program_read() {
        let mut bus = bus_with(SaveType::Flash);
        // Silicon ID: CPU reads see the first word.
        flash_cmd(&mut bus, 0xE100_0000);
        assert_eq!(bus.read32(0x0800_0000), 0x1111_8001);
        assert_eq!(bus.read32(0x0800_0004), 0x1111_8001);
        // Load the page buffer, then program page 3.
        flash_cmd(&mut bus, 0xB400_0000);
        for i in 0..32u32 {
            bus.write32(0x0800_0000 + i * 4, 0x0102_0304 + i);
            bus.pi.io_countdown = 0;
        }
        flash_cmd(&mut bus, 0xA500_0003);
        // Status: busy programming (the status byte is in the low half of
        // each 16 bits), then program OK once 300 us have gone by.
        assert_eq!(bus.read32(0x0800_0000) & 0xFF, 0x01);
        bus.pi.tick(28_000);
        assert_eq!(bus.read32(0x0800_0000) & 0xFF, 0x01);
        bus.pi.tick(200);
        assert_eq!(bus.read32(0x0800_0000) & 0xFF, 0x04);
        // Read it back in read-array mode.
        flash_cmd(&mut bus, 0xF000_0000);
        assert_eq!(bus.read32(0x0800_0000 + 3 * 128), 0x0102_0304);
        assert_eq!(bus.read32(0x0800_0000 + 3 * 128 + 124), 0x0102_0304 + 31);
        assert_eq!(bus.read32(0x0800_0000), 0xFFFF_FFFF); // page 0 still erased
        // Programming only clears bits (this chip ANDs).
        flash_cmd(&mut bus, 0xB400_0000);
        bus.write32(0x0800_0000, 0xFF00_FFFF);
        bus.pi.io_countdown = 0;
        flash_cmd(&mut bus, 0xA500_0003);
        wait_ms(&mut bus, 1);
        flash_cmd(&mut bus, 0xF000_0000);
        assert_eq!(bus.read32(0x0800_0000 + 3 * 128), 0x0100_0304);
        // Erase the sector holding page 3 (sector 0 = pages 0-127).
        flash_cmd(&mut bus, 0x4B00_0000);
        flash_cmd(&mut bus, 0x7800_0000);
        // Busy erasing for 280 ms; a program command meanwhile is ignored.
        wait_ms(&mut bus, 279);
        assert_eq!(bus.read32(0x0800_0000) & 0xFF, 0x02 | 0x04);
        flash_cmd(&mut bus, 0xA500_0005);
        wait_ms(&mut bus, 1);
        assert_eq!(bus.read32(0x0800_0000) & 0xFF, 0x08 | 0x04); // erase OK too
        flash_cmd(&mut bus, 0xF000_0000);
        assert_eq!(bus.read32(0x0800_0000 + 3 * 128), 0xFFFF_FFFF);
        // "Erase" without a setup command does nothing.
        flash_cmd(&mut bus, 0xB400_0000);
        bus.write32(0x0800_0000, 0);
        bus.pi.io_countdown = 0;
        flash_cmd(&mut bus, 0xA500_0200); // page 0x200 is in sector 4
        wait_ms(&mut bus, 1);
        flash_cmd(&mut bus, 0x7800_0000);
        wait_ms(&mut bus, 300);
        flash_cmd(&mut bus, 0xF000_0000);
        assert_eq!(bus.read32(0x0800_0000 + 0x200 * 128), 0);
    }

    #[test]
    fn save_files_round_trip() {
        let mut bus = bus_with(SaveType::Eeprom4k);
        let mut file = vec![0u8; 512];
        file[7] = 42;
        bus.load_save(&file);
        assert_eq!(bus.save_data().unwrap(), file);
        let mut none = bus_with(SaveType::None);
        assert_eq!(none.save_data(), None);
        none.insert_pak(0, None);
        assert_eq!(none.pak_data(0).unwrap().len(), 0x8000);
    }

    #[test]
    fn homebrew_header_save_type() {
        let mut rom = vec![0u8; 0x1000];
        rom[0x3C] = b'E';
        rom[0x3D] = b'D';
        rom[0x3F] = 0x50;
        assert_eq!(SaveType::detect(&rom), SaveType::Flash);
        rom[0x3F] = 0x30;
        assert_eq!(SaveType::detect(&rom), SaveType::Sram256k);
    }
}
