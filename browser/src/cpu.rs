//! The CPU: an interpreter for the integer x86-64 (and 32-bit boot) instructions the NC110 kernel contains.
//!
//! The kernel is built for `x86_64-unknown-none`, so it has no SSE/x87 code at all; that is what makes a small
//! emulator possible. Each basic block is decoded once into 32-byte `Op`s and blocks are linked to each other.
//!
//! ponytail: paging is not emulated. The kernel identity-maps 4 GiB and only ever changes cache attributes, and
//! `check_identity` stops the machine if a CR3 load ever breaks that. Self-modifying code is not supported either.
use crate::machine::{Machine, FB_BASE, FB_LEN, RAM_LEN};

/// Why `run` returned.
#[derive(Debug, Clone, PartialEq)]
pub enum Exit {
    Budget,
    Halt,
    Reset,
    Fault(String),
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Op {
    pub k: K,
    pub sz: u8,   // operand size: 0 = 8, 1 = 16, 2 = 32, 3 = 64 bits
    pub r: u8,    // ModRM.reg operand
    pub m: u8,    // ModRM.rm operand when it is a register
    pub base: u8, // address = regs[base] + (regs[idx] << sc) + disp; register 16 always reads 0
    pub idx: u8,
    pub sc: u8, // bit 7: truncate the address to 32 bits
    pub x: u8,  // condition code, sub-operation or source size
    pub disp: i32, // (branches: link to the not-taken block)
    pub next: u32, // address of the following instruction
    pub imm: i64,
    pub link: u32, // branches: index of the target block, 0 = not looked up yet
    pub n: u32,    // instructions in this block, on its last op
}

macro_rules! kinds { ($($n:ident)*) => { #[derive(Clone, Copy, Debug, PartialEq)] #[repr(u8)] pub enum K { $($n),* } } }
// ALU forms: Rr = reg,reg  Rm = reg,[mem]  Mr = [mem],reg  Ri = reg,imm  Mi = [mem],imm
kinds! {
    AddRr OrRr AdcRr SbbRr AndRr SubRr XorRr CmpRr
    AddRm OrRm AdcRm SbbRm AndRm SubRm XorRm CmpRm
    AddMr OrMr AdcMr SbbMr AndMr SubMr XorMr CmpMr
    AddRi OrRi AdcRi SbbRi AndRi SubRi XorRi CmpRi
    AddMi OrMi AdcMi SbbMi AndMi SubMi XorMi CmpMi
    TestRr TestMr TestRi TestMi
    MovRr MovRm MovMr MovRi MovMi
    MovzxR MovzxM MovsxR MovsxM Lea
    PushR PushI PushM PopR PopM Leave
    Jmp Jcc JmpR JmpM Call CallR CallM Ret Next
    SetR SetM CmovR CmovM
    ShiftR ShiftM ShdR ShdM
    IncR IncM DecR DecM NegR NegM NotR NotM
    MulR MulM Imul1R Imul1M DivR DivM IdivR IdivM ImulR ImulM
    Bswap BtR BtM BsR BsM XchgR XchgM CmpxchgR CmpxchgM XaddR XaddM
    Cbw Cwd Str In Out
    Rdtsc Cpuid Rdmsr Wrmsr Hlt Cli Sti Cld Std Lgdt Lidt Nop
    MovFromCr MovToCr MovFromSeg MovToSeg Ljmp Lret Iret Bad
}
use K::*;

const ALU: [[K; 8]; 5] = [
    [AddRr, OrRr, AdcRr, SbbRr, AndRr, SubRr, XorRr, CmpRr],
    [AddRm, OrRm, AdcRm, SbbRm, AndRm, SubRm, XorRm, CmpRm],
    [AddMr, OrMr, AdcMr, SbbMr, AndMr, SubMr, XorMr, CmpMr],
    [AddRi, OrRi, AdcRi, SbbRi, AndRi, SubRi, XorRi, CmpRi],
    [AddMi, OrMi, AdcMi, SbbMi, AndMi, SubMi, XorMi, CmpMi],
];

pub const MASK: [u64; 4] = [0xFF, 0xFFFF, 0xFFFF_FFFF, u64::MAX];
pub const BITS: [u32; 4] = [8, 16, 32, 64];
pub const MAP_LEN: usize = 0x40_0000; // code may live in the first 4 MiB

pub struct Cpu {
    pub regs: [u64; 32],
    pub rip: u64,
    // flags: carry eagerly; the last result and overflow value shifted so that their sign bit is bit 63
    pub cf: bool,
    pub fr: u64,
    pub fo: u64,
    pub iflag: bool,
    pub df: bool,
    pub long: bool, // 64-bit code segment
    pub icount: u64,
    cr0: u64,
    cr3: u64,
    cr4: u64,
    efer: u64,
    pat: u64,
    idt: u64,
    cs: u64,
    ops: Vec<Op>,
    map: Vec<u32>,
    heat: Vec<u16>, // per op index: backward jumps to it (loop heads)
    jit: Vec<u32>,  // per op index: function table slot of its compiled loop, 0 = none
    pub m: Machine,
}

/// Backward jumps to a block before it is compiled.
#[cfg(target_arch = "wasm32")]
const HOT: u16 = 300;

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "env")]
extern "C" {
    /// Compiles the module; returns the function table slot it put `f` in.
    fn host_compile(code: *const u8, len: usize) -> u32;
}

#[inline(always)]
fn sext(v: u64, sz: u8) -> u64 {
    let s = 64 - BITS[sz as usize & 3];
    ((v << s) as i64 >> s) as u64
}

impl Cpu {
    pub fn new(m: Machine) -> Cpu {
        Cpu {
            regs: [0; 32], rip: 0, cf: false, fr: 1, fo: 0, iflag: false, df: false, long: false, icount: 0,
            cr0: 0x11, cr3: 0, cr4: 0, efer: 0, pat: 0x0007_0406_0007_0406, idt: 0, cs: 8,
            ops: vec![Op { k: Bad, sz: 0, r: 0, m: 0, base: 16, idx: 16, sc: 0, x: 0, disp: 0, next: 0, imm: 0, link: 0, n: 0 }],
            map: vec![0; MAP_LEN], heat: vec![0], jit: vec![0], m,
        }
    }

    // ---------------- registers, memory, flags ----------------

    #[inline(always)]
    fn rd(&self, r: u8, sz: u8) -> u64 {
        if sz >= 2 {
            self.regs[r as usize & 31] & MASK[sz as usize & 3]
        } else if r < 20 {
            self.regs[r as usize & 31] & MASK[sz as usize & 3]
        } else {
            self.regs[r as usize - 20] >> 8 & 0xFF // ah ch dh bh are numbered 20..=23
        }
    }

    /// `v` must already be masked to the size; 32-bit writes clear the upper half, as on the real CPU.
    #[inline(always)]
    fn wr(&mut self, r: u8, sz: u8, v: u64) {
        if sz >= 2 {
            self.regs[r as usize & 31] = v;
        } else if r < 20 {
            let p = &mut self.regs[r as usize & 31];
            *p = *p & !MASK[sz as usize & 3] | v;
        } else {
            let p = &mut self.regs[r as usize - 20];
            *p = *p & !0xFF00 | v << 8;
        }
    }

    #[inline(always)]
    fn ea(&self, op: &Op) -> u64 {
        let a = self.regs[op.base as usize & 31]
            .wrapping_add(self.regs[op.idx as usize & 31] << (op.sc & 3))
            .wrapping_add(op.disp as i64 as u64);
        if op.sc & 0x80 != 0 { a & 0xFFFF_FFFF } else { a }
    }

