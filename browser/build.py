#!/usr/bin/env python3
"""Build the page: build.py [kernel ELF] -> build/nc110.html, one file with the emulator and the kernel inside."""
import base64, gzip, json, pathlib, re, struct, subprocess, sys

HERE = pathlib.Path(__file__).resolve().parent
kernel = sys.argv[1] if len(sys.argv) > 1 else HERE.parent / "target/x86_64-unknown-none/release/nc110-kernel"
subprocess.run(["cargo", "build", "--release", "--target", "wasm32-unknown-unknown"], cwd=HERE, check=True)
(HERE / "build").mkdir(exist_ok=True)
subprocess.run([sys.executable, HERE / "image.py", kernel, HERE / "build/kernel.bin"], check=True)


def address(elf, name):
    """Address of the kernel variable whose (mangled) symbol matches `name`."""
    shoff, = struct.unpack_from("<Q", elf, 40)
    secs = [struct.unpack_from("<IIQQQQIIQQ", elf, shoff + 64 * i) for i in range(struct.unpack_from("<H", elf, 60)[0])]
    sym = next(s for s in secs if s[1] == 2)
    found = []
    for o in range(sym[4], sym[4] + sym[5], 24):
        n, _, _, _, value, _ = struct.unpack_from("<IBBHQQ", elf, o)
        n += secs[sym[6]][4]
        if re.fullmatch(name, elf[n:elf.index(b"\0", n)].decode()):
            found.append(value)
    assert len(found) == 1, f"{len(found)} symbols match {name}: the page needs this one to place the mouse pointer"
    return found[0]


elf = pathlib.Path(kernel).read_bytes()
page = (HERE / "page.html").read_text()
symbols = [address(elf, rf"_ZN12nc110_kernel{n}") for n in (r"3ssh3PTR17h\w+E\.0", r"3ssh3PTR17h\w+E\.1", r"7console4COLS17h\w+E", r"7console4ROWS17h\w+E")]
page = page.replace("%SYMBOLS%", json.dumps(symbols))
for name, path in (("%WASM%", "target/wasm32-unknown-unknown/release/nc110_browser.wasm"), ("%KERNEL%", "build/kernel.bin")):
    assert page.count(name) == 1
    page = page.replace(name, base64.b64encode(gzip.compress((HERE / path).read_bytes(), mtime=0)).decode())
out = HERE / "build/nc110.html"
out.write_text(page)
print(f"{out}: {out.stat().st_size:,} bytes")
