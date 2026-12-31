//! Hot loops, compiled to WebAssembly while the machine runs.
//!
//! When a loop has gone round often enough, the blocks reachable from its head become one WebAssembly function: guest
//! registers and flags live in its locals, forward jumps are plain branches, backward jumps go through one `br_table`.
//! Only common instructions are translated; a block with any other one is left out, and a jump to it (or to anywhere
//! outside) returns to the interpreter. The browser's own compiler removes the flag computations nobody reads.
use crate::cpu::{Op, BITS, K, K::*, MASK};
use crate::machine::{FB_BASE, FB_LEN, RAM_LEN};

const MAX_BLOCKS: usize = 48;

/// Addresses in the emulator's own memory that the generated code uses.
pub struct Layout {
    pub ram: u32,
    pub fb: u32,
    pub regs: u32,
    pub fr: u32,
    pub fo: u32,
    pub cf: u32,
    pub icount: u32,
    pub rip: u32,
}

// locals: 0 = instruction limit; 1 = the Cpu, for slow accesses; 2..=17 registers; then the rest of the CPU state and scratch
const CPU: u32 = 1;
const R: u32 = 2;
const FR: u32 = 18;
const FO: u32 = 19;
const IC: u32 = 20;
const RIP: u32 = 21;
const T: u32 = 22; // address
const A: u32 = 23;
const B: u32 = 24;
const V: u32 = 25; // result
const CF: u32 = 26; // i32
const PC: u32 = 27; // i32
const C: u32 = 28; // i32, saved carry
const I64S: u32 = 24;
const I32S: u32 = 3;

struct Code(Vec<u8>);

#[rustfmt::skip]
#[allow(dead_code)]
mod w {
    pub const LOOP: u8 = 0x03; pub const BLOCK: u8 = 0x02; pub const IF: u8 = 0x04; pub const ELSE: u8 = 0x05; pub const END: u8 = 0x0B;
    pub const VOID: u8 = 0x40; pub const I64: u8 = 0x7E; pub const I32: u8 = 0x7F;
    pub const SELECT: u8 = 0x1B;
    pub const EQZ32: u8 = 0x45; pub const NE32: u8 = 0x47; pub const AND32: u8 = 0x71; pub const OR32: u8 = 0x72;
    pub const EQZ: u8 = 0x50; pub const EQ: u8 = 0x51; pub const NE: u8 = 0x52; pub const LT_S: u8 = 0x53; pub const LT_U: u8 = 0x54; pub const GE_U: u8 = 0x5A;
    pub const ADD: u8 = 0x7C; pub const SUB: u8 = 0x7D; pub const MUL: u8 = 0x7E; pub const AND: u8 = 0x83; pub const OR: u8 = 0x84; pub const XOR: u8 = 0x85;
    pub const SHL: u8 = 0x86; pub const SHR_S: u8 = 0x87; pub const SHR_U: u8 = 0x88;
    pub const WRAP: u8 = 0xA7; pub const EXTEND_U: u8 = 0xAD;
}
use w::*;