    #[inline(always)]
    pub fn ld(&mut self, a: u64, sz: u8) -> u64 {
        let p = if a < RAM_LEN as u64 - 8 {
            unsafe { self.m.ram.as_ptr().add(a as usize) }
        } else if a.wrapping_sub(FB_BASE) < FB_LEN as u64 - 8 {
            unsafe { self.m.fb.as_ptr().add((a - FB_BASE) as usize) }
        } else {
            let t = self.tsc();
            return self.m.mmio_rd(a, sz, t) & MASK[sz as usize & 3];
        };
        unsafe {
            match sz {
                0 => *p as u64,
                1 => (p as *const u16).read_unaligned() as u64,
                2 => (p as *const u32).read_unaligned() as u64,
                _ => (p as *const u64).read_unaligned(),
            }
        }
    }

    #[inline(always)]
    pub fn st(&mut self, a: u64, sz: u8, v: u64) {
        let p = if a < RAM_LEN as u64 - 8 {
            unsafe { self.m.ram.as_mut_ptr().add(a as usize) }
        } else if a.wrapping_sub(FB_BASE) < FB_LEN as u64 - 8 {
            unsafe { self.m.fb.as_mut_ptr().add((a - FB_BASE) as usize) }
        } else {
            let t = self.tsc();
            return self.m.mmio_wr(a, sz, v, t);
        };
        unsafe {
            match sz {
                0 => *p = v as u8,
                1 => (p as *mut u16).write_unaligned(v as u16),
                2 => (p as *mut u32).write_unaligned(v as u32),
                _ => (p as *mut u64).write_unaligned(v),
            }
        }
    }

    #[inline(always)]
    fn push(&mut self, v: u64) {
        let sz = if self.long { 3 } else { 2 };
        let sp = self.regs[4].wrapping_sub(1 << sz);
        self.regs[4] = sp;
        self.st(sp, sz, v);
    }

    #[inline(always)]
    fn pop(&mut self) -> u64 {
        let sz = if self.long { 3 } else { 2 };
        let sp = self.regs[4];
        self.regs[4] = sp.wrapping_add(1 << sz);
        self.ld(sp, sz)
    }

    #[inline(always)]
    fn set_res(&mut self, r: u64, of: u64, sz: u8) {
        let s = 64 - BITS[sz as usize & 3];
        self.fr = r << s;
        self.fo = of << s;
    }

    /// Add, Or, Adc, Sbb, And, Sub, Xor, Cmp (0..=7) on size-masked operands; returns the masked result.
    #[inline(always)]
    fn alu(&mut self, o: u8, a: u64, b: u64, sz: u8) -> u64 {
        let mask = MASK[sz as usize & 3];
        let (r, of) = match o {
            0 | 2 => {
                let c = (o == 2 && self.cf) as u64;
                let r = a.wrapping_add(b).wrapping_add(c) & mask;
                self.cf = r < a || (c == 1 && r == a);
                (r, (a ^ r) & (b ^ r))
            }
            3 | 5 | 7 => {
                let c = (o == 3 && self.cf) as u64;
                let r = a.wrapping_sub(b).wrapping_sub(c) & mask;
                self.cf = a < b || (c == 1 && a == b);
                (r, (a ^ b) & (a ^ r))
            }
            _ => {
                self.cf = false;
                (match o { 1 => a | b, 4 => a & b, _ => a ^ b }, 0)
            }
        };
        self.set_res(r, of, sz);
        r
    }

    #[inline(always)]
    pub fn cond(&self, cc: u8) -> bool {
        let (z, s, o) = (self.fr == 0, self.fr >> 63 != 0, self.fo >> 63 != 0);
        let v = match cc >> 1 {
            0 => o,
            1 => self.cf,
            2 => z,
            3 => self.cf || z,
            4 => s,
            6 => s != o,
            7 => z || s != o,
            _ => unreachable!(), // parity: refused by the decoder
        };
        v != (cc & 1 != 0)
    }

    pub fn rflags(&self) -> u64 {
        2 | self.cf as u64 | (self.fr == 0) as u64 * 0x40 | (self.fr >> 63) * 0x80 | (self.iflag as u64) << 9
            | (self.df as u64) << 10 | (self.fo >> 63) << 11
    }

    pub fn set_rflags(&mut self, f: u64) {
        self.cf = f & 1 != 0;
        // SF and ZF cannot both be set by a result, but a loaded image may ask for it; no code here does.
        self.fr = if f & 0x40 != 0 { 0 } else if f & 0x80 != 0 { 1 << 63 } else { 1 };
        self.fo = (f >> 11 & 1) << 63;
        self.iflag = f & 0x200 != 0;
        self.df = f & 0x400 != 0;
    }

    /// Shift group: 0 rol, 1 ror, 4/6 shl, 5 shr, 7 sar.
    #[inline(always)]
    fn shift(&mut self, o: u8, a: u64, count: u64, sz: u8) -> u64 {
        let (bits, mask) = (BITS[sz as usize & 3], MASK[sz as usize & 3]);
        let c = count as u32 & if sz == 3 { 63 } else { 31 };
        if c == 0 {
            return a;
        }
        let top = bits - 1;
        let sh = 64 - bits;
        match o {
            0 | 1 => {
                let c = c % bits;
                let l = if o == 0 { c } else { (bits - c) % bits };
                let r = if l == 0 { a } else { (a << l | a >> (bits - l)) & mask };
                if o == 0 {
                    self.cf = r & 1 != 0;
                    self.fo = (r >> top ^ r & 1) << 63;
                } else {
                    self.cf = r >> top & 1 != 0;
                    self.fo = (r >> top ^ r >> (top - 1)) << 63;
                }
                r
            }
            5 => {
                let r = if c >= bits { 0 } else { a >> c };
                self.cf = c <= bits && a >> (c - 1) & 1 != 0;
                self.fr = r << sh;
                self.fo = a << sh;
                r
            }
            7 => {
                let s = sext(a, sz) as i64;
                let r = (s >> c.min(63)) as u64 & mask;
                self.cf = s >> (c - 1).min(63) & 1 != 0;
                self.fr = r << sh;
                self.fo = 0;
                r
            }
            _ => {
                let r = if c >= bits { 0 } else { a << c & mask };
                self.cf = c <= bits && a >> (bits - c) & 1 != 0;
                self.fr = r << sh;
                self.fo = (r >> top ^ self.cf as u64) << 63;
                r
            }
        }
    }

    /// shld (left) / shrd of `a`, filled from `b`; 32 and 64 bit only.
    fn shd(&mut self, left: bool, a: u64, b: u64, count: u64, sz: u8) -> u64 {
        let bits = BITS[sz as usize & 3];
        let c = count as u32 & if sz == 3 { 63 } else { 31 };
        if c == 0 {
            return a;
        }
        let r = if left {
            self.cf = a >> (bits - c) & 1 != 0;
            a << c | b >> (bits - c)
        } else {
            self.cf = a >> (c - 1) & 1 != 0;
            a >> c | b << (bits - c)
        } & MASK[sz as usize & 3];
        self.set_res(r, a ^ r, sz);
        r
    }

    fn mul(&mut self, b: u64, sz: u8, signed: bool) {
        let a = self.rd(0, sz);
        let bits = BITS[sz as usize & 3];
        let p = if signed { (sext(a, sz) as i64 as i128 * sext(b, sz) as i64 as i128) as u128 } else { a as u128 * b as u128 };
        let (lo, hi) = (p as u64 & MASK[sz as usize & 3], (p >> bits) as u64 & MASK[sz as usize & 3]);
        if sz == 0 {
            self.wr(0, 1, hi << 8 | lo);
        } else {
            self.wr(0, sz, lo);
            self.wr(2, sz, hi);
        }
        // carry = the high half is more than the sign (or zero) extension of the low half
        self.cf = hi != if signed { (sext(lo, sz) as i64 >> 63) as u64 & MASK[sz as usize & 3] } else { 0 };
        self.set_res(lo, 0, sz);
        self.fo = (self.cf as u64) << 63;
    }

