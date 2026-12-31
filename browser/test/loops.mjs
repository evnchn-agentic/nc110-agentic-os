// Tests of the loops that src/jit.rs compiles. Needs the wasm built with --features test.
//   node loops.mjs fuzz <wasm> <cases >results      one instruction at a time, driven by fuzz.py
//   node loops.mjs run <wasm> <kernel.bin>          a whole session with and without compiled loops must end in the same state
import fs from 'fs';
import crypto from 'crypto';

const [mode, wasm, kernel] = process.argv.slice(2);
const program = new WebAssembly.Module(fs.readFileSync(wasm));

function machine(jit) {
  let x, seed = 1n;
  const m = { loops: 0 };
  const add = (code, slot) => {
    const f = new WebAssembly.Instance(new WebAssembly.Module(code), { e: { m: x.memory, l: x.slow_load, s: x.slow_store } }).exports.f;
    const t = x.__indirect_function_table;
    slot ??= t.grow(1);
    t.set(slot, f);
    return slot;
  };
  const env = {
    host_random(p, n) { // the same sequence for both machines
      const b = new Uint8Array(x.memory.buffer, p, n);
      for (let i = 0; i < n; i++) {
        seed = BigInt.asUintN(64, seed * 6364136223846793005n + 1442695040888963407n);
        b[i] = Number(seed >> 56n);
      }
    },
    host_compile(p, n, head) {
      if (!jit) return;
      m.loops++;
      x.loop_ready(head, add(new Uint8Array(x.memory.buffer, p, n).slice()));
    },
  };
  m.x = x = new WebAssembly.Instance(program, { env }).exports;
  m.add = add;
  m.message = () => new Uint8Array(x.memory.buffer, x.message(), x.message_len());
  return m;
}

if (mode === 'fuzz') {
  const { x, add, message } = machine(false);
  const cases = fs.readFileSync(0), LEN = 409, out = [];
  const buf = x.test_buffer();
  let slot, last;
  for (let i = 0; i < cases.length; i += LEN) {
    new Uint8Array(x.memory.buffer, buf, LEN).set(cases.subarray(i, i + LEN));
    const n = x.test_compile();
    if (n) {
      const code = Buffer.from(message());
      if (!last?.equals(code)) slot = add(code, slot);
      last = code;
      x.test_run(slot);
    }
    x.test_result(n ? 1 : 0);
    out.push(Buffer.from(message()));
  }
  process.stdout.write(Buffer.concat(out));
} else {
  // Compiled loops stop only where they jump back, so that machine goes first and the interpreter is stopped at the same counts.
  const image = fs.readFileSync(kernel), STEP = 40e6, STEPS = 90;
  const KEYS = { 9: 0x22, 60: 0x39, 75: 0x01, 77: 0x14, 79: 0x01, 81: 0x2c, 83: 0x20 }; // G, space, Esc, T, Esc, Z, D
  const run = (jit, stops) => {
    const m = machine(jit), { x } = m, log = [];
    const at = x.kernel_buffer(image.length); // this can move the memory, so it goes first
    new Uint8Array(x.memory.buffer, at, image.length).set(image);
    x.power_on();
    x.sync(0, 1798761600, 8);
    for (let i = 0; i < STEPS; i++) {
      if (KEYS[i]) { x.key(KEYS[i]); x.key(KEYS[i] | 0x80); }
      const r = x.run(1e12, stops ? stops[i].n - x.instructions() : STEP);
      if (r) throw new Error(`stopped (${r}): ${Buffer.from(m.message())}`);
      const hash = (p, n) => crypto.createHash('sha1').update(new Uint8Array(x.memory.buffer, p, n)).digest('hex').slice(0, 12);
      log.push({ n: x.instructions(), ram: hash(x.test_ram(), 64 << 20), screen: hash(x.test_screen(), 1024 * 600 * 4) });
    }
    console.log(`${jit ? 'compiled' : 'interpreted'}: ${m.loops} loops compiled, ${x.guest_ms().toFixed(0)} ms of guest time`);
    return log;
  };
  const a = run(true), b = run(false, a);
  const bad = a.findIndex((s, i) => JSON.stringify(s) !== JSON.stringify(b[i]));
  console.log(`${new Set(a.map((s) => s.screen)).size} different screens at ${STEPS} stops`);
  console.log(bad < 0 ? 'memory, screen and instruction count identical at every stop' : `DIFFERS at stop ${bad}: ${JSON.stringify([a[bad], b[bad]])}`);
  process.exitCode = bad < 0 ? 0 : 1;
}
