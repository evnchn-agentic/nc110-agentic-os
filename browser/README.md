# The NC110 agentic OS in a browser tab

An x86-64 PC emulator that runs exactly one operating system: the one in this repository. One HTML file, about 575 kB,
no server side. It boots a kernel built from the same source as the netbook's, which can be newer than the one installed
there, with Intel's WiFi firmware zeroed.

```
rustup target add wasm32-unknown-unknown
python3 browser/build.py            # after building the kernel as in the main README -> browser/build/nc110.html
```

For a page that others will open, build the kernel without the paths of your home directory in it:

```
NC110_BUILD=$(git rev-parse --short HEAD) cargo --config "target.x86_64-unknown-none.rustflags=[\"--remap-path-prefix=$HOME=~\"]" \
  build --release --features attended
```

## How it works

- `src/cpu.rs`: the interpreter. The kernel is built without floating point or SSE, so about 200 integer instructions are enough.
- `src/jit.rs`: loops that run often are compiled to WebAssembly while the machine runs, about 3 times faster.
- `src/machine.rs`: the devices the kernel talks to, laid out like QEMU's q35 so that `q35fb` on its command line works.
- `page.html`: the page. The machine runs in a worker; the guest clock follows real time at the netbook's 1.66 GHz.
  After 3 minutes without input the page pauses the machine, until the next key, tap or click.

Not emulated, because this kernel does not need it: paging (page tables are checked to be an identity map, otherwise the
machine stops), floating point, self-modifying code, and any network traffic.

The SSH key it boots with is the published test key of RFC 8032, section 7.1.

## Tests

Each compares against QEMU or against the interpreter, on the real kernel. They need `pip install unicorn capstone pillow numpy playwright`,
QEMU and Node. Run from `browser/`, with `K=../target/x86_64-unknown-none/release/nc110-kernel` and `H` = your host's target triple:

```
cargo build --release --target $H
cargo build --release --target wasm32-unknown-unknown --features test --target-dir target/test
W=target/test/wasm32-unknown-unknown/release/nc110_browser.wasm

python3 test/fuzz.py $K                                       # every instruction form of the kernel, against QEMU's CPU
python3 test/fuzz.py $K 40 1 "node test/loops.mjs fuzz $W"    # the same for compiled loops
node test/loops.mjs run $W build/kernel.bin                   # a whole session, compiled against interpreted
python3 test/screens.py $K build/kernel.bin                   # screens and animations, against QEMU
python3 test/keys.py $K build/kernel.bin                      # every menu key without a network, here and in QEMU
python3 test/page.py                                          # the page in Chromium, Firefox, WebKit and an iPhone profile
```

## Licence

The files here are MIT. The built page contains the kernel, which includes the GPL-2.0-only drivers named in the main
README, so whoever publishes the page must offer this repository as its source. `build.py` puts the licence texts of everything else
in the page (the Rust crates, Rust's own library, the Spleen font) inside it, and stops if a crate has none.