impl Code {
    fn u(&mut self, mut v: u64) {
        loop {
            let b = v as u8 & 0x7F;
            v >>= 7;
            self.0.push(if v == 0 { b } else { b | 0x80 });
            if v == 0 {
                break;
            }
        }
    }
    fn s(&mut self, mut v: i64) {
        loop {
            let b = v as u8 & 0x7F;
            v >>= 7;
            let done = v == 0 && b & 0x40 == 0 || v == -1 && b & 0x40 != 0;
            self.0.push(if done { b } else { b | 0x80 });
            if done {
                break;
            }
        }
    }
    fn o(&mut self, ops: &[u8]) {
        self.0.extend_from_slice(ops);
    }
    fn get(&mut self, l: u32) {
        self.0.push(0x20);
        self.u(l as u64);
    }
    fn set(&mut self, l: u32) {
        self.0.push(0x21);
        self.u(l as u64);
    }
    fn c64(&mut self, v: u64) {
        self.0.push(0x42);
        self.s(v as i64);
    }
    fn c32(&mut self, v: i32) {
        self.0.push(0x41);
        self.s(v as i64);
    }
    fn br(&mut self, depth: usize) {
        self.0.push(0x0C);
        self.u(depth as u64);
    }
    fn mem(&mut self, op: u8, offset: u32) {
        self.o(&[op, 0]);
        self.u(offset as u64);
    }
    fn mask(&mut self, sz: u8) {
        if sz < 3 {
            self.c64(MASK[sz as usize]);
            self.o(&[AND]);
        }
    }
    /// Shift left so the operand's sign bit is bit 63.
    fn up(&mut self, sz: u8) {
        if sz < 3 {
            self.c64(64 - BITS[sz as usize] as u64);
            self.o(&[SHL]);
        }
    }
    fn sext(&mut self, sz: u8) {
        if sz < 3 {
            self.up(sz);
            self.c64(64 - BITS[sz as usize] as u64);
            self.o(&[SHR_S]);
        }
    }
    fn rd(&mut self, r: u8, sz: u8) {
        if r >= 20 {
            self.get(r as u32 - 20 + R);
            self.c64(8);
            self.o(&[SHR_U]);
        } else {
            self.get(r as u32 + R);
        }
        self.mask(sz);
    }
    /// Register <- local V (already masked).
    fn wr(&mut self, r: u8, sz: u8) {
        let l = if r >= 20 { r as u32 - 20 + R } else { r as u32 + R };
        if sz >= 2 {
            self.get(V);
        } else {
            let sh = if r >= 20 { 8 } else { 0 };
            self.get(l);
            self.c64(!(MASK[sz as usize] << sh));
            self.o(&[AND]);
            self.get(V);
            self.c64(sh);
            self.o(&[SHL, OR]);
        }
        self.set(l);
    }
    /// Leave the operand's address in local T.
    fn ea(&mut self, op: &Op) {
        let mut n = 0;
        if op.base != 16 {
            self.get(op.base as u32 + R);
            n += 1;
        }
        if op.idx != 16 {
            self.get(op.idx as u32 + R);
            self.c64(op.sc as u64 & 3);
            self.o(&[SHL]);
            n += 1;
        }
        if op.disp != 0 || n == 0 {
            self.c64(op.disp as i64 as u64);
            n += 1;
        }
        for _ in 1..n {
            self.o(&[ADD]);
        }
        if op.sc & 0x80 != 0 {
            self.mask(2);
        }
        self.set(T);
    }
    /// Push the value at address T.
    fn load(&mut self, y: &Layout, sz: u8) {
        self.get(T);
        self.c64(RAM_LEN as u64 - 8);
        self.o(&[LT_U, IF, I64]);
        self.get(T);
        self.o(&[WRAP]);
        self.mem([0x31, 0x33, 0x35, 0x29][sz as usize], y.ram);
        self.o(&[ELSE]);
        self.sync_icount(y);
        self.get(T);
        self.c32(sz as i32);
        self.get(CPU);
        self.o(&[0x10, 0, END]);
    }
    /// Store local V at address T.
    fn store(&mut self, y: &Layout, sz: u8) {
        let op = [0x3C, 0x3D, 0x3E, 0x37][sz as usize];
        self.get(T);
        self.c64(RAM_LEN as u64 - 8);
        self.o(&[LT_U, IF, VOID]);
        self.get(T);
        self.o(&[WRAP]);
        self.get(V);
        self.mem(op, y.ram);
        self.o(&[ELSE]);
        self.get(T);
        self.c64(FB_BASE);
        self.o(&[SUB]);
        self.c64(FB_LEN as u64 - 8);
        self.o(&[LT_U, IF, VOID]);
        self.get(T);
        self.c64(FB_BASE);
        self.o(&[SUB, WRAP]);
        self.get(V);
        self.mem(op, y.fb);
        self.o(&[ELSE]);
        self.sync_icount(y);
        self.get(T);
        self.c32(sz as i32);
        self.get(V);
        self.get(CPU);
        self.o(&[0x10, 1, END, END]);
    }
    fn sync_icount(&mut self, y: &Layout) {
        self.c32(y.icount as i32);
        self.get(IC);
        self.mem(0x37, 0);
    }
    fn flags(&mut self, sz: u8, overflow: impl FnOnce(&mut Code)) {
        self.get(V);
        self.up(sz);
        self.set(FR);
        overflow(self);
        self.set(FO);
    }
    /// V <- A (op) B with flags; operands masked. `o` as in `Cpu::alu`.
    fn alu(&mut self, o: u8, sz: u8) {
        let carry = o == 2 || o == 3;
        if carry {
            self.get(CF);
            self.set(C);
        }
        self.get(A);
        self.get(B);
        self.o(&[match o { 0 | 2 => ADD, 1 => OR, 4 => AND, 6 => XOR, _ => SUB }]);
        if carry {
            self.get(C);
            self.o(&[EXTEND_U, if o == 2 { ADD } else { SUB }]);
        }
        self.mask(sz);
        self.set(V);
        match o {
            0 | 2 => {
                self.get(V);
                self.get(A);
                self.o(&[LT_U]);
            }
            3 | 5 | 7 => {
                self.get(A);
                self.get(B);
                self.o(&[LT_U]);
            }
            _ => self.c32(0),
        }
        if carry {
            // equal operands (sbb), or a result equal to A (adc), carry only with a carry in
            self.get(A);
            self.get(if o == 2 { V } else { B });
            self.o(&[EQ]);
            self.get(C);
            self.o(&[AND32, OR32]);
        }
        self.set(CF);
        self.flags(sz, |c| match o {
            0 | 2 | 3 | 5 | 7 => {
                let add = o == 0 || o == 2;
                c.get(A);
                c.get(if add { V } else { B });
                c.o(&[XOR]);
                c.get(if add { B } else { A });
                c.get(V);
                c.o(&[XOR, AND]);
                c.up(sz);
            }
            _ => c.c64(0),
        });
    }
    /// Push the condition as i32 0/1.
    fn cond(&mut self, cc: u8) {
        let zero = |c: &mut Code| {
            c.get(FR);
            c.o(&[EQZ]);
        };
        let less = |c: &mut Code| {
            c.get(FR);
            c.get(FO);
            c.o(&[XOR]);
            c.c64(0);
            c.o(&[LT_S]);
        };
        match cc >> 1 {
            0 | 4 => {
                self.get(if cc < 2 { FO } else { FR });
                self.c64(0);
                self.o(&[LT_S]);
            }
            1 => self.get(CF),
            2 => zero(self),
            3 => {
                self.get(CF);
                zero(self);
                self.o(&[OR32]);
            }
            6 => less(self),
            _ => {
                zero(self);
                less(self);
                self.o(&[OR32]);
            }
        }
        if cc & 1 != 0 {
            self.o(&[EQZ32]);
        }
    }
    fn shift(&mut self, o: u8, c: u32, sz: u8) {
        let bits = BITS[sz as usize];
        let top = bits as u64 - 1;
        // V <- A shifted; CF; for rotates only CF and OF change
        self.get(A);
        match o {
            0 | 1 => {
                let l = if o == 0 { c } else { bits - c } as u64;
                self.c64(l);
                self.o(&[SHL]);
                self.get(A);
                self.c64(bits as u64 - l);
                self.o(&[SHR_U, OR]);
            }
            5 | 7 => {
                if o == 7 {
                    self.sext(sz);
                }
                self.c64(c as u64);
                self.o(&[if o == 5 { SHR_U } else { SHR_S }]);
            }
            _ => {
                self.c64(c as u64);
                self.o(&[SHL]);
            }
        }
        self.mask(sz);
        self.set(V);
        let (from, bit) = match o { 0 => (V, 0), 1 => (V, top), 5 | 7 => (A, c as u64 - 1), _ => (A, bits as u64 - c as u64) };
        self.get(from);
        self.c64(bit);
        self.o(&[SHR_U, WRAP]);
        self.c32(1);
        self.o(&[AND32]);
        self.set(CF);
        if o >= 4 {
            self.get(V);
            self.up(sz);
            self.set(FR);
        }
        match o {
            7 => self.c64(0),
            5 => {
                self.get(A);
                self.up(sz);
            }
            _ => {
                // sign of the result ^ (carry, or for ror the bit below the sign)
                self.get(V);
                self.up(sz);
                if o == 1 {
                    self.get(V);
                    self.up(sz);
                    self.c64(1);
                    self.o(&[SHL]);
                } else {
                    self.get(CF);
                    self.o(&[EXTEND_U]);
                    self.c64(63);
                    self.o(&[SHL]);
                }
                self.o(&[XOR]);
            }
        }
        self.set(FO);
    }
}

