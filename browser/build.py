#!/usr/bin/env python3
"""Build the page: build.py [kernel ELF] -> build/nc110.html, one file with the emulator and the kernel inside."""
import base64, gzip, pathlib, subprocess, sys

HERE = pathlib.Path(__file__).resolve().parent
kernel = sys.argv[1] if len(sys.argv) > 1 else HERE.parent / "target/x86_64-unknown-none/release/nc110-kernel"
subprocess.run(["cargo", "build", "--release", "--target", "wasm32-unknown-unknown"], cwd=HERE, check=True)
(HERE / "build").mkdir(exist_ok=True)
subprocess.run([sys.executable, HERE / "image.py", kernel, HERE / "build/kernel.bin"], check=True)
page = (HERE / "page.html").read_text()
for name, path in (("%WASM%", "target/wasm32-unknown-unknown/release/nc110_browser.wasm"), ("%KERNEL%", "build/kernel.bin")):
    assert page.count(name) == 1
    page = page.replace(name, base64.b64encode(gzip.compress((HERE / path).read_bytes(), mtime=0)).decode())
out = HERE / "build/nc110.html"
out.write_text(page)
print(f"{out}: {out.stat().st_size:,} bytes")
