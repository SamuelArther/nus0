//! The PIF chip: boots the console, then acts as the post office for the
//! controllers and the cartridge's save EEPROM.
//!
//! The CPU talks to the PIF through 64 bytes of "PIF RAM". To read the
//! controllers, a game writes a list of little messages ("joybus commands")
//! into PIF RAM and sets bit 0 of the last byte. The PIF reads the list, and the
//! next time the game reads PIF RAM back, the answers are filled in.
//!
//! Each message is: TX count, RX count, TX bytes, then RX space for the answer.
//! Message number N goes to "channel" N: channels 0-3 are the 4 controller
//! ports, channel 4 is the cartridge (EEPROM and/or real-time clock).

/// Which EEPROM the cartridge has (if any).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Eeprom {
    None,
    /// 4 Kbit = 512 bytes.
    K4,
    /// 16 Kbit = 2048 bytes.
    K16,
}

/// Controller buttons, as the joybus "read" command reports them.
#[derive(Clone, Copy, Default, Debug)]
pub struct Pad {
    pub buttons: u16,
    pub x: i8,
    pub y: i8,
    pub connected: bool,
}

/// A Controller Pak: 32 KB of battery-backed memory that plugs into a controller.
pub const PAK_SIZE: usize = 0x8000;

/// What's plugged into the slot on the back of a controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Accessory {
    None,
    /// A Controller Pak and its 32 KB of memory.
    ControllerPak(Vec<u8>),
    /// A Rumble Pak (n64brew.dev "Rumble Pak"). Its "memory" is just two
    /// switches: writing 0x80 at 0x8000-0xBFFF unlocks it, and at
    /// 0xC000-0xFFFF an odd number turns the motor on, even turns it off.
    RumblePak { unlocked: bool, motor: bool },
}

pub struct Pif {
    pub ram: [u8; 64],
    pub eeprom_kind: Eeprom,
    pub eeprom: Vec<u8>,
    pub pads: [Pad; 4],
    /// What's plugged into each controller.
    pub paks: [Accessory; 4],
    /// The cartridge's real-time clock, if it has one.
    pub rtc: Option<Rtc>,
    /// The time (CPU cycles since power-on), set by the bus before each
    /// joybus frame runs, so the clock knows how much time went by.
    pub now: u64,
    /// A joybus frame was parsed and is ready to run on the next read.
    armed: bool,
    /// The PIF's boot ROM (IPL1 + IPL2, 0x7C0 bytes), only when booting with a genuine
    /// pifdata.bin (see boot.rs). Empty with the built-in boot: then reads give 0.
    pub rom: Vec<u8>,
    /// The boot code sets command bit 0x10 ("ROM lockout") when it's done: from then on
    /// the boot ROM can't be read any more (reads give 0), like on a real console.
    pub rom_locked: bool,
}

impl Pif {
    pub fn new(eeprom_kind: Eeprom) -> Pif {
        let size = match eeprom_kind {
            Eeprom::None => 0,
            Eeprom::K4 => 512,
            Eeprom::K16 => 2048,
        };
        let mut pads = [Pad::default(); 4];
        pads[0].connected = true; // one controller plugged into port 1
        Pif { ram: [0; 64], eeprom_kind, eeprom: vec![0xFF; size], pads, paks: [Accessory::None, Accessory::None, Accessory::None, Accessory::None],
            rtc: None,
            now: 0,
            armed: false,
            rom: Vec::new(),
            rom_locked: false,
        }
    }

    /// A 32-bit read of the boot ROM, `offset` bytes in (0..0x7C0).
    pub fn rom_word(&self, offset: u32) -> u32 {
        let o = (offset & 0x7FC) as usize;
        if self.rom_locked || o + 4 > self.rom.len() {
            return 0;
        }
        u32::from_be_bytes([self.rom[o], self.rom[o + 1], self.rom[o + 2], self.rom[o + 3]])
    }