fn form(k: K) -> Option<(u8, u8)> {
    let k = k as u8;
    (k < 40).then_some((k / 8, k % 8)) // (Rr Rm Mr Ri Mi, operation)
}

/// Can this instruction be translated? `rest` = the ops after it in its block.
fn supported(op: &Op, rest: &[Op]) -> bool {
    match op.k {
        k if form(k).is_some() => true,
        TestRr | TestMr | TestRi | TestMi | MovRr | MovRm | MovMr | MovRi | MovMi | MovzxR | MovzxM | MovsxR | MovsxM | Lea | SetR | SetM
        | CmovR | CmovM | IncR | IncM | DecR | DecM | NegR | NegM | NotR | NotM | Nop | Jmp | Jcc | Next | Cbw | Cwd => true,
        // constant, non-zero, within the operand
        ShiftR | ShiftM => op.r == 16 && (1..BITS[op.sz as usize] as i64).contains(&(op.imm & if op.sz == 3 { 63 } else { 31 })),
        // 64-bit overflow needs a 128-bit product: only where the next flag user is a flag writer
        ImulR | ImulM => op.sz == 2 || op.sz == 3 && flags_unread(rest),
        _ => false,
    }
}

fn flags_unread(rest: &[Op]) -> bool {
    for o in rest {
        match o.k {
            MovRr | MovRm | MovMr | MovRi | MovMi | MovzxR | MovzxM | MovsxR | MovsxM | Lea | NotR | NotM | Nop | Cbw | Cwd | ImulR | ImulM => {}
            k if matches!(form(k), Some((_, o)) if o != 2 && o != 3) => return true,
            TestRr | TestMr | TestRi | TestMi | NegR | NegM => return true,
            _ => return false,
        }
    }
    false
}