    fn div(&mut self, b: u64, sz: u8, signed: bool) -> bool {
        let bits = BITS[sz as usize & 3];
        let mask = MASK[sz as usize & 3];
        let n: u128 = if sz == 0 { self.rd(0, 1) as u128 } else { (self.rd(2, sz) as u128) << bits | self.rd(0, sz) as u128 };
        if b == 0 {
            return false;
        }
        let (q, r) = if signed {
            let s = 128 - 2 * bits;
            let n = (n << s) as i128 >> s;
            let d = sext(b, sz) as i64 as i128;
            let q = n.wrapping_div(d);
            if q != sext(q as u64 & mask, sz) as i64 as i128 {
                return false;
            }
            (q as u64 & mask, (n.wrapping_rem(d)) as u64 & mask)
        } else if n >> 64 == 0 {
            // the common case; 128-bit division is slow
            let q = n as u64 / b;
            if q > mask {
                return false;
            }
            (q, n as u64 % b)
        } else {
            let q = n / b as u128;
            if q > mask as u128 {
                return false;
            }
            (q as u64, (n % b as u128) as u64)
        };
        if sz == 0 {
            self.wr(0, 1, r << 8 | q);
        } else {
            self.wr(0, sz, q);
            self.wr(2, sz, r);
        }
        true
    }

    /// movs/stos/lods/scas/cmps, with or without rep. `x`: low nibble = operation, bit 4 = rep/repe, bit 5 = repne.
    fn string(&mut self, op: &Op) {
        let (sz, what) = (op.sz, op.x & 15);
        let step = if self.df { (1u64 << sz).wrapping_neg() } else { 1 << sz };
        let rep = op.x & 0x30 != 0;
        let mut n = if rep { self.regs[1] } else { 1 };
        let bytes = n << sz;
        let (si, di) = (self.regs[6], self.regs[7]);
        // whole runs inside RAM (or RAM -> screen) at once
        if n > 0 && rep && !self.df && what <= 1 {
            let inside = |a: u64, base: u64, len: usize| a >= base && bytes < len as u64 && a - base <= len as u64 - bytes;
            let dst = if inside(di, 0, RAM_LEN) { Some(unsafe { self.m.ram.as_mut_ptr().add(di as usize) }) }
                else if inside(di, FB_BASE, FB_LEN) { Some(unsafe { self.m.fb.as_mut_ptr().add((di - FB_BASE) as usize) }) } else { None };
            if let Some(d) = dst {
                if what == 0 && inside(si, 0, RAM_LEN) && (di <= si || di >= si + bytes) {
                    unsafe { core::ptr::copy(self.m.ram.as_ptr().add(si as usize), d, bytes as usize) };
                    self.regs[6] = si + bytes;
                    self.regs[7] = di + bytes;
                    self.regs[1] = 0;
                    self.icount += n;
                    return;
                }
                let v = self.regs[0] & MASK[sz as usize & 3];
                if what == 1 && (sz == 0 || v == 0) {
                    unsafe { core::ptr::write_bytes(d, v as u8, bytes as usize) };
                    self.regs[7] = di + bytes;
                    self.regs[1] = 0;
                    self.icount += n;
                    return;
                }
            }
        }
        while n > 0 {
            let (si, di) = (self.regs[6], self.regs[7]);
            match what {
                0 => { let v = self.ld(si, sz); self.st(di, sz, v); }
                1 => { let v = self.rd(0, sz); self.st(di, sz, v); }
                2 => { let v = self.ld(si, sz); self.wr(0, sz, v); }
                3 => { let (a, b) = (self.rd(0, sz), self.ld(di, sz)); self.alu(7, a, b, sz); }
                _ => { let (a, b) = (self.ld(si, sz), self.ld(di, sz)); self.alu(7, a, b, sz); }
            }
            if matches!(what, 0 | 2 | 4) { self.regs[6] = si.wrapping_add(step); }
            if what != 2 { self.regs[7] = di.wrapping_add(step); }
            n -= 1;
            self.icount += 1;
            if rep {
                self.regs[1] = n;
                if what >= 3 && (self.fr == 0) != (op.x & 0x10 != 0) {
                    break;
                }
            }
        }
    }

    // ---------------- time ----------------

    #[inline(always)]
    pub fn tsc(&self) -> u64 {
        self.m.tsc_at(self.icount)
    }

    // ---------------- blocks ----------------

    /// Index of the decoded block at `rip`, decoding it on first use.
    #[inline(always)]
    fn block(&mut self, rip: u64) -> usize {
        match self.map.get(rip as usize) {
            Some(&i) if i != 0 => i as usize,
            _ => self.decode_block(rip),
        }
    }

    #[cold]
    #[inline(never)]
    fn decode_block(&mut self, rip: u64) -> usize {
        let first = self.ops.len();
        let (mut p, mut n) = (rip, 0);
        loop {
            let mut op = if (p as usize) < MAP_LEN - 16 { self.decode(p) } else { self.bad(p) };
            n += 1;
            let ends = matches!(op.k, Jmp | Jcc | JmpR | JmpM | Call | CallR | CallM | Ret | Bad | Hlt | Rdtsc | Ljmp | Lret | Iret | MovToCr | Out);
            if ends {
                op.n = n;
            }
            p = op.next as u64;
            self.ops.push(op);
            if ends {
                break;
            }
            if n == 64 {
                let mut o = op;
                (o.k, o.n, o.link) = (Next, n, 0);
                self.ops.push(o);
                break;
            }
        }
        if (rip as usize) < MAP_LEN {
            self.map[rip as usize] = first as u32;
        }
        self.heat.resize(self.ops.len(), 0);
        self.jit.resize(self.ops.len(), 0);
        first
    }

    pub fn layout(&self) -> crate::jit::Layout {
        let p = |x: *const u8| x as usize as u32;
        crate::jit::Layout {
            ram: p(self.m.ram.as_ptr()),
            fb: p(self.m.fb.as_ptr()),
            regs: p(self.regs.as_ptr().cast()),
            fr: p((&raw const self.fr).cast()),
            fo: p((&raw const self.fo).cast()),
            cf: p((&raw const self.cf).cast()),
            icount: p((&raw const self.icount).cast()),
            rip: p((&raw const self.rip).cast()),
        }
    }

    /// The loop at `rip` as a WebAssembly module, if it can be translated.
    pub fn compile(&self, rip: u32, single: bool) -> Option<Vec<u8>> {
        let find = |r: u32| self.map.get(r as usize).map(|&i| i as usize).filter(|&i| i != 0);
        crate::jit::compile(&self.ops, (rip, find(rip)?), find, &self.layout(), single)
    }

    /// A backward jump to `rip` (block `i`): run its compiled loop if there is one. True = state moved on.
    #[cfg(target_arch = "wasm32")]
    #[inline(always)]
    fn hot(&mut self, i: usize, rip: u64, until: u64) -> bool {
        let slot = self.jit[i];
        if slot != 0 {
            // The loop changes this Cpu through the pointer, and hands the pointer on to `slow_load` and `slow_store`.
            let f: extern "C" fn(u64, *mut Cpu) = unsafe { core::mem::transmute(slot as usize) };
            f(until, self);
            return true;
        }
        if self.heat[i] < HOT {
            self.heat[i] += 1;
            if self.heat[i] == HOT {
                if let Some(code) = self.compile(rip as u32, false) {
                    self.jit[i] = unsafe { host_compile(code.as_ptr(), code.len()) };
                }
            }
        }
        false
    }

    /// Tests: run the loop in table slot `slot` once.
    #[cfg(all(feature = "test", target_arch = "wasm32"))]
    pub fn run_loop(&mut self, slot: u32) {
        self.jit[1] = slot;
        self.hot(1, 0, 0);
    }

    fn bad(&self, p: u64) -> Op {
        Op { k: Bad, sz: 0, r: 0, m: 0, base: 16, idx: 16, sc: 0, x: 0, disp: 0, next: p as u32, imm: 0, link: 0, n: 0 }
    }

