//! The test cases of test/fuzz.py: one instruction with random registers, flags and memory.
//! Case: 1 byte mode (1 = 64-bit), 16 bytes code, 16 registers, rflags, 256 bytes of data memory at 0x300000.
//! Result: 1 byte status (0 = not implemented, 1 = ran, 2 = fault), rip, registers, rflags, the data memory.
use crate::cpu::Cpu;

pub const CODE: u64 = 0x20_0000;
const DATA: usize = 0x30_0000;
pub const LEN: usize = 1 + 16 + 17 * 8 + 256;

pub fn load(c: &mut Cpu, t: &[u8]) {
    let q = |i: usize| u64::from_le_bytes(t[17 + i * 8..25 + i * 8].try_into().unwrap());
    c.long = t[0] == 1;
    c.m.ram[CODE as usize..CODE as usize + 16].copy_from_slice(&t[1..17]);
    (0..16).for_each(|i| c.regs[i] = q(i));
    c.set_rflags(q(16));
    c.m.ram[DATA..DATA + 256].copy_from_slice(&t[153..LEN]);
}

pub fn result(c: &Cpu, status: u8) -> Vec<u8> {
    let mut out = vec![status];
    out.extend(c.rip.to_le_bytes());
    (0..16).for_each(|i| out.extend(c.regs[i].to_le_bytes()));
    out.extend(c.rflags().to_le_bytes());
    out.extend(&c.m.ram[DATA..DATA + 256]);
    out
}