    /// Called after the CPU (or SI DMA) changes PIF RAM: look at the command byte.
    pub fn command_written(&mut self) {
        let cmd = self.ram[63];
        if cmd & 0x01 != 0 {
            // "Configure joybus frame": remember it, run it on the next read.
            self.armed = true;
            self.ram[63] &= !0x01;
        }
        if cmd & 0x08 != 0 {
            // "Terminate boot": nothing for us to do.
            self.ram[63] &= !0x08;
        }
        if cmd & 0x10 != 0 {
            // ROM lockout: the boot ROM disappears from the CPU's view.
            self.rom_locked = true;
            self.ram[63] &= !0x10;
        }
        if cmd & 0x20 != 0 {
            // Acquire checksum: answered straight away.
            self.ram[63] |= 0x80;
            self.ram[63] &= !0x20;
        }
        if cmd & 0x40 != 0 {
            self.ram[63] &= !0x40;
        }
    }

    /// Called before the CPU reads PIF RAM with SI DMA: run the joybus frame.
    pub fn run_joybus(&mut self) {
        if !self.armed {
            return;
        }
        let mut i = 0usize;
        let mut channel = 0usize;
        while i < 63 && channel < 5 {
            let tx_byte = self.ram[i];
            match tx_byte {
                0x00 => {
                    // Skip this channel.
                    channel += 1;
                    i += 1;
                    continue;
                }
                0xFD | 0xFF => {
                    // Reset / nop escape codes.
                    i += 1;
                    continue;
                }
                0xFE => break, // end of frame
                _ => {}
            }
            let tx = (tx_byte & 0x3F) as usize;
            if i + 1 >= 64 {
                break;
            }
            let rx_pos = i + 1;
            let rx = (self.ram[rx_pos] & 0x3F) as usize;
            let tx_start = i + 2;
            let rx_start = tx_start + tx;
            if rx_start + rx > 63 {
                break; // doesn't fit: ignored
            }
            if tx_byte & 0x80 == 0 {
                self.ram[rx_pos] &= 0x3F;
                let send: Vec<u8> = self.ram[tx_start..rx_start].to_vec();
                let mut reply = [0u8; 64];
                let result = if channel < 4 {
                    self.controller(channel, &send, &mut reply[..rx])
                } else {
                    self.cartridge(&send, &mut reply[..rx])
                };
                match result {
                    Some(n) => {
                        self.ram[rx_start..rx_start + rx].copy_from_slice(&reply[..rx]);
                        if n < rx {
                            self.ram[rx_pos] |= 0x40; // device sent fewer bytes than asked: timeout
                        }
                    }
                    None => self.ram[rx_pos] |= 0x80, // nothing plugged in
                }
            }
            i = rx_start + rx;
            channel += 1;
        }
    }