    fn decode(&mut self, start: u64) -> Op {
        let code: [u8; 16] = self.m.ram[start as usize..start as usize + 16].try_into().unwrap();
        match self.decode_bytes(&code, start) {
            Some(op) => op,
            None => self.bad(start),
        }
    }

    fn decode_bytes(&self, code: &[u8; 16], start: u64) -> Option<Op> {
        let mut p = 0usize;
        let (mut o16, mut a32, mut rep, mut repne, mut rex) = (false, !self.long, false, false, 0u8);
        loop {
            match *code.get(p)? {
                0x66 => o16 = true,
                0x67 => a32 = true,
                0xF3 => rep = true,
                0xF2 => repne = true,
                0xF0 | 0x2E | 0x3E | 0x26 | 0x36 => {} // one CPU: lock is a no-op; flat segments
                _ => break,
            }
            p += 1;
        }
        if self.long && code[p] & 0xF0 == 0x40 {
            rex = code[p];
            p += 1;
        }
        let (rw, rr, rx, rb) = (rex & 8 != 0, (rex & 4) << 1, (rex & 2) << 2, (rex & 1) << 3);
        let osz = if rw { 3 } else if o16 { 1 } else { 2 };
        let mut op = self.bad(start);
        op.sc = if a32 { 0x80 } else { 0 };
        op.sz = osz;
        let b = *code.get(p)?;
        p += 1;

        let take = |p: &mut usize, n: usize| -> Option<i64> {
            let s = code.get(*p..*p + n)?;
            *p += n;
            Some(match n {
                1 => s[0] as i8 as i64,
                2 => i16::from_le_bytes([s[0], s[1]]) as i64,
                4 => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as i64,
                _ => i64::from_le_bytes(s.try_into().ok()?),
            })
        };
        // ah..bh for byte operands without a REX prefix
        let b8 = |r: u8| if rex == 0 && (4..8).contains(&r) { r + 16 } else { r };
        let mut rip_rel = false;
        // ModRM: returns true if the rm operand is a register (in op.m)
        let mut modrm = |p: &mut usize, op: &mut Op| -> Option<bool> {
            let v = *code.get(*p)?;
            *p += 1;
            let (md, reg, rm) = (v >> 6, v >> 3 & 7, v & 7);
            op.r = reg | rr;
            if md == 3 {
                op.m = rm | rb;
                return Some(true);
            }
            if rm == 4 {
                let s = *code.get(*p)?;
                *p += 1;
                op.sc |= s >> 6;
                let i = s >> 3 & 7 | rx;
                op.idx = if i == 4 { 16 } else { i };
                if s & 7 == 5 && md == 0 {
                    op.base = 16;
                    op.disp = take(p, 4)? as i32;
                } else {
                    op.base = s & 7 | rb;
                }
            } else if rm == 5 && md == 0 {
                op.disp = take(p, 4)? as i32;
                rip_rel = self.long;
            } else {
                op.base = rm | rb;
            }
            match md {
                1 => op.disp = take(p, 1)? as i32,
                2 => op.disp = take(p, 4)? as i32,
                _ => {}
            }
            Some(false)
        };
        let isz = |sz: u8| if sz == 0 { 1 } else if sz == 1 { 2 } else { 4 };

        match b {
            0x00..=0x3F if b & 7 < 6 => {
                let o = (b >> 3) as usize;
                if b & 1 == 0 {
                    op.sz = 0;
                }
                match b & 7 {
                    0..=3 => {
                        let reg = modrm(&mut p, &mut op)?;
                        if op.sz == 0 {
                            (op.r, op.m) = (b8(op.r), b8(op.m));
                        }
                        op.k = ALU[if reg { 0 } else if b & 2 != 0 { 1 } else { 2 }][o];
                        if reg && b & 2 != 0 {
                            (op.r, op.m) = (op.m, op.r); // Rr is always m <- m op r
                        }
                    }
                    _ => {
                        op.k = ALU[3][o];
                        op.m = 0;
                        op.imm = take(&mut p, isz(op.sz))?;
                    }
                }
            }
            0x40..=0x4F => {
                op.k = if b < 0x48 { IncR } else { DecR }; // 32-bit mode only (REX otherwise)
                op.m = b & 7;
            }
            0x50..=0x57 => (op.k, op.m) = (PushR, b & 7 | rb),
            0x58..=0x5F => (op.k, op.m) = (PopR, b & 7 | rb),
            0x63 if self.long => {
                op.k = if modrm(&mut p, &mut op)? { MovsxR } else { MovsxM };
                op.x = 2;
            }
            0x68 => (op.k, op.imm) = (PushI, take(&mut p, 4)?),
            0x6A => (op.k, op.imm) = (PushI, take(&mut p, 1)?),
            0x69 | 0x6B => {
                op.k = if modrm(&mut p, &mut op)? { ImulR } else { ImulM };
                op.x = 1; // three operands
                op.imm = take(&mut p, if b == 0x6B { 1 } else { isz(osz) })?;
            }
            0x70..=0x7F => (op.k, op.x, op.imm) = (Jcc, b & 15, take(&mut p, 1)?),
            0x80 | 0x81 | 0x83 => {
                if b == 0x80 {
                    op.sz = 0;
                }
                let reg = modrm(&mut p, &mut op)?;
                if op.sz == 0 {
                    op.m = b8(op.m);
                }
                op.k = ALU[if reg { 3 } else { 4 }][op.r as usize & 7];
                op.imm = take(&mut p, if b == 0x81 { isz(osz) } else { 1 })?;
            }
            0x84..=0x8B => {
                if b & 1 == 0 {
                    op.sz = 0;
                }
                let reg = modrm(&mut p, &mut op)?;
                if op.sz == 0 {
                    (op.r, op.m) = (b8(op.r), b8(op.m));
                }
                op.k = match (b & !1, reg) {
                    (0x84, true) => TestRr,
                    (0x84, false) => TestMr,
                    (0x86, true) => XchgR,
                    (0x86, false) => XchgM,
                    (0x88, false) => MovMr,
                    (0x8A, false) => MovRm,
                    _ => MovRr,
                };
                if b & !1 == 0x8A && reg {
                    (op.r, op.m) = (op.m, op.r); // MovRr is always m <- r
                }
            }
            0x8C => op.k = if modrm(&mut p, &mut op)? { MovFromSeg } else { return None },
            0x8D => op.k = if modrm(&mut p, &mut op)? { return None } else { Lea },
            0x8E => op.k = if modrm(&mut p, &mut op)? { MovToSeg } else { return None },
            0x8F => op.k = if modrm(&mut p, &mut op)? { PopR } else { PopM },
            0x90 if rb == 0 => op.k = Nop, // and pause
            0x90..=0x97 => (op.k, op.m, op.r) = (XchgR, b & 7 | rb, 0),
            0x98 => op.k = Cbw,
            0x99 => op.k = Cwd,
            0xA0..=0xA3 if !self.long => {
                if b & 1 == 0 {
                    op.sz = 0;
                }
                (op.k, op.disp) = (if b & 2 == 0 { MovRm } else { MovMr }, take(&mut p, 4)? as i32); // r = 0: al/ax/eax
            }
            0xA4 | 0xA5 | 0xA6 | 0xA7 | 0xAA..=0xAF => {
                if b & 1 == 0 {
                    op.sz = 0;
                }
                op.k = Str;
                op.x = match b & !1 { 0xA4 => 0, 0xAA => 1, 0xAC => 2, 0xAE => 3, _ => 4 } | (rep as u8) << 4 | (repne as u8) << 5;
            }
            0xA8 | 0xA9 => {
                if b == 0xA8 {
                    op.sz = 0;
                }
                (op.k, op.m) = (TestRi, 0);
                op.imm = take(&mut p, isz(op.sz))?;
            }
            0xB0..=0xB7 => (op.k, op.sz, op.m, op.imm) = (MovRi, 0, b8(b & 7 | rb), take(&mut p, 1)?),
            0xB8..=0xBF => (op.k, op.m, op.imm) = (MovRi, b & 7 | rb, take(&mut p, if rw { 8 } else { isz(osz) })?),
            0xC0 | 0xC1 | 0xD0..=0xD3 => {
                if b & 1 == 0 {
                    op.sz = 0;
                }
                op.k = if modrm(&mut p, &mut op)? { ShiftR } else { ShiftM };
                if op.sz == 0 {
                    op.m = b8(op.m);
                }
                op.x = op.r & 7;
                if op.x == 2 || op.x == 3 {
                    return None; // rcl, rcr: not in this kernel
                }
                op.r = 16; // count = regs[r] + imm
                match b & !1 {
                    0xC0 => op.imm = take(&mut p, 1)?,
                    0xD0 => op.imm = 1,
                    _ => op.r = 1,
                }
            }
            0xC2 => (op.k, op.imm) = (Ret, take(&mut p, 2)?),
            0xC3 => op.k = Ret,
            0xC6 | 0xC7 => {
                if b == 0xC6 {
                    op.sz = 0;
                }
                op.k = if modrm(&mut p, &mut op)? { MovRi } else { MovMi };
                if op.sz == 0 {
                    op.m = b8(op.m);
                }
                op.imm = take(&mut p, isz(op.sz))?;
            }
            0xC9 => op.k = Leave,
            0xCB => op.k = Lret,
            0xCF => op.k = Iret,
            0xE4..=0xE7 | 0xEC..=0xEF => {
                if b & 1 == 0 {
                    op.sz = 0;
                } else if rw {
                    op.sz = 2;
                }
                op.k = if b & 2 == 0 { In } else { Out };
                if b < 0xE8 {
                    (op.r, op.imm) = (16, take(&mut p, 1)? & 0xFF); // port = regs[r] + imm
                } else {
                    op.r = 2;
                }
            }
            0xE8 => (op.k, op.imm) = (Call, take(&mut p, 4)?),
            0xE9 => (op.k, op.imm) = (Jmp, take(&mut p, 4)?),
            0xEB => (op.k, op.imm) = (Jmp, take(&mut p, 1)?),
            0xEA if !self.long => {
                op.imm = take(&mut p, 4)? & 0xFFFF_FFFF;
                op.disp = take(&mut p, 2)? as i32;
                op.k = Ljmp;
            }
            0xF4 => op.k = Hlt,
            0xF6 | 0xF7 => {
                if b == 0xF6 {
                    op.sz = 0;
                }
                let reg = modrm(&mut p, &mut op)?;
                if op.sz == 0 {
                    op.m = b8(op.m);
                }
                op.k = match (op.r & 7, reg) {
                    (0 | 1, true) => TestRi,
                    (0 | 1, false) => TestMi,
                    (2, true) => NotR,
                    (2, false) => NotM,
                    (3, true) => NegR,
                    (3, false) => NegM,
                    (4, true) => MulR,
                    (4, false) => MulM,
                    (5, true) => Imul1R,
                    (5, false) => Imul1M,
                    (6, true) => DivR,
                    (6, false) => DivM,
                    (_, true) => IdivR,
                    (_, false) => IdivM,
                };
                if op.r & 7 < 2 {
                    op.imm = take(&mut p, isz(op.sz))?;
                }
            }
            0xFA => op.k = Cli,
            0xFB => op.k = Sti,
            0xFC => op.k = Cld,
            0xFD => op.k = Std,
            0xFE | 0xFF => {
                if b == 0xFE {
                    op.sz = 0;
                }
                let reg = modrm(&mut p, &mut op)?;
                if op.sz == 0 {
                    op.m = b8(op.m);
                }
                op.k = match (op.r & 7, reg) {
                    (0, true) => IncR,
                    (0, false) => IncM,
                    (1, true) => DecR,
                    (1, false) => DecM,
                    (2, true) => CallR,
                    (2, false) => CallM,
                    (4, true) => JmpR,
                    (4, false) => JmpM,
                    (6, true) => PushR,
                    (6, false) => PushM,
                    _ => return None,
                };
                if b == 0xFE && op.r & 7 > 1 {
                    return None;
                }
            }
            0x0F => {
                let c = *code.get(p)?;
                p += 1;
                match c {
                    0x01 => {
                        if modrm(&mut p, &mut op)? {
                            return None; // monitor, mwait: the CPUID bit for them is clear, so the kernel never uses them
                        }
                        op.k = match op.r & 7 { 2 => Lgdt, 3 => Lidt, _ => return None };
                    }
                    0x09 => op.k = Nop, // wbinvd: no caches here
                    0x1F => {
                        modrm(&mut p, &mut op)?;
                        op.k = Nop;
                    }
                    0x20 | 0x22 => {
                        if !modrm(&mut p, &mut op)? {
                            return None;
                        }
                        op.k = if c == 0x20 { MovFromCr } else { MovToCr };
                    }
                    0x30 => op.k = Wrmsr,
                    0x31 => op.k = Rdtsc,
                    0x32 => op.k = Rdmsr,
                    0x40..=0x4F => {
                        op.k = if modrm(&mut p, &mut op)? { CmovR } else { CmovM };
                        op.x = c & 15;
                    }
                    0x80..=0x8F => (op.k, op.x, op.imm) = (Jcc, c & 15, take(&mut p, 4)?),
                    0x90..=0x9F => {
                        op.sz = 0;
                        op.k = if modrm(&mut p, &mut op)? { SetR } else { SetM };
                        op.m = b8(op.m);
                        op.x = c & 15;
                    }
                    0xA2 => op.k = Cpuid,
                    0xA3 | 0xAB | 0xB3 | 0xBB => {
                        op.k = if modrm(&mut p, &mut op)? { BtR } else { BtM };
                        op.x = c >> 3 & 3;
                    }
                    0xBA => {
                        op.k = if modrm(&mut p, &mut op)? { BtR } else { BtM };
                        if op.r & 7 < 4 {
                            return None;
                        }
                        op.x = op.r & 3;
                        op.r = 16;
                        op.imm = take(&mut p, 1)? & (BITS[osz as usize] as i64 - 1);
                    }
                    0xA4 | 0xA5 | 0xAC | 0xAD => {
                        op.k = if modrm(&mut p, &mut op)? { ShdR } else { ShdM };
                        if osz < 2 {
                            return None;
                        }
                        op.x = (c < 0xA8) as u8 | (c & 1) << 1; // bit 0 left, bit 1 count in cl
                        if c & 1 == 0 {
                            op.imm = take(&mut p, 1)?;
                        }
                    }
                    0xAE => {
                        // fences are register forms; the memory forms (fxsave...) are not in this kernel
                        op.k = if modrm(&mut p, &mut op)? { Nop } else { return None };
                    }
                    0xAF => op.k = if modrm(&mut p, &mut op)? { ImulR } else { ImulM },
                    0xB0 | 0xB1 | 0xC0 | 0xC1 => {
                        if c & 1 == 0 {
                            op.sz = 0;
                        }
                        let reg = modrm(&mut p, &mut op)?;
                        if op.sz == 0 {
                            (op.r, op.m) = (b8(op.r), b8(op.m));
                        }
                        op.k = match (c >= 0xC0, reg) {
                            (false, true) => CmpxchgR,
                            (false, false) => CmpxchgM,
                            (true, true) => XaddR,
                            (true, false) => XaddM,
                        };
                    }
                    0xB6 | 0xB7 | 0xBE | 0xBF => {
                        let reg = modrm(&mut p, &mut op)?;
                        op.x = c & 1;
                        if op.x == 0 {
                            op.m = b8(op.m);
                        }
                        op.k = match (c < 0xB8, reg) {
                            (true, true) => MovzxR,
                            (true, false) => MovzxM,
                            (false, true) => MovsxR,
                            (false, false) => MovsxM,
                        };
                    }
                    0xBC | 0xBD => {
                        op.k = if modrm(&mut p, &mut op)? { BsR } else { BsM };
                        op.x = (c == 0xBD) as u8; // `rep bsf` (tzcnt) differs only for a zero input, which compilers exclude
                    }
                    0xC8..=0xCF => (op.k, op.m) = (Bswap, c & 7 | rb),
                    _ => return None,
                }
            }
            _ => return None,
        }
        if matches!(op.k, Jcc | SetR | SetM | CmovR | CmovM) && op.x & 14 == 10 {
            return None; // parity conditions: the flag is not tracked, and the kernel never tests it
        }
        op.next = (start + p as u64) as u32;
        if rip_rel {
            op.disp = op.disp.wrapping_add(op.next as i32);
        }
        if matches!(op.k, Jmp | Jcc | Call) {
            op.imm = op.next as i64 + op.imm;
        }
        Some(op)
    }

