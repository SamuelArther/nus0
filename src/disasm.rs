//! A small disassembler: turns a 32-bit VR4300 instruction into text like
//! "addiu sp, sp, -0x20". Used by --trace.

const REG: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "s0", "s1",
    "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "s8", "ra",
];

pub fn disasm(i: u32, pc: u64) -> String {
    let rs = REG[((i >> 21) & 31) as usize];
    let rt = REG[((i >> 16) & 31) as usize];
    let rd = REG[((i >> 11) & 31) as usize];
    let sa = (i >> 6) & 31;
    let imm = i as i16;
    let uimm = i & 0xFFFF;
    let target = pc.wrapping_add(4).wrapping_add(((imm as i64) << 2) as u64) as u32;
    let jt = ((pc.wrapping_add(4) as u32) & 0xF000_0000) | ((i & 0x03FF_FFFF) << 2);
    let mem = |n: &str| format!("{n} {rt}, {imm}({rs})");
    let alu_i = |n: &str| format!("{n} {rt}, {rs}, {imm}");
    let log_i = |n: &str| format!("{n} {rt}, {rs}, 0x{uimm:X}");
    match i >> 26 {
        0x00 => {
            let names3 = |n: &str| format!("{n} {rd}, {rs}, {rt}");
            match i & 0x3F {
                0x00 if i == 0 => "nop".into(),
                0x00 => format!("sll {rd}, {rt}, {sa}"),
                0x02 => format!("srl {rd}, {rt}, {sa}"),
                0x03 => format!("sra {rd}, {rt}, {sa}"),
                0x04 => format!("sllv {rd}, {rt}, {rs}"),
                0x06 => format!("srlv {rd}, {rt}, {rs}"),
                0x07 => format!("srav {rd}, {rt}, {rs}"),
                0x08 => format!("jr {rs}"),
                0x09 => format!("jalr {rd}, {rs}"),
                0x0C => "syscall".into(),
                0x0D => "break".into(),
                0x0F => "sync".into(),
                0x10 => format!("mfhi {rd}"),
                0x11 => format!("mthi {rs}"),
                0x12 => format!("mflo {rd}"),
                0x13 => format!("mtlo {rs}"),
                0x14 => format!("dsllv {rd}, {rt}, {rs}"),
                0x16 => format!("dsrlv {rd}, {rt}, {rs}"),
                0x17 => format!("dsrav {rd}, {rt}, {rs}"),
                0x18 => format!("mult {rs}, {rt}"),
                0x19 => format!("multu {rs}, {rt}"),
                0x1A => format!("div {rs}, {rt}"),
                0x1B => format!("divu {rs}, {rt}"),
                0x1C => format!("dmult {rs}, {rt}"),
                0x1D => format!("dmultu {rs}, {rt}"),
                0x1E => format!("ddiv {rs}, {rt}"),
                0x1F => format!("ddivu {rs}, {rt}"),
                0x20 => names3("add"),
                0x21 => names3("addu"),
                0x22 => names3("sub"),
                0x23 => names3("subu"),
                0x24 => names3("and"),
                0x25 => names3("or"),
                0x26 => names3("xor"),
                0x27 => names3("nor"),
                0x2A => names3("slt"),
                0x2B => names3("sltu"),
                0x2C => names3("dadd"),
                0x2D => names3("daddu"),
                0x2E => names3("dsub"),
                0x2F => names3("dsubu"),
                0x30 => format!("tge {rs}, {rt}"),
                0x31 => format!("tgeu {rs}, {rt}"),
                0x32 => format!("tlt {rs}, {rt}"),
                0x33 => format!("tltu {rs}, {rt}"),
                0x34 => format!("teq {rs}, {rt}"),
                0x36 => format!("tne {rs}, {rt}"),
                0x38 => format!("dsll {rd}, {rt}, {sa}"),
                0x3A => format!("dsrl {rd}, {rt}, {sa}"),
                0x3B => format!("dsra {rd}, {rt}, {sa}"),
                0x3C => format!("dsll32 {rd}, {rt}, {sa}"),
                0x3E => format!("dsrl32 {rd}, {rt}, {sa}"),
                0x3F => format!("dsra32 {rd}, {rt}, {sa}"),
                _ => format!("special? {i:08X}"),
            }
        }
        0x01 => {
            let n = match (i >> 16) & 31 {
                0x00 => "bltz",
                0x01 => "bgez",
                0x02 => "bltzl",
                0x03 => "bgezl",
                0x10 => "bltzal",
                0x11 => "bgezal",
                0x12 => "bltzall",
                0x13 => "bgezall",
                0x08 => return format!("tgei {rs}, {imm}"),
                0x09 => return format!("tgeiu {rs}, {imm}"),
                0x0A => return format!("tlti {rs}, {imm}"),
                0x0B => return format!("tltiu {rs}, {imm}"),
                0x0C => return format!("teqi {rs}, {imm}"),
                0x0E => return format!("tnei {rs}, {imm}"),
                _ => return format!("regimm? {i:08X}"),
            };
            format!("{n} {rs}, 0x{target:08X}")
        }
        0x02 => format!("j 0x{jt:08X}"),
        0x03 => format!("jal 0x{jt:08X}"),
        0x04 => format!("beq {rs}, {rt}, 0x{target:08X}"),
        0x05 => format!("bne {rs}, {rt}, 0x{target:08X}"),
        0x06 => format!("blez {rs}, 0x{target:08X}"),
        0x07 => format!("bgtz {rs}, 0x{target:08X}"),
        0x08 => alu_i("addi"),
        0x09 => alu_i("addiu"),
        0x0A => alu_i("slti"),
        0x0B => alu_i("sltiu"),
        0x0C => log_i("andi"),
        0x0D => log_i("ori"),
        0x0E => log_i("xori"),
        0x0F => format!("lui {rt}, 0x{uimm:X}"),
        0x10 => match (i >> 21) & 31 {
            0x00 => format!("mfc0 {rt}, ${}", (i >> 11) & 31),
            0x01 => format!("dmfc0 {rt}, ${}", (i >> 11) & 31),
            0x04 => format!("mtc0 {rt}, ${}", (i >> 11) & 31),
            0x05 => format!("dmtc0 {rt}, ${}", (i >> 11) & 31),
            _ => match i & 0x3F {
                0x01 => "tlbr".into(),
                0x02 => "tlbwi".into(),
                0x06 => "tlbwr".into(),
                0x08 => "tlbp".into(),
                0x18 => "eret".into(),
                _ => format!("cop0? {i:08X}"),
            },
        },
        0x11 => format!("cop1 {i:08X}"),
        0x14 => format!("beql {rs}, {rt}, 0x{target:08X}"),
        0x15 => format!("bnel {rs}, {rt}, 0x{target:08X}"),
        0x16 => format!("blezl {rs}, 0x{target:08X}"),
        0x17 => format!("bgtzl {rs}, 0x{target:08X}"),
        0x18 => alu_i("daddi"),
        0x19 => alu_i("daddiu"),
        0x1A => mem("ldl"),
        0x1B => mem("ldr"),
        0x20 => mem("lb"),
        0x21 => mem("lh"),
        0x22 => mem("lwl"),
        0x23 => mem("lw"),
        0x24 => mem("lbu"),
        0x25 => mem("lhu"),
        0x26 => mem("lwr"),
        0x27 => mem("lwu"),
        0x28 => mem("sb"),
        0x29 => mem("sh"),
        0x2A => mem("swl"),
        0x2B => mem("sw"),
        0x2C => mem("sdl"),
        0x2D => mem("sdr"),
        0x2E => mem("swr"),
        0x2F => format!("cache 0x{:X}, {imm}({rs})", (i >> 16) & 31),
        0x30 => mem("ll"),
        0x31 => format!("lwc1 f{}, {imm}({rs})", (i >> 16) & 31),
        0x34 => mem("lld"),
        0x35 => format!("ldc1 f{}, {imm}({rs})", (i >> 16) & 31),
        0x37 => mem("ld"),
        0x38 => mem("sc"),
        0x39 => format!("swc1 f{}, {imm}({rs})", (i >> 16) & 31),
        0x3C => mem("scd"),
        0x3D => format!("sdc1 f{}, {imm}({rs})", (i >> 16) & 31),
        0x3F => mem("sd"),
        _ => format!("??? {i:08X}"),
    }
}