    /// A controller port. Returns how many bytes the device answered, or None if empty.
    fn controller(&mut self, port: usize, send: &[u8], reply: &mut [u8]) -> Option<usize> {
        let pad = self.pads[port];
        if !pad.connected || send.is_empty() {
            return None;
        }
        let answer: Vec<u8> = match send[0] {
            // Info / reset: controller type 0x0500, then 1 = a pak is plugged
            // in, 2 = no pak.
            0x00 | 0xFF => vec![0x05, 0x00, if self.paks[port] != Accessory::None { 0x01 } else { 0x02 }],
            // Read buttons and stick.
            0x01 => {
                let b = pad.buttons.to_be_bytes();
                vec![b[0], b[1], pad.x as u8, pad.y as u8]
            }
            // Controller Pak read: 32 bytes, then their CRC.
            0x02 if send.len() >= 3 => {
                let mut out = vec![0u8; 33];
                match (&self.paks[port], pak_address(send[1], send[2])) {
                    (Accessory::ControllerPak(pak), Some(a)) => {
                        if a < PAK_SIZE {
                            out[..32].copy_from_slice(&pak[a..a + 32]);
                        }
                        // (0x8000 and up: reads return 0.)
                        out[32] = pak_crc(&out[..32]);
                    }
                    (Accessory::RumblePak { unlocked, motor }, Some(a)) => {
                        // 0x8000-0xBFFF: 0x80 when unlocked (how games tell
                        // it's a Rumble Pak). 0xC000-0xFFFF: the motor switch.
                        // (Below 0x8000 nothing answers: zeros.)
                        let v = match a {
                            0x8000..=0xBFFF => if *unlocked { 0x80 } else { 0x00 },
                            0xC000..=0xFFFF => *motor as u8,
                            _ => 0,
                        };
                        out[..32].fill(v);
                        out[32] = pak_crc(&out[..32]);
                    }
                    // No pak (or a bad address): zeros, and the CRC comes back
                    // inverted so the game can tell.
                    _ => out[32] = !pak_crc(&out[..32]),
                }
                out
            }
            // Controller Pak write: 32 bytes; the answer is their CRC.
            0x03 if send.len() >= 35 => {
                let data = &send[3..35];
                let crc = pak_crc(data);
                match (&mut self.paks[port], pak_address(send[1], send[2])) {
                    (Accessory::ControllerPak(pak), Some(a)) => {
                        if a < PAK_SIZE {
                            pak[a..a + 32].copy_from_slice(data);
                        }
                        vec![crc]
                    }
                    (Accessory::RumblePak { unlocked, motor }, Some(a)) => {
                        // The 32 bytes arrive one after another, so the last
                        // one is what the switch is left at.
                        let last = data[31];
                        match a {
                            0x8000..=0xBFFF => *unlocked = last == 0x80,
                            0xC000..=0xFFFF => *motor = last & 1 != 0,
                            _ => {}
                        }
                        vec![crc]
                    }
                    _ => vec![!crc],
                }
            }
            _ => return Some(0),
        };
        let n = answer.len().min(reply.len());
        reply[..n].copy_from_slice(&answer[..n]);
        Some(answer.len().min(reply.len()))
    }

    /// The cartridge channel: the save EEPROM and the real-time clock.
    fn cartridge(&mut self, send: &[u8], reply: &mut [u8]) -> Option<usize> {
        if send.is_empty() {
            return None;
        }
        if let (Some(rtc), 0x06..=0x08) = (self.rtc.as_mut(), send[0]) {
            let now = self.now;
            let answer: Vec<u8> = match send[0] {
                // Info: the clock's ID 0x0010, then its status.
                0x06 => vec![0x00, 0x10, rtc.status()],
                // Read a block: 8 bytes, then the status.
                0x07 => {
                    let mut out = rtc.read_block(*send.get(1)?, now).to_vec();
                    out.push(rtc.status());
                    out
                }
                // Write a block: the answer is the status.
                _ => {
                    if send.len() < 10 {
                        return Some(0);
                    }
                    let mut data = [0u8; 8];
                    data.copy_from_slice(&send[2..10]);
                    rtc.write_block(send[1], &data, now);
                    vec![rtc.status()]
                }
            };
            let n = answer.len().min(reply.len());
            reply[..n].copy_from_slice(&answer[..n]);
            return Some(n);
        }
        if self.eeprom_kind == Eeprom::None {
            return None;
        }
        match send[0] {
            0x00 | 0xFF => {
                let id = if self.eeprom_kind == Eeprom::K4 { [0x00, 0x80, 0x00] } else { [0x00, 0xC0, 0x00] };
                let n = reply.len().min(3);
                reply[..n].copy_from_slice(&id[..n]);
                Some(n)
            }
            0x04 => {
                // Read one 8-byte block.
                let block = *send.get(1)? as usize;
                let base = (block * 8) % self.eeprom.len();
                let n = reply.len().min(8);
                reply[..n].copy_from_slice(&self.eeprom[base..base + n]);
                Some(n)
            }
            0x05 => {
                // Write one 8-byte block.
                let block = *send.get(1)? as usize;
                let base = (block * 8) % self.eeprom.len();
                for (k, &b) in send.iter().skip(2).take(8).enumerate() {
                    self.eeprom[base + k] = b;
                }
                if !reply.is_empty() {
                    reply[0] = 0x00; // "not busy"
                }
                Some(reply.len().min(1))
            }
            _ => Some(0),
        }
    }
}