    fn check_identity(&mut self) -> Result<(), String> {
        let rd = |s: &Self, a: u64| u64::from_le_bytes(s.m.ram[a as usize..a as usize + 8].try_into().unwrap());
        const ADDR: u64 = 0xF_FFFF_F000;
        for gb in 0..4u64 {
            let l3 = rd(self, self.cr3 & ADDR);
            let l2 = rd(self, (l3 & ADDR) + gb * 8);
            for i in 0..512u64 {
                let e = rd(self, (l2 & ADDR) + i * 8);
                let want = gb << 30 | i << 21;
                let ok = l3 & l2 & e & 3 == 3 && if e & 0x80 != 0 {
                    e & 0xF_FFE0_0000 == want
                } else {
                    (0..512).all(|j| { let t = rd(self, (e & ADDR) + j * 8); t & 3 == 3 && t & ADDR == want | j << 12 })
                };
                if !ok {
                    return Err(format!("page tables do not identity-map {want:#x} (entry {e:#x})"));
                }
            }
        }
        Ok(())
    }

    fn fault(&mut self, rip: u64, why: &str) -> Exit {
        self.rip = rip;
        let b = self.m.ram.get(rip as usize..rip as usize + 12).map(|b| b.iter().map(|x| format!("{x:02x} ")).collect::<String>());
        Exit::Fault(format!("{why} at {rip:#x} [{}] rsp {:#x}", b.unwrap_or_default(), self.regs[4]))
    }