fn ends(k: K) -> bool {
    matches!(k, Jmp | Jcc | Next)
}

/// The WebAssembly module for the loop whose head is the block at `ops[head]`; None if the head cannot be translated.
/// `find(rip)` = index of an already decoded block. `single` (tests) stops after the first block.
pub fn compile(ops: &[Op], head: (u32, usize), find: impl Fn(u32) -> Option<usize>, y: &Layout, single: bool) -> Option<Vec<u8>> {
    // the region: (address, ops) of every translatable block reachable from the head
    let block = |i: usize| -> Option<&[Op]> {
        let n = ops[i..].iter().take(70).position(|o| ends(o.k) || !supported(o, &[]) && !matches!(o.k, ImulR | ImulM))?;
        let b = &ops[i..=i + n];
        (ends(b[n].k) && b.iter().enumerate().all(|(j, o)| supported(o, &b[j + 1..]))).then_some(b)
    };
    let mut region: Vec<(u32, &[Op])> = Vec::new();
    let mut todo = vec![head];
    while let Some((rip, i)) = todo.pop() {
        if region.iter().any(|r| r.0 == rip) || region.len() == MAX_BLOCKS {
            continue;
        }
        let Some(b) = block(i) else {
            if rip == head.0 {
                return None;
            }
            continue;
        };
        region.push((rip, b));
        if single {
            break;
        }
        let e = b.last().unwrap();
        if e.k != Next {
            todo.extend(find(e.imm as u32).map(|i| (e.imm as u32, i)));
        }
        if e.k != Jmp {
            todo.extend(find(e.next).map(|i| (e.next, i)));
        }
    }
    region.sort_by_key(|r| r.0);
    let n = region.len();
    let at = |rip: u32| region.iter().position(|r| r.0 == rip);

    let mut c = Code(Vec::new());
    for r in 0..16 {
        c.c32(y.regs as i32);
        c.mem(0x29, r * 8);
        c.set(r + R);
    }
    for (l, a) in [(FR, y.fr), (FO, y.fo), (IC, y.icount)] {
        c.c32(a as i32);
        c.mem(0x29, 0);
        c.set(l);
    }
    c.c32(y.cf as i32);
    c.mem(0x2D, 0);
    c.set(CF);
    c.c32(at(head.0).unwrap() as i32);
    c.set(PC);
    c.o(&[BLOCK, VOID, LOOP, VOID]); // leaving the outer block = back to the interpreter
    (0..n).for_each(|_| c.o(&[BLOCK, VOID]));
    c.get(PC);
    c.o(&[0x0E]);
    c.u(n as u64 - 1);
    (0..n).for_each(|i| c.u(i as u64));

    for (i, (_, b)) in region.iter().enumerate() {
        c.o(&[END]);
        for op in &b[..b.len() - 1] {
            translate(&mut c, op, y);
        }
        let e = b.last().unwrap();
        c.get(IC);
        c.c64(e.n as u64);
        c.o(&[ADD]);
        c.set(IC);
        // `inside` = extra nesting where the jump is emitted
        let go = |c: &mut Code, to: u32, inside: usize| {
            let (top, out) = (n - 1 - i + inside, n - i + inside);
            match at(to).filter(|_| !single) {
                Some(j) if j > i => {
                    if j > i + 1 || inside > 0 {
                        c.br(j - i - 1 + inside);
                    }
                }
                Some(j) => {
                    c.get(IC);
                    c.get(0);
                    c.o(&[GE_U, IF, VOID]);
                    c.c64(to as u64);
                    c.set(RIP);
                    c.br(out + 1);
                    c.o(&[END]);
                    c.c32(j as i32);
                    c.set(PC);
                    c.br(top);
                }
                None => {
                    c.c64(to as u64);
                    c.set(RIP);
                    c.br(out);
                }
            }
        };
        match e.k {
            Jmp => go(&mut c, e.imm as u32, 0),
            Next => go(&mut c, e.next, 0),
            _ => {
                c.cond(e.x);
                c.o(&[IF, VOID]);
                go(&mut c, e.imm as u32, 1);
                c.o(&[END]);
                go(&mut c, e.next, 0);
            }
        }
    }
    c.o(&[END, END]);
    for r in 0..16 {
        c.c32(y.regs as i32);
        c.get(r + R);
        c.mem(0x37, r * 8);
    }
    for (l, a) in [(FR, y.fr), (FO, y.fo), (IC, y.icount), (RIP, y.rip)] {
        c.c32(a as i32);
        c.get(l);
        c.mem(0x37, 0);
    }
    c.c32(y.cf as i32);
    c.get(CF);
    c.mem(0x3A, 0);
    c.o(&[END]);

    let mut m = Code(b"\0asm\x01\0\0\0".to_vec());
    let mut section = |id: u8, f: &dyn Fn(&mut Code)| {
        let mut s = Code(Vec::new());
        f(&mut s);
        m.o(&[id]);
        m.u(s.0.len() as u64);
        m.o(&s.0);
    };
    // types: 0 load (i64 i32 i32) -> i64, 1 store (i64 i32 i64 i32), 2 the loop itself (i64 i32)
    section(1, &|s| s.o(&[3, 0x60, 3, I64, I32, I32, 1, I64, 0x60, 4, I64, I32, I64, I32, 0, 0x60, 2, I64, I32, 0]));
    section(2, &|s| {
        s.o(&[3]);
        s.o(b"\x01e\x01l\x00\x00");
        s.o(b"\x01e\x01s\x00\x01");
        s.o(b"\x01e\x01m\x02\x00\x01");
    });
    section(3, &|s| s.o(&[1, 2]));
    section(7, &|s| s.o(b"\x01\x01f\x00\x02"));
    section(10, &|s| {
        let mut body = Code(vec![2]);
        body.u(I64S as u64);
        body.o(&[I64]);
        body.u(I32S as u64);
        body.o(&[I32]);
        body.o(&c.0);
        s.o(&[1]);
        s.u(body.0.len() as u64);
        s.o(&body.0);
    });
    Some(m.0)
}