/// CPU cycles in one second.
const CPU_HZ: u64 = 93_750_000;

/// The cartridge real-time clock (only Doubutsu no Mori and some homebrew have
/// one). From n64brew.dev "Joybus Protocol". It has four 8-byte blocks:
/// - block 0: control. Byte 0 bit 0 / bit 1 write-protect block 1 / block 2;
///   byte 1 bits 1-2 stop the clock (bit 7 is a spare you can set).
/// - block 1: 8 bytes of battery-backed memory.
/// - block 2: the date and time, in BCD: seconds, minutes, hours (+0x80),
///   day, day of week (0 = Sunday), month, year (2 digits), centuries since 1900.
/// - block 3: always zero.
/// Higher block numbers wrap around.
#[derive(Default)]
pub struct Rtc {
    control: [u8; 2],
    nvram: [u8; 8],
    /// The time, in seconds since 1900-01-01 00:00:00, as of CPU cycle `since`.
    secs: u64,
    since: u64,
    /// The chip counts the day of the week by itself; this is how far its
    /// count is ahead of the real calendar's (0-6). Games set it with the date.
    weekday_shift: u64,
}

impl Rtc {
    /// A running clock, write-protected, showing `secs` (seconds since 1900)
    /// at power-on.
    pub fn new(secs: u64) -> Rtc {
        Rtc { control: [0x03, 0x00], nvram: [0; 8], secs, since: 0, weekday_shift: 0 }
    }

    fn stopped(&self) -> bool {
        self.control[1] & 0x06 != 0
    }

    /// The status byte: 0x80 while the clock is stopped. (Bit 1 = crystal
    /// failure and bit 0 = battery failure never happen here.)
    pub fn status(&self) -> u8 {
        if self.stopped() { 0x80 } else { 0x00 }
    }

    /// Bring `secs` up to date at cycle `now` (keeping the leftover part of a second).
    fn catch_up(&mut self, now: u64) {
        if self.stopped() {
            self.since = now;
            return;
        }
        let whole = now.saturating_sub(self.since) / CPU_HZ;
        self.secs += whole;
        self.since += whole * CPU_HZ;
    }

    /// The time now, in seconds since 1900.
    pub fn seconds(&mut self, now: u64) -> u64 {
        self.catch_up(now);
        self.secs
    }

    pub fn read_block(&mut self, block: u8, now: u64) -> [u8; 8] {
        match block & 3 {
            0 => [self.control[0], self.control[1], 0, 0, 0, 0, 0, 0],
            1 => self.nvram,
            2 => {
                let secs = self.seconds(now);
                let days = secs / 86_400;
                let (y, m, d) = date_from_days(days);
                let t = secs % 86_400;
                // 1900-01-01 was a Monday (1).
                let weekday = (days + 1 + self.weekday_shift) % 7;
                [
                    to_bcd(t % 60),
                    to_bcd(t / 60 % 60),
                    to_bcd(t / 3600) | 0x80,
                    to_bcd(d),
                    weekday as u8,
                    to_bcd(m),
                    to_bcd(y % 100),
                    ((y - 1900) / 100) as u8,
                ]
            }
            _ => [0; 8],
        }
    }