    /// Take the APIC timer interrupt: called by the host while halted, with interrupts on.
    pub fn interrupt(&mut self, vec: u8) {
        let g = self.idt + vec as u64 * 16;
        let (lo, hi) = (self.ld(g, 3), self.ld(g + 8, 2));
        let target = lo & 0xFFFF | lo >> 32 & 0xFFFF_0000 | hi << 32;
        let (sp, fl) = (self.regs[4], self.rflags());
        self.regs[4] &= !15;
        for v in [0x10, sp, fl, self.cs, self.rip] {
            self.push(v);
        }
        self.iflag = false;
        self.rip = target;
    }

    // ---------------- the loop ----------------

    /// Run until the instruction count reaches `until`, the CPU halts, or something stops the machine.
    pub fn run(&mut self, until: u64) -> Exit {
        let mut i = self.block(self.rip);
        let mut ops = self.ops.as_mut_ptr();
        loop {
            let op = unsafe { &mut *ops.add(i) };
            i += 1;
            // Go to a known address: through the cached link if there is one.
            macro_rules! go { ($op:expr, $to:expr, $link:ident) => {{
                let to = $to as u64;
                #[cfg(target_arch = "wasm32")]
                let backward = to < $op.next as u64; // read before `ops` can move
                self.icount += $op.n as u64;
                if $op.$link != 0 {
                    i = $op.$link as usize;
                } else {
                    let at = unsafe { ($op as *const Op).offset_from(ops) as usize };
                    i = self.block(to);
                    ops = self.ops.as_mut_ptr();
                    unsafe { (*ops.add(at)).$link = i as _ };
                }
                if self.icount >= until {
                    self.rip = to;
                    return Exit::Budget;
                }
                #[cfg(target_arch = "wasm32")]
                if backward && self.hot(i, to, until) {
                    i = self.block(self.rip);
                    ops = self.ops.as_mut_ptr();
                    if self.icount >= until {
                        return Exit::Budget;
                    }
                }
            }}; }
            macro_rules! go_to { ($n:expr, $to:expr) => {{
                let to = $to;
                self.icount += $n as u64;
                i = self.block(to);
                ops = self.ops.as_mut_ptr();
                if self.icount >= until {
                    self.rip = to;
                    return Exit::Budget;
                }
            }}; }
            macro_rules! mask { ($v:expr) => { $v & MASK[op.sz as usize & 3] }; }
            macro_rules! alu {
                (rr $o:expr) => {{ let (a, b) = (self.rd(op.m, op.sz), self.rd(op.r, op.sz)); let r = self.alu($o, a, b, op.sz); if $o != 7 { self.wr(op.m, op.sz, r); } }};
                (rm $o:expr) => {{ let b = self.ld(self.ea(op), op.sz); let a = self.rd(op.r, op.sz); let r = self.alu($o, a, b, op.sz); if $o != 7 { self.wr(op.r, op.sz, r); } }};
                (mr $o:expr) => {{ let e = self.ea(op); let (a, b) = (self.ld(e, op.sz), self.rd(op.r, op.sz)); let r = self.alu($o, a, b, op.sz); if $o != 7 { self.st(e, op.sz, r); } }};
                (ri $o:expr) => {{ let (a, b) = (self.rd(op.m, op.sz), mask!(op.imm as u64)); let r = self.alu($o, a, b, op.sz); if $o != 7 { self.wr(op.m, op.sz, r); } }};
                (mi $o:expr) => {{ let e = self.ea(op); let (a, b) = (self.ld(e, op.sz), mask!(op.imm as u64)); let r = self.alu($o, a, b, op.sz); if $o != 7 { self.st(e, op.sz, r); } }};
            }
            // read-modify-write of the rm operand
            macro_rules! rmw_r { (|$v:ident| $e:expr) => {{ let $v = self.rd(op.m, op.sz); let r = $e; self.wr(op.m, op.sz, r); }}; }
            macro_rules! rmw_m { (|$v:ident| $e:expr) => {{ let e = self.ea(op); let $v = self.ld(e, op.sz); let r = $e; self.st(e, op.sz, r); }}; }
            macro_rules! incdec { ($v:ident, $o:expr) => {{ let c = self.cf; let r = self.alu($o, $v, 1, op.sz); self.cf = c; r }}; }

            match op.k {
                AddRr => alu!(rr 0), OrRr => alu!(rr 1), AdcRr => alu!(rr 2), SbbRr => alu!(rr 3),
                AndRr => alu!(rr 4), SubRr => alu!(rr 5), XorRr => alu!(rr 6), CmpRr => alu!(rr 7),
                AddRm => alu!(rm 0), OrRm => alu!(rm 1), AdcRm => alu!(rm 2), SbbRm => alu!(rm 3),
                AndRm => alu!(rm 4), SubRm => alu!(rm 5), XorRm => alu!(rm 6), CmpRm => alu!(rm 7),
                AddMr => alu!(mr 0), OrMr => alu!(mr 1), AdcMr => alu!(mr 2), SbbMr => alu!(mr 3),
                AndMr => alu!(mr 4), SubMr => alu!(mr 5), XorMr => alu!(mr 6), CmpMr => alu!(mr 7),
                AddRi => alu!(ri 0), OrRi => alu!(ri 1), AdcRi => alu!(ri 2), SbbRi => alu!(ri 3),
                AndRi => alu!(ri 4), SubRi => alu!(ri 5), XorRi => alu!(ri 6), CmpRi => alu!(ri 7),
                AddMi => alu!(mi 0), OrMi => alu!(mi 1), AdcMi => alu!(mi 2), SbbMi => alu!(mi 3),
                AndMi => alu!(mi 4), SubMi => alu!(mi 5), XorMi => alu!(mi 6), CmpMi => alu!(mi 7),
                TestRr => { let (a, b) = (self.rd(op.m, op.sz), self.rd(op.r, op.sz)); self.alu(4, a, b, op.sz); }
                TestMr => { let (a, b) = (self.ld(self.ea(op), op.sz), self.rd(op.r, op.sz)); self.alu(4, a, b, op.sz); }
                TestRi => { let a = self.rd(op.m, op.sz); self.alu(4, a, mask!(op.imm as u64), op.sz); }
                TestMi => { let a = self.ld(self.ea(op), op.sz); self.alu(4, a, mask!(op.imm as u64), op.sz); }
                MovRr => { let v = self.rd(op.r, op.sz); self.wr(op.m, op.sz, v); }
                MovRm => { let v = self.ld(self.ea(op), op.sz); self.wr(op.r, op.sz, v); }
                MovMr => { let v = self.rd(op.r, op.sz); self.st(self.ea(op), op.sz, v); }
                MovRi => self.wr(op.m, op.sz, mask!(op.imm as u64)),
                MovMi => self.st(self.ea(op), op.sz, op.imm as u64),
                MovzxR => { let v = self.rd(op.m, op.x); self.wr(op.r, op.sz, v); }
                MovzxM => { let v = self.ld(self.ea(op), op.x); self.wr(op.r, op.sz, v); }
                MovsxR => { let v = sext(self.rd(op.m, op.x), op.x); self.wr(op.r, op.sz, mask!(v)); }
                MovsxM => { let v = sext(self.ld(self.ea(op), op.x), op.x); self.wr(op.r, op.sz, mask!(v)); }
                Lea => { let e = self.ea(op); self.wr(op.r, op.sz, mask!(e)); }
                PushR => { let v = self.regs[op.m as usize & 31]; self.push(v); }
                PushI => self.push(op.imm as u64),
                PushM => { let v = self.ld(self.ea(op), if self.long { 3 } else { 2 }); self.push(v); }
                PopR => { let v = self.pop(); self.regs[op.m as usize & 31] = v; }
                PopM => { let v = self.pop(); self.st(self.ea(op), if self.long { 3 } else { 2 }, v); }
                Leave => { self.regs[4] = self.regs[5]; self.regs[5] = self.pop(); }
                Jmp => go!(op, op.imm, link),
                Jcc => if self.cond(op.x) { go!(op, op.imm, link) } else { go!(op, op.next, disp) },
                Next => go!(op, op.next, link),
                Call => { self.push(op.next as u64); go!(op, op.imm, link) }
                JmpR => go_to!(op.n, self.regs[op.m as usize & 31]),
                JmpM => { let t = self.ld(self.ea(op), if self.long { 3 } else { 2 }); go_to!(op.n, t) }
                CallR => { let t = self.regs[op.m as usize & 31]; self.push(op.next as u64); go_to!(op.n, t) }
                CallM => { let t = self.ld(self.ea(op), if self.long { 3 } else { 2 }); self.push(op.next as u64); go_to!(op.n, t) }
                Ret => { let t = self.pop(); self.regs[4] = self.regs[4].wrapping_add(op.imm as u64); go_to!(op.n, t) }
                SetR => { let v = self.cond(op.x) as u64; self.wr(op.m, 0, v); }
                SetM => { let v = self.cond(op.x) as u64; self.st(self.ea(op), 0, v); }
                CmovR => { let v = if self.cond(op.x) { self.rd(op.m, op.sz) } else { self.rd(op.r, op.sz) }; self.wr(op.r, op.sz, v); }
                CmovM => { let l = self.ld(self.ea(op), op.sz); let v = if self.cond(op.x) { l } else { self.rd(op.r, op.sz) }; self.wr(op.r, op.sz, v); }
                ShiftR => { let c = self.regs[op.r as usize & 31].wrapping_add(op.imm as u64); rmw_r!(|v| self.shift(op.x, v, c, op.sz)) }
                ShiftM => { let c = self.regs[op.r as usize & 31].wrapping_add(op.imm as u64); rmw_m!(|v| self.shift(op.x, v, c, op.sz)) }
                ShdR | ShdM => {
                    let c = if op.x & 2 != 0 { self.regs[1] } else { op.imm as u64 };
                    let b = self.rd(op.r, op.sz);
                    if op.k == ShdR { rmw_r!(|v| self.shd(op.x & 1 != 0, v, b, c, op.sz)) } else { rmw_m!(|v| self.shd(op.x & 1 != 0, v, b, c, op.sz)) }
                }
                IncR => rmw_r!(|v| incdec!(v, 0)),
                IncM => rmw_m!(|v| incdec!(v, 0)),
                DecR => rmw_r!(|v| incdec!(v, 5)),
                DecM => rmw_m!(|v| incdec!(v, 5)),
                NegR => rmw_r!(|v| self.alu(5, 0, v, op.sz)),
                NegM => rmw_m!(|v| self.alu(5, 0, v, op.sz)),
                NotR => rmw_r!(|v| mask!(!v)),
                NotM => rmw_m!(|v| mask!(!v)),
                MulR => { let v = self.rd(op.m, op.sz); self.mul(v, op.sz, false); }
                MulM => { let v = self.ld(self.ea(op), op.sz); self.mul(v, op.sz, false); }
                Imul1R => { let v = self.rd(op.m, op.sz); self.mul(v, op.sz, true); }
                Imul1M => { let v = self.ld(self.ea(op), op.sz); self.mul(v, op.sz, true); }
                DivR | DivM | IdivR | IdivM => {
                    let v = if matches!(op.k, DivR | IdivR) { self.rd(op.m, op.sz) } else { self.ld(self.ea(op), op.sz) };
                    if !self.div(v, op.sz, matches!(op.k, IdivR | IdivM)) {
                        let at = op.next as u64;
                        return self.fault(at, "divide error before");
                    }
                }
                ImulR | ImulM => {
                    let a = if op.k == ImulR { self.rd(op.m, op.sz) } else { self.ld(self.ea(op), op.sz) };
                    let b = if op.x == 1 { op.imm } else { sext(self.rd(op.r, op.sz), op.sz) as i64 };
                    let p = sext(a, op.sz) as i64 as i128 * b as i128;
                    let r = mask!(p as u64);
                    self.wr(op.r, op.sz, r);
                    self.cf = p != sext(r, op.sz) as i64 as i128;
                    self.set_res(r, 0, op.sz);
                    self.fo = (self.cf as u64) << 63;
                }
                Bswap => { let v = self.rd(op.m, op.sz); self.wr(op.m, op.sz, if op.sz == 3 { v.swap_bytes() } else { (v as u32).swap_bytes() as u64 }); }
                BtR | BtM => {
                    let bit = (self.regs[op.r as usize & 31] & MASK[op.sz as usize & 3]).wrapping_add(op.imm as u64);
                    let w = BITS[op.sz as usize & 3] as u64;
                    let mut e = 0;
                    let v = if op.k == BtR { self.rd(op.m, op.sz) } else {
                        // a register index addresses memory beyond the operand
                        e = self.ea(op).wrapping_add(((sext(bit, op.sz) as i64 >> w.trailing_zeros()) as u64) << op.sz);
                        self.ld(e, op.sz)
                    };
                    let one = 1u64 << (bit & (w - 1));
                    self.cf = v & one != 0;
                    let r = match op.x { 0 => v, 1 => v | one, 2 => v & !one, _ => v ^ one };
                    if op.x != 0 {
                        if op.k == BtR { self.wr(op.m, op.sz, r) } else { self.st(e, op.sz, r) }
                    }
                }
                BsR | BsM => {
                    let v = if op.k == BsR { self.rd(op.m, op.sz) } else { self.ld(self.ea(op), op.sz) };
                    if v != 0 {
                        self.wr(op.r, op.sz, if op.x == 0 { v.trailing_zeros() } else { 63 - v.leading_zeros() } as u64);
                    }
                    self.fr = (v != 0) as u64;
                }
                XchgR => { let (a, b) = (self.rd(op.m, op.sz), self.rd(op.r, op.sz)); self.wr(op.m, op.sz, b); self.wr(op.r, op.sz, a); }
                XchgM => { let e = self.ea(op); let (a, b) = (self.ld(e, op.sz), self.rd(op.r, op.sz)); self.st(e, op.sz, b); self.wr(op.r, op.sz, a); }
                CmpxchgR | CmpxchgM => {
                    let e = self.ea(op);
                    let v = if op.k == CmpxchgR { self.rd(op.m, op.sz) } else { self.ld(e, op.sz) };
                    let a = self.rd(0, op.sz);
                    self.alu(7, a, v, op.sz);
                    if a == v {
                        let n = self.rd(op.r, op.sz);
                        if op.k == CmpxchgR { self.wr(op.m, op.sz, n) } else { self.st(e, op.sz, n) }
                    } else {
                        self.wr(0, op.sz, v);
                    }
                }
                XaddR => { let (a, b) = (self.rd(op.m, op.sz), self.rd(op.r, op.sz)); let r = self.alu(0, a, b, op.sz); self.wr(op.r, op.sz, a); self.wr(op.m, op.sz, r); }
                XaddM => { let e = self.ea(op); let (a, b) = (self.ld(e, op.sz), self.rd(op.r, op.sz)); let r = self.alu(0, a, b, op.sz); self.st(e, op.sz, r); self.wr(op.r, op.sz, a); }
                Cbw => { let v = sext(self.rd(0, op.sz - 1), op.sz - 1); self.wr(0, op.sz, mask!(v)); }
                Cwd => { let v = (sext(self.rd(0, op.sz), op.sz) as i64 >> 63) as u64; self.wr(2, op.sz, mask!(v)); }
                Str => { let o = *op; self.string(&o); }
                In => {
                    let port = self.regs[op.r as usize & 31].wrapping_add(op.imm as u64) as u16;
                    let t = self.tsc();
                    let v = self.m.io_in(port, op.sz, t);
                    self.wr(0, op.sz, mask!(v as u64));
                }
                Out => {
                    let port = self.regs[op.r as usize & 31].wrapping_add(op.imm as u64) as u16;
                    let (v, t) = (self.rd(0, op.sz) as u32, self.tsc());
                    self.m.io_out(port, op.sz, v, t);
                    if self.m.reset {
                        return Exit::Reset;
                    }
                    go!(op, op.next, link)
                }
                Rdtsc => {
                    let t = self.m.rdtsc(self.icount + op.n as u64);
                    self.regs[0] = t & 0xFFFF_FFFF;
                    self.regs[2] = t >> 32;
                    go!(op, op.next, link)
                }
                Cpuid => {
                    // "GenuineIntel", then family 6 model 28 (Atom) with TSC, MSR, APIC and no RDRAND or MONITOR, like the N570
                    let (a, b, c, d): (u32, u32, u32, u32) = match self.regs[0] as u32 {
                        0 => (1, 0x756E_6547, 0x6C65_746E, 0x4965_6E69),
                        1 => (0x106CA, 0, 0, 1 << 4 | 1 << 5 | 1 << 9 | 1 << 16),
                        _ => (0, 0, 0, 0),
                    };
                    (self.regs[0], self.regs[3], self.regs[1], self.regs[2]) = (a as u64, b as u64, c as u64, d as u64);
                }
                Rdmsr => {
                    let v = match self.regs[1] as u32 { 0x1B => 0xFEE0_0900, 0x277 => self.pat, 0xC000_0080 => self.efer, _ => 0 };
                    self.regs[0] = v & 0xFFFF_FFFF;
                    self.regs[2] = v >> 32;
                }
                Wrmsr => {
                    let v = self.regs[2] << 32 | self.regs[0] & 0xFFFF_FFFF;
                    match self.regs[1] as u32 { 0x277 => self.pat = v, 0xC000_0080 => self.efer = v, _ => {} }
                }
                Hlt => {
                    self.icount += op.n as u64;
                    self.rip = op.next as u64;
                    return Exit::Halt;
                }
                Cli => self.iflag = false,
                Sti => self.iflag = true,
                Cld => self.df = false,
                Std => self.df = true,
                Lgdt | Nop => {}
                Lidt => { let e = self.ea(op); self.idt = self.ld(e + 2, 3); }
                MovFromCr => self.regs[op.m as usize & 31] = match op.r { 0 => self.cr0, 3 => self.cr3, 4 => self.cr4, _ => 0 },
                MovToCr => {
                    let v = self.regs[op.m as usize & 31];
                    match op.r { 0 => self.cr0 = v, 3 => self.cr3 = v, 4 => self.cr4 = v, _ => {} }
                    if self.cr0 >> 31 & 1 == 1 && op.r != 4 {
                        if let Err(e) = self.check_identity() {
                            let at = op.next as u64;
                            return self.fault(at, &e);
                        }
                    }
                    go!(op, op.next, link)
                }
                MovFromSeg => self.wr(op.m, op.sz, if op.r == 1 { self.cs } else { 0x10 }),
                MovToSeg => {} // flat data segments only
                Ljmp => {
                    let to = op.imm as u64;
                    self.cs = op.disp as u64;
                    self.long = true; // the one far jump in boot.s enters 64-bit mode
                    go_to!(op.n, to)
                }
                Iret => {
                    let rip = self.pop();
                    self.cs = self.pop();
                    let f = self.pop();
                    let sp = self.pop();
                    self.regs[4] = sp;
                    self.set_rflags(f);
                    go_to!(op.n, rip)
                }
                Lret | Bad => {
                    let at = op.next as u64;
                    return self.fault(at, "instruction not implemented");
                }
            }
        }
    }

