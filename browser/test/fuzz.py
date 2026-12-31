#!/usr/bin/env python3
"""Check the emulator's CPU against QEMU's (the Unicorn library), one instruction at a time.

fuzz.py <kernel ELF> [cases per encoding] [seed] [command]

The command reads cases and writes results (src/case.rs). Default: the interpreter. "node test/loops.mjs fuzz <test wasm>"
checks the WebAssembly that src/jit.rs generates instead; instructions it leaves to the interpreter are listed, not failed.

Takes every instruction the kernel contains, groups them by form (mnemonic, operand kinds and sizes), and runs up to 12
different encodings of each form from random registers, flags and memory in both. Needs: pip install unicorn capstone."""
import collections, pathlib, random, struct, subprocess, sys
import capstone as cs, capstone.x86 as x86, unicorn as uc, unicorn.x86_const as ux

HERE = pathlib.Path(__file__).parent.parent
ELF = pathlib.Path(sys.argv[1]).read_bytes()
PER = int(sys.argv[2]) if len(sys.argv) > 2 else 40
rnd = random.Random(int(sys.argv[3]) if len(sys.argv) > 3 else 1)
CODE, DATA, M64 = 0x200000, 0x300000, 2**64 - 1
CF, ZF, SF, DF, OF = 1, 0x40, 0x80, 0x400, 0x800
NAMES = "rax rcx rdx rbx rsp rbp rsi rdi r8 r9 r10 r11 r12 r13 r14 r15".split()
UREG = {1: [getattr(ux, "UC_X86_REG_" + n.upper()) for n in NAMES],
        0: [getattr(ux, "UC_X86_REG_E" + n[1:].upper()) for n in NAMES[:8]]}
# Not comparable one at a time: they talk to the outside, leave the code, or change privileged state.
SKIP = set("in out insb insd outsb outsd rdtsc cpuid rdmsr wrmsr hlt cli sti lgdt lidt ljmp lcall ret retf retfq iretq int3 int int1 ud2 "
           "rdrand monitor mwait wbinvd smsw syscall sysenter".split())


def full(name):  # any register name -> index of its 64-bit register
    for i, n in enumerate(NAMES):
        if name == n:
            return i
        if i < 8 and name in {"rax": "eax ax al ah", "rcx": "ecx cx cl ch", "rdx": "edx dx dl dh", "rbx": "ebx bx bl bh", "rsp": "esp sp spl",
                              "rbp": "ebp bp bpl", "rsi": "esi si sil", "rdi": "edi di dil"}[n].split():
            return i
        if i >= 8 and name in (n + "d", n + "w", n + "b"):
            return i
    return None


def kernel_instructions():
    """(is 64-bit, bytes) of every instruction in every function of the kernel, by walking its symbol table."""
    shoff, = struct.unpack_from("<Q", ELF, 40)
    shnum, = struct.unpack_from("<H", ELF, 60)
    secs = [struct.unpack_from("<IIQQQQIIQQ", ELF, shoff + 64 * i) for i in range(shnum)]
    text = next(s for s in secs if s[1] == 1 and s[3] == 0x100000)
    sym = next(s for s in secs if s[1] == 2)
    strs = secs[sym[6]]
    at = lambda a, n: ELF[text[4] + a - text[3]:text[4] + a - text[3] + n]
    md64, md32 = cs.Cs(cs.CS_ARCH_X86, cs.CS_MODE_64), cs.Cs(cs.CS_ARCH_X86, cs.CS_MODE_32)
    names = {}
    for o in range(sym[4], sym[4] + sym[5], 24):
        n, info, _, _, val, size = struct.unpack_from("<IBBHQQ", ELF, o)
        name = ELF[strs[4] + n:ELF.index(b"\0", strs[4] + n)].decode()
        names[name] = val
        if info & 15 == 2 and size:
            for i in md64.disasm(at(val, size), val):
                yield 1, bytes(i.bytes)
    for i in md32.disasm(at(names["_start32"], names["start64"] - names["_start32"]), 0):
        yield 0, bytes(i.bytes)


def form(i):
    ops = tuple((o.type, o.size, o.type == x86.X86_OP_REG and i.reg_name(o.reg) in ("ah", "bh", "ch", "dh")) for o in i.operands)
    # an immediate shift by 1 has its own encoding, and shifts by immediates differ from shifts by cl
    return i.mnemonic, tuple(p for p in i.prefix if p), i.opcode[0], ops