fn translate(c: &mut Code, op: &Op, y: &Layout) {
    let sz = op.sz;
    let imm = op.imm as u64 & MASK[sz as usize];
    // read-modify-write of the rm operand: A <- operand, body leaves the result in V
    let rmw = |c: &mut Code, mem: bool, body: &dyn Fn(&mut Code)| {
        if mem {
            c.ea(op);
            c.load(y, sz);
        } else {
            c.rd(op.m, sz);
        }
        c.set(A);
        body(c);
        if mem { c.store(y, sz) } else { c.wr(op.m, sz) }
    };
    if let Some((f, o)) = form(op.k) {
        let mem = f == 1 || f == 2 || f == 4;
        if mem {
            c.ea(op);
            c.load(y, sz);
            c.set(if f == 1 { B } else { A });
        } else {
            c.rd(op.m, sz);
            c.set(A);
        }
        if f >= 3 {
            c.c64(imm);
            c.set(B);
        } else {
            c.rd(op.r, sz);
            c.set(if f == 1 { A } else { B });
        }
        c.alu(o, sz);
        if o != 7 {
            match f { 1 => c.wr(op.r, sz), 2 | 4 => c.store(y, sz), _ => c.wr(op.m, sz) }
        }
        return;
    }
    match op.k {
        TestRr | TestMr | TestRi | TestMi => {
            if matches!(op.k, TestMr | TestMi) {
                c.ea(op);
                c.load(y, sz);
            } else {
                c.rd(op.m, sz);
            }
            c.set(A);
            if matches!(op.k, TestRi | TestMi) { c.c64(imm) } else { c.rd(op.r, sz) }
            c.set(B);
            c.alu(4, sz);
        }
        MovRr => { c.rd(op.r, sz); c.set(V); c.wr(op.m, sz); }
        MovRm => { c.ea(op); c.load(y, sz); c.set(V); c.wr(op.r, sz); }
        MovMr => { c.ea(op); c.rd(op.r, sz); c.set(V); c.store(y, sz); }
        MovRi => { c.c64(imm); c.set(V); c.wr(op.m, sz); }
        MovMi => { c.ea(op); c.c64(imm); c.set(V); c.store(y, sz); }
        MovzxR | MovsxR | MovzxM | MovsxM => {
            if matches!(op.k, MovzxM | MovsxM) { c.ea(op); c.load(y, op.x); } else { c.rd(op.m, op.x); }
            if matches!(op.k, MovsxR | MovsxM) { c.sext(op.x); c.mask(sz); }
            c.set(V);
            c.wr(op.r, sz);
        }
        Lea => { c.ea(op); c.get(T); c.mask(sz); c.set(V); c.wr(op.r, sz); }
        SetR | SetM => {
            c.cond(op.x);
            c.o(&[EXTEND_U]);
            c.set(V);
            if op.k == SetR { c.wr(op.m, 0) } else { c.ea(op); c.store(y, 0) }
        }
        CmovR | CmovM => {
            if op.k == CmovR { c.rd(op.m, sz) } else { c.ea(op); c.load(y, sz) }
            c.rd(op.r, sz);
            c.cond(op.x);
            c.o(&[SELECT]);
            c.set(V);
            c.wr(op.r, sz);
        }
        IncR | IncM | DecR | DecM => rmw(c, matches!(op.k, IncM | DecM), &|c| {
            c.c64(1);
            c.set(B);
            c.get(CF);
            c.set(C);
            c.alu(if matches!(op.k, IncR | IncM) { 0 } else { 5 }, sz);
            c.get(C);
            c.set(CF);
        }),
        NegR | NegM => rmw(c, op.k == NegM, &|c| {
            c.get(A);
            c.set(B);
            c.c64(0);
            c.set(A);
            c.alu(5, sz);
        }),
        NotR | NotM => rmw(c, op.k == NotM, &|c| {
            c.get(A);
            c.c64(MASK[sz as usize]);
            c.o(&[XOR]);
            c.set(V);
        }),
        ShiftR | ShiftM => rmw(c, op.k == ShiftM, &|c| c.shift(op.x, op.imm as u32 & if sz == 3 { 63 } else { 31 }, sz)),
        ImulR | ImulM => {
            if op.k == ImulR { c.rd(op.m, sz) } else { c.ea(op); c.load(y, sz) }
            c.sext(sz);
            if op.x == 1 { c.c64(op.imm as u64) } else { c.rd(op.r, sz); c.sext(sz) }
            c.o(&[MUL]);
            c.set(A);
            c.get(A);
            c.mask(sz);
            c.set(V);
            if sz == 2 {
                c.get(V);
                c.sext(sz);
                c.get(A);
                c.o(&[NE]);
                c.set(CF);
                c.flags(sz, |c| {
                    c.get(CF);
                    c.o(&[EXTEND_U]);
                    c.c64(63);
                    c.o(&[SHL]);
                });
            }
            c.wr(op.r, sz);
        }
        Cbw => { c.rd(0, sz - 1); c.sext(sz - 1); c.mask(sz); c.set(V); c.wr(0, sz); }
        Cwd => { c.rd(0, sz); c.sext(sz); c.c64(63); c.o(&[SHR_S]); c.mask(sz); c.set(V); c.wr(2, sz); }
        _ => {}
    }
}
