#!/usr/bin/env python3
"""Build the page: build.py [kernel ELF] -> build/nc110.html, one file with the emulator and the kernel inside."""
import base64, gzip, html, json, os, pathlib, re, struct, subprocess, sys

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


RUST = {"core", "alloc", "std", "compiler_builtins", "panic_abort", "std_detect"}


def notices(wasm):
    """The licence texts of everything in the page that is not from this repository, from the files on this computer. Identical texts once."""
    texts = {}  # the text without its line breaks -> (the text, what it covers)

    def add(name, text):
        assert text.strip(), f"{name}: empty licence"
        texts.setdefault(" ".join(text.split()), (text.strip("\n"), []))[1].append(name)

    repo = HERE.parent
    add("the kernel's drivers ported from Linux, and with them the kernel as a whole", (repo / "LICENSES/GPL-2.0-only.txt").read_text())
    add("the rest of the kernel, and the emulator", (repo / "LICENSES/MIT.txt").read_text())
    add("the Spleen font", (repo / "tools/font/LICENSE.spleen").read_text())

    crates = set()
    for folder, target in ((repo, "x86_64-unknown-none"), (HERE, "wasm32-unknown-unknown")):
        crates |= set(subprocess.run(["cargo", "tree", "--offline", "--locked", "--target", target, "-e", "normal,no-proc-macro", "--prefix", "none", "-f", "{p}"],
                                     cwd=folder, check=True, capture_output=True, text=True).stdout.splitlines())
    registry = pathlib.Path(os.environ.get("CARGO_HOME", pathlib.Path.home() / ".cargo")) / "registry/src"
    for name, version in sorted({tuple(c.split()[:2]) for c in crates if c and not c.startswith("nc110-")}):
        crate = f"{name}-{version[1:]}"
        files = [f for d in registry.glob(f"*/{crate}") for f in sorted(d.iterdir()) if re.match(r"(UN)?LICEN[CS]E|COPYING|COPYRIGHT|NOTICE", f.name, re.I)]
        if any("MIT" in f.name for f in files):  # offered under a choice of licences: MIT, which goes together with the GPL drivers
            files = [f for f in files if not re.search("APACHE|UNLICENSE", f.name)]
        assert files, f"{crate}: no licence file in {registry}"
        for f in files:
            add(crate, f.read_text())

    rust = pathlib.Path(subprocess.run(["rustc", "--print", "sysroot"], cwd=HERE, check=True, capture_output=True, text=True).stdout.strip())
    doc = (rust / "share/doc/rust/COPYRIGHT-library.html").read_text()
    own, others = doc[doc.index('id="in-tree-files"'):].split('id="out-of-tree-dependencies"')
    own = html.unescape(re.sub("<[^>]*>", "", own.split("</h2>")[1]))
    add("Rust's library (core, alloc, std, compiler_builtins)", "\n".join(" ".join(line.split()) for line in own.splitlines() if line.strip()))
    add("Rust's library, the MIT licence (its holders are named above)", (rust / "share/doc/rust/licenses/MIT.txt").read_text())
    add("Rust's library, Unicode data", (rust / "share/doc/rust/licenses/Unicode-3.0.txt").read_text())
    listed = {n.rsplit("-", 1)[0].replace("-", "_"): n for n in re.findall(r"<h3>\S+ (\S+)</h3>", others)}
    shipped = {re.match("lib(.+)-", f.name)[1] for t in ("x86_64-unknown-none", "wasm32-unknown-unknown") for f in (rust / f"lib/rustlib/{t}/lib").glob("*.rlib")}
    assert {"core", "dlmalloc"} <= shipped, "Rust's library is not where it was"
    for n in sorted(shipped):
        if n not in listed:  # part of Rust itself, or Rust ships it without a notice: then it must not be in the page
            assert n in RUST or not re.search(rb"(?<!\d)%d%s" % (len(n), n.encode()), wasm), f"{n}: in the page, but not in Rust's own notices"
            continue
        found = dict(re.findall(r"<summary><code>(.*?)</code></summary>\s*<pre>(.*?)</pre>", others.split(f" {listed[n]}</h3>")[1].split("<h3>")[0], re.S))
        assert found, f"{n}: no licence text in Rust's own notices"
        for name, text in found.items():
            if "APACHE" not in name.upper() or len(found) == 1:
                add(listed[n], html.unescape(text))
    return "\n\n\n".join(f"{'=' * 20}\n{', '.join(names)}\n{'=' * 20}\n\n{text}" for text, names in texts.values())


elf = pathlib.Path(kernel).read_bytes()
page = (HERE / "page.html").read_text()
symbols = [address(elf, rf"_ZN12nc110_kernel{n}") for n in (r"3ssh3PTR17h\w+E\.0", r"3ssh3PTR17h\w+E\.1", r"7console4COLS17h\w+E", r"7console4ROWS17h\w+E")]
page = page.replace("%SYMBOLS%", json.dumps(symbols))
for name, path in (("%WASM%", "target/wasm32-unknown-unknown/release/nc110_browser.wasm"), ("%KERNEL%", "build/kernel.bin")):
    assert page.count(name) == 1
    page = page.replace(name, base64.b64encode(gzip.compress((HERE / path).read_bytes(), mtime=0)).decode())
assert page.count("%NOTICES%") == 1
page = page.replace("%NOTICES%", html.escape(notices((HERE / "target/wasm32-unknown-unknown/release/nc110_browser.wasm").read_bytes()), quote=False))
out = HERE / "build/nc110.html"
out.write_text(page)
print(f"{out}: {out.stat().st_size:,} bytes")