def flags_defined(i, before):
    """Which of CF ZF SF OF the manual defines after this instruction (AF and PF are not emulated)."""
    m, every = i.mnemonic.split()[-1], CF | ZF | SF | OF
    if m in ("shl", "sal", "shr", "sar", "rol", "ror", "shld", "shrd"):
        o = i.operands[-1]
        size = i.operands[0].size * 8
        c = (o.imm if o.type == x86.X86_OP_IMM else before[1]) & (63 if size == 64 else 31) if len(i.operands) > 1 else 1
        d = every if c == 0 or c == 1 else every & ~OF
        return d & ~CF if m[0] == "s" and c >= size else d
    if m in ("mul", "imul"):
        return CF | OF
    if m in ("div", "idiv"):
        return 0
    if m in ("bsf", "bsr"):
        return ZF
    if m in ("tzcnt", "lzcnt"):
        return 0
    if m.startswith("bt"):
        return CF | ZF
    return every


def make_case(i, long):
    regs = [rnd.choice((rnd.getrandbits(64), rnd.getrandbits(32), rnd.getrandbits(6), M64 - rnd.getrandbits(4), 1 << rnd.randrange(64)))
            for _ in range(16)]
    code = bytearray(i.bytes)
    m = i.mnemonic.split()[-1]
    if any(s in i.mnemonic for s in ("movs", "stos", "lods", "scas", "cmps")) and i.id in STRING:
        regs[6], regs[7], regs[1] = DATA + 100 + rnd.randrange(32), DATA + 100 + rnd.randrange(32), rnd.randrange(8)
    elif m in ("push", "pop", "call", "leave"):
        regs[4] = DATA + 128
        regs[5] = DATA + 64 if m == "leave" else regs[5]
    for o in i.operands:
        if o.type != x86.X86_OP_MEM or i.id in STRING:
            continue
        want = DATA + 96 + rnd.randrange(32)
        if m == "lea":
            continue
        if m.startswith("bt") and i.operands[1].type == x86.X86_OP_REG:
            r = full(i.reg_name(i.operands[1].reg))
            regs[r] = rnd.randrange(-256, 256) & M64
        b, x = (i.reg_name(r) if r else None for r in (o.mem.base, o.mem.index))
        if b in ("rip", None) and x is None:  # patch the displacement to point at the data
            struct.pack_into("<i", code, i.disp_offset, want - (CODE + len(code) if b == "rip" else 0))
            continue
        d = o.mem.disp
        if b is None:
            regs[full(x)] = (want - d) // o.mem.scale & M64
        elif x is None:
            regs[full(b)] = want - d & M64
        elif full(b) == full(x):
            regs[full(b)] = (want - d) // (1 + o.mem.scale) & M64
        else:
            xi = full(x)
            if not (m.startswith("bt") and xi == full(i.reg_name(i.operands[1].reg) if i.operands[1].type == x86.X86_OP_REG else "x")):
                regs[xi] = rnd.randrange(1 << 16)
            regs[full(b)] = want - d - regs[xi] * o.mem.scale & M64
    if m in ("div", "idiv") and rnd.random() < .7:  # mostly quotients that fit
        regs[2] = 0 if m == "div" or regs[0] >> (i.operands[0].size * 8 - 1) & 1 == 0 else M64
    if not long:
        regs = [r & 0xFFFFFFFF if n < 8 else 0 for n, r in enumerate(regs)]
    fl = 2 | rnd.choice((0, ZF, SF)) | rnd.choice((0, CF)) | rnd.choice((0, OF)) | (rnd.choice((0, 0, DF)) if i.id in STRING else 0)
    return bytes(code), regs, fl, bytes(rnd.choice((rnd.randrange(256), 0, 255)) for _ in range(256))


STRING = {getattr(x86, "X86_INS_" + a + b) for a in ("MOVS", "STOS", "LODS", "SCAS", "CMPS") for b in "BWDQ"}

groups, total = collections.defaultdict(dict), 0
mds = {}
for mode, bits in ((1, cs.CS_MODE_64), (0, cs.CS_MODE_32)):
    mds[mode] = cs.Cs(cs.CS_ARCH_X86, bits)
    mds[mode].detail = True
skipped = collections.Counter()
seen = {}
for long, b in kernel_instructions():
    total += 1
    key = seen.get((long, b))
    if key is None:
        i = next(mds[long].disasm(b, CODE))
        indirect = i.mnemonic in ("jmp", "call") and i.operands[0].type != x86.X86_OP_IMM
        seg = any(o.type == x86.X86_OP_REG and i.reg_name(o.reg) in ("ds", "es", "ss", "fs", "gs", "cs", "cr0", "cr3", "cr4") for o in i.operands)
        key = seen[long, b] = ("skip", i.mnemonic) if i.mnemonic.split()[-1] in SKIP or indirect or seg else (long, form(i))
    if key[0] == "skip":
        skipped[key[1]] += 1
    else:
        groups[key][b] = None

