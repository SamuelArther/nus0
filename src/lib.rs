//! NUS0: a from-scratch Nintendo 64 emulator by Samuel.
//! Named after NUS-001, the N64's model number (Nintendo Ultra Sixty-four).
//!
//! The N64's parts:
//! - CPU: NEC VR4300 (64-bit MIPS III) at 93.75 MHz, with its FPU (COP1) and TLB (COP0)
//! - RCP ("Reality Co-Processor"), which has two halves:
//!   - RSP: a little MIPS CPU with a vector unit, runs the game's graphics/sound microcode
//!   - RDP: draws the triangles (textures, blending, depth)
//! - Interfaces in the RCP: MI (interrupts), VI (video out), AI (audio out), PI (cartridge),
//!   SI (controllers, through the PIF chip), RI (the RDRAM memory)

pub mod ai;
pub mod audio;
pub mod bench;
pub mod boot;
pub mod bus;
pub mod cart;
pub mod cpu;
pub mod disasm;
pub mod frontend;
pub mod mi;
pub mod n64;
pub mod netplay;
pub mod pi;
pub mod pif;
pub mod png;
pub mod rdp;
pub mod rsp;
pub mod saves;
pub mod si;
pub mod state;
pub mod vi;
pub mod vi_filter;