    pub fn write_block(&mut self, block: u8, data: &[u8; 8], now: u64) {
        match block & 3 {
            0 => {
                // Count up to now before stopping or starting the clock.
                self.catch_up(now);
                self.control = [data[0] & 0x03, data[1] & 0x86];
            }
            1 if self.control[0] & 0x01 == 0 => self.nvram = *data,
            2 if self.control[0] & 0x02 == 0 => {
                let year = 1900 + 100 * data[7] as u64 + from_bcd(data[6]);
                let month = from_bcd(data[5] & 0x1F).clamp(1, 12);
                let day = from_bcd(data[3] & 0x3F).max(1);
                let days = days_from_date(year, month, day);
                let t = from_bcd(data[2] & 0x3F) * 3600 + from_bcd(data[1] & 0x7F) * 60 + from_bcd(data[0] & 0x7F);
                self.secs = days * 86_400 + t;
                self.since = now;
                self.weekday_shift = (data[4] as u64 % 7 + 7 - (days + 1) % 7) % 7;
            }
            _ => {}
        }
    }
}

fn to_bcd(v: u64) -> u8 {
    ((v / 10 % 10) << 4 | v % 10) as u8
}

fn from_bcd(b: u8) -> u64 {
    (b >> 4) as u64 * 10 + (b & 0xF) as u64
}

fn is_leap(y: u64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: u64, m: u64) -> u64 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1900-01-01 to a date (from 1900 on). A day past the end of the
/// month just rolls into the next month.
pub fn days_from_date(y: u64, m: u64, d: u64) -> u64 {
    let mut days = 0;
    for year in 1900..y {
        days += if is_leap(year) { 366 } else { 365 };
    }
    for month in 1..m {
        days += days_in_month(y, month);
    }
    days + d - 1
}

/// The date (year, month, day) that is `days` days after 1900-01-01.
fn date_from_days(mut days: u64) -> (u64, u64, u64) {
    let mut y = 1900;
    loop {
        let len = if is_leap(y) { 366 } else { 365 };
        if days < len {
            break;
        }
        days -= len;
        y += 1;
    }
    let mut m = 1;
    while days >= days_in_month(y, m) {
        days -= days_in_month(y, m);
        m += 1;
    }
    (y, m, days + 1)
}

/// Check a Controller Pak address: the top 11 bits are the address (a multiple
/// of 32), the low 5 bits a checksum of them. Returns None if the checksum is
/// wrong (the pak then acts as if it wasn't there). Table: n64brew.dev
/// "Joybus Protocol".
pub fn pak_address(hi: u8, lo: u8) -> Option<usize> {
    let word = u16::from_be_bytes([hi, lo]);
    if (word & 0x1F) as u8 == pak_address_crc(word) {
        Some((word & 0xFFE0) as usize)
    } else {
        None
    }
}

/// The 5-bit checksum of a pak address (bits 15 down to 5).
pub fn pak_address_crc(word: u16) -> u8 {
    const TABLE: [u8; 11] = [0x15, 0x1F, 0x0B, 0x16, 0x19, 0x07, 0x0E, 0x1C, 0x0D, 0x1A, 0x01];
    let mut crc = 0;
    for (k, t) in TABLE.iter().enumerate() {
        if word & (1 << (k + 5)) != 0 {
            crc ^= t;
        }
    }
    crc
}