    /// Test hook: run the single instruction in `code` placed at `rip`; None if the decoder refuses it.
    /// Tests: the instruction at `rip` alone as a compiled loop would run it. None = left to the interpreter.
    #[cfg(feature = "test")]
    pub fn compile_one(&mut self, rip: u64) -> Option<Vec<u8>> {
        self.ops.truncate(1);
        let mut op = self.decode(rip);
        op.n = 1;
        self.ops.push(op);
        if !matches!(op.k, Jmp | Jcc) {
            if matches!(op.k, ImulR | ImulM) && op.sz == 3 {
                self.ops.push(Op { k: TestRr, r: 0, m: 0, ..op }); // it is only translated where its flags are not read
            }
            self.ops.push(Op { k: Next, ..op });
        }
        self.map[rip as usize] = 1;
        self.jit.resize(2, 0);
        self.compile(rip as u32, true)
    }

    pub fn step_one(&mut self, rip: u64) -> Option<Exit> {
        self.ops.truncate(1);
        self.map[rip as usize] = 0;
        let op = self.decode(rip);
        if op.k == Bad {
            return None;
        }
        self.ops.push(op);
        self.map[rip as usize] = 1;
        self.ops[1].n = 1;
        let mut stop = op;
        (stop.k, stop.n, stop.link) = (Hlt, 0, 0);
        self.ops.push(stop);
        // branches would run on into whatever is at the target: pre-link both ways to the stop op
        self.ops[1].link = 2;
        if op.k == Jcc {
            self.ops[1].disp = 2;
        }
        let taken = op.k == Jmp || op.k == Call || op.k == Jcc && self.cond(op.x);
        self.rip = rip;
        let e = self.run(u64::MAX);
        if taken {
            self.rip = op.imm as u64;
        }
        Some(e)
    }
}