cases = []
for (long, _), encodings in groups.items():
    for b in rnd.sample(list(encodings), min(12, len(encodings))):
        i = next(mds[long].disasm(b, CODE))
        cases += [(i, long, *make_case(i, long)) for _ in range(PER)]
print(f"{total} instructions in the kernel, {len(groups)} forms, {len(cases)} cases")

blob = b"".join(struct.pack("<B16s17Q", long, code.ljust(16, b"\x90"), *regs, fl) + data for i, long, code, regs, fl, data in cases)
command = sys.argv[4].split() if len(sys.argv) > 4 else [next(HERE.glob("target/*/release/nc110-emu")), "fuzz"]
jit, left = "node" in command, collections.Counter()
out = subprocess.run(command, input=blob, stdout=subprocess.PIPE, check=True).stdout
RES = struct.calcsize("<BQ16QQ") + 256
assert len(out) == RES * len(cases)



def qemu(long):
    u = uc.Uc(uc.UC_ARCH_X86, uc.UC_MODE_64 if long else uc.UC_MODE_32)
    u.mem_map(0, 0x800000)  # branches must land somewhere
    return u


machines = {0: qemu(0), 1: qemu(1)}
bad, faults = collections.OrderedDict(), 0
for n, (i, long, code, regs, fl, data) in enumerate(cases):
    st, rip, *rest = struct.unpack_from("<BQ16QQ", out, n * RES)
    mine, mfl, mdata = rest[:16], rest[16], out[(n + 1) * RES - 256:(n + 1) * RES]
    u = machines[long]
    u.ctl_remove_cache(CODE, CODE + 32)
    u.mem_write(CODE, code.ljust(32, b"\x90"))
    u.mem_write(DATA, data)
    count = len(UREG[long])
    for r, v in zip(UREG[long], regs):
        u.reg_write(r, v)
    u.reg_write(ux.UC_X86_REG_EFLAGS, fl)
    try:
        rep = i.prefix[0] in (0xF2, 0xF3) and i.id in STRING
        u.emu_start(CODE, CODE + len(code) if rep else -1 & (M64 if long else 0xFFFFFFFF), count=0 if rep else 1)
        ok = True
    except uc.UcError:
        ok = False
        machines[long] = qemu(long)  # it reports only the first exception of its life
    why = None
    if st == 0 and jit:
        left[i.mnemonic] += 1
        continue
    if st == 0:
        why = "not implemented"
    elif ok != (st == 1):
        why = f"fault: emulator {st == 2}, QEMU {not ok}; rax {regs[0]:#x} rdx {regs[2]:#x} rcx {regs[1]:#x} rsi {regs[6]:#x}, QEMU rax after {u.reg_read(UREG[long][0]):#x}"
    elif not ok:
        faults += 1
        continue
    else:
        theirs = [u.reg_read(r) for r in UREG[long]] + [0] * (16 - count)
        tfl, mask = u.reg_read(ux.UC_X86_REG_EFLAGS), flags_defined(i, regs)
        if jit and i.mnemonic == "imul" and i.operands[0].size == 8:
            mask = 0  # only translated where nothing reads its flags
        m = i.mnemonic.split()[-1]
        if m in ("bsf", "bsr", "tzcnt", "lzcnt"):  # the result for a zero input is undefined
            zero = tfl & ZF if m in ("bsf", "bsr") else tfl & CF
            if zero:
                theirs = mine
        urip = u.reg_read(ux.UC_X86_REG_RIP if long else ux.UC_X86_REG_EIP)
        if theirs != mine:
            d = [(NAMES[k], hex(a), hex(b)) for k, (a, b) in enumerate(zip(mine, theirs)) if a != b]
            why = f"registers (emulator, QEMU): {d}"
        elif (tfl ^ mfl) & mask:
            why = f"flags: emulator {mfl & mask:#x}, QEMU {tfl & mask:#x}"
        elif bytes(u.mem_read(DATA, 256)) != mdata:
            why = "memory"
        elif urip != rip:
            why = f"rip: emulator {rip:#x}, QEMU {urip:#x}"
    if why:
        bad.setdefault((long, form(i)), []).append(f"{i.mnemonic} {i.op_str} [{code.hex()}]: {why}")
for k, v in bad.items():
    print(f"DIFFERS x{len(v)}: {v[0]}")
print(f"forms that differ: {len(bad)} of {len(groups)}; both raised a divide error in {faults} cases")
if jit:
    print(f"compared {len(cases) - sum(left.values())} cases; left to the interpreter:", ", ".join(left))
print("not compared:", ", ".join(f"{m} x{n}" for m, n in skipped.most_common()))
sys.exit(bool(bad))