/// The CRC-8 of a pak data block (polynomial x^7 + x^2 + 1 = 0x85, starting at 0).
pub fn pak_crc(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x85 } else { crc << 1 };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pak_address_checksums() {
        // Address 0 has checksum 0; each address bit adds its table value.
        assert_eq!(pak_address_crc(0x0000), 0x00);
        assert_eq!(pak_address_crc(0x8000), 0x01);
        assert_eq!(pak_address_crc(0x0020), 0x15);
        assert_eq!(pak_address(0x00, 0x20 | 0x15), Some(0x20));
        assert_eq!(pak_address(0x00, 0x20), None);
    }

    #[test]
    fn pak_read_write_through_joybus() {
        let mut pif = Pif::new(Eeprom::None);
        pif.paks[0] = Accessory::ControllerPak(vec![0; PAK_SIZE]);
        // Write 32 bytes at 0x0040 (checksum of bit 6 = 0x1F).
        let mut tx = vec![0x03, 0x00, 0x40 | 0x1F];
        tx.extend((0..32).map(|i| i as u8 * 3));
        let mut reply = [0u8; 1];
        assert_eq!(pif.controller(0, &tx, &mut reply), Some(1));
        assert_eq!(reply[0], pak_crc(&tx[3..]));
        // Read it back.
        let mut reply = [0u8; 33];
        pif.controller(0, &[0x02, 0x00, 0x40 | 0x1F], &mut reply);
        assert_eq!(&reply[..32], &tx[3..]);
        assert_eq!(reply[32], pak_crc(&tx[3..]));
        // Info says a pak is plugged in.
        let mut info = [0u8; 3];
        pif.controller(0, &[0x00], &mut info);
        assert_eq!(info, [0x05, 0x00, 0x01]);
        // No pak in port 2: zeros and an inverted CRC (0 -> 0xFF).
        pif.pads[1].connected = true;
        let mut reply = [0u8; 33];
        pif.controller(1, &[0x02, 0x00, 0x00], &mut reply);
        assert_eq!(reply, {
            let mut z = [0u8; 33];
            z[32] = 0xFF;
            z
        });
    }

    /// Write 32 copies of `v` to a pak address the way games do.
    fn pak_write(pif: &mut Pif, addr: u16, v: u8) -> u8 {
        let a = addr | pak_address_crc(addr) as u16;
        let mut tx = vec![0x03, (a >> 8) as u8, a as u8];
        tx.extend([v; 32]);
        let mut reply = [0u8; 1];
        pif.controller(0, &tx, &mut reply);
        reply[0]
    }

    fn pak_read(pif: &mut Pif, addr: u16) -> [u8; 33] {
        let a = addr | pak_address_crc(addr) as u16;
        let mut reply = [0u8; 33];
        pif.controller(0, &[0x02, (a >> 8) as u8, a as u8], &mut reply);
        reply
    }

    #[test]
    fn rumble_pak() {
        let mut pif = Pif::new(Eeprom::None);
        pif.paks[0] = Accessory::RumblePak { unlocked: false, motor: false };
        // Games first write 0xFE (locks it) and check that 0x8000 isn't 0xFE...
        assert_eq!(pak_write(&mut pif, 0x8000, 0xFE), pak_crc(&[0xFE; 32]));
        assert_eq!(pak_read(&mut pif, 0x8000)[0], 0x00);
        // ...then write 0x80 and see 0x80 come back: it's a Rumble Pak.
        pak_write(&mut pif, 0x8000, 0x80);
        let r = pak_read(&mut pif, 0x8000);
        assert_eq!(&r[..32], &[0x80; 32]);
        assert_eq!(r[32], pak_crc(&[0x80; 32]));
        // Motor on, then off.
        pak_write(&mut pif, 0xC000, 0x01);
        assert_eq!(pif.paks[0], Accessory::RumblePak { unlocked: true, motor: true });
        assert_eq!(pak_read(&mut pif, 0xC000)[0], 0x01);
        pak_write(&mut pif, 0xC000, 0x00);
        assert_eq!(pif.paks[0], Accessory::RumblePak { unlocked: true, motor: false });
        // Info says something is plugged in.
        let mut info = [0u8; 3];
        pif.controller(0, &[0x00], &mut info);
        assert_eq!(info, [0x05, 0x00, 0x01]);
    }

    #[test]
    fn rtc_counts_and_sets() {
        // 2026-12-08 13:45:58 (a Tuesday).
        let start = days_from_date(2026, 12, 8) * 86_400 + 13 * 3600 + 45 * 60 + 58;
        let mut pif = Pif::new(Eeprom::None);
        pif.rtc = Some(Rtc::new(start));
        let mut info = [0u8; 3];
        assert_eq!(pif.cartridge(&[0x06], &mut info), Some(3));
        assert_eq!(info, [0x00, 0x10, 0x00]);
        let mut r = [0u8; 9];
        pif.cartridge(&[0x07, 2], &mut r);
        assert_eq!(r, [0x58, 0x45, 0x93, 0x08, 2, 0x12, 0x26, 1, 0x00]);
        // Three seconds later it's a new minute.
        pif.now = 3 * CPU_HZ;
        pif.cartridge(&[0x07, 2], &mut r);
        assert_eq!(&r[..3], &[0x01, 0x46, 0x93]);
        // Block 2 is write-protected: a write does nothing.
        let mut ack = [0u8; 1];
        pif.cartridge(&[0x08, 2, 0, 0, 0, 1, 0, 1, 0, 1], &mut ack);
        pif.cartridge(&[0x07, 2], &mut r);
        assert_eq!(r[3], 0x08);
        // Unprotect and stop (0x0004), then set 1999-12-31 23:59:59, a Friday.
        pif.cartridge(&[0x08, 0, 0x00, 0x04, 0, 0, 0, 0, 0, 0], &mut ack);
        assert_eq!(ack, [0x80]);
        pif.cartridge(&[0x08, 2, 0x59, 0x59, 0x23, 0x31, 5, 0x12, 0x99, 0], &mut ack);
        pif.now += 10 * CPU_HZ; // stopped: doesn't count
        pif.cartridge(&[0x07, 2], &mut r);
        assert_eq!(r, [0x59, 0x59, 0xA3, 0x31, 5, 0x12, 0x99, 0, 0x80]);
        // Protect and run (0x0300): one second later it's the year 2000.
        pif.cartridge(&[0x08, 0, 0x03, 0x00, 0, 0, 0, 0, 0, 0], &mut ack);
        assert_eq!(ack, [0x00]);
        pif.now += CPU_HZ;
        pif.cartridge(&[0x07, 2], &mut r);
        assert_eq!(r, [0x00, 0x00, 0x80, 0x01, 6, 0x01, 0x00, 1, 0x00]);
        // Block 3 is always zeros.
        pif.cartridge(&[0x07, 3], &mut r);
        assert_eq!(&r[..8], &[0; 8]);
        // No EEPROM on this cart: EEPROM commands get no answer.
        assert_eq!(pif.cartridge(&[0x00], &mut info), None);
    }
}

crate::snap!(Pad { buttons, x, y, connected });
crate::snap_list!(Pad; [Pad; 4]);
crate::snap!(Rtc { control, nvram, secs, since, weekday_shift });
// The EEPROM's size comes with the cartridge; the boot ROM is the console's own.
crate::snap!(Pif { ram, eeprom, pads, paks, rtc, now, armed, rom_locked } skip { eeprom_kind, rom });

/// What's plugged into a controller: 0 nothing, 1 Controller Pak (+ its memory),
/// 2 Rumble Pak (+ unlocked, motor).
impl crate::state::Snap for [Accessory; 4] {
    fn save(&self, out: &mut Vec<u8>) {
        for a in self {
            crate::state::piece(out, "", |o| match a {
                Accessory::None => o.push(0),
                Accessory::ControllerPak(data) => {
                    o.push(1);
                    o.extend_from_slice(data);
                }
                Accessory::RumblePak { unlocked, motor } => o.extend_from_slice(&[2, *unlocked as u8, *motor as u8]),
            });
        }
    }
    fn load(&mut self, data: &[u8]) {
        for (a, (_, d)) in self.iter_mut().zip(crate::state::pieces(data)) {
            *a = match d {
                [1, mem @ ..] => Accessory::ControllerPak(mem.to_vec()),
                [2, u, m] => Accessory::RumblePak { unlocked: *u != 0, motor: *m != 0 },
                _ => Accessory::None,
            };
        }
    }
}
