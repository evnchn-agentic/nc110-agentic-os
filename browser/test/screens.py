#!/usr/bin/env python3
"""Boot the same kernel in real QEMU and in the emulator and compare the screens. screens.py <kernel ELF> <kernel.bin>

Still screens must match pixel for pixel outside the clock, uptime and measured numbers. The two animations are compared
row by row: every row QEMU shows must be one the emulator also computes for some frame. Needs qemu-system-x86_64, pillow, numpy."""
import json, os, pathlib, re, socket, subprocess, sys, tempfile, time
import numpy as np
from PIL import Image

elf, image = map(os.path.abspath, sys.argv[1:3])
HERE = pathlib.Path(__file__).parent.parent
EMU = next(HERE.glob("target/*/release/nc110-emu"))
OUT = HERE / "build/screens"
OUT.mkdir(parents=True, exist_ok=True)
SC = dict(esc="01", d="20", t="14", w="11", z="2c", g="22", spc="39", l="26")
# name, keys to get there from the previous one, rows/columns to ignore (y0, y1, x0, x1)
FOOT = (572, 600, 0, 1024)
STILL = [("home", [], [FOOT]),
         ("try", ["t"], [FOOT]),
         ("wifi", ["esc", "w"], [FOOT]),
         ("text-size-2", ["esc", "z"], [(560, 600, 0, 1024)]),
         ("text-size-3", ["z"], [(560, 600, 0, 1024)])]


def rows_of(px):
    out = []
    for row in px[:, :, 0].astype(np.uint64) << np.uint64(16) | px[:, :, 1].astype(np.uint64) << np.uint64(8) | px[:, :, 2].astype(np.uint64):
        h = 0xCBF29CE484222325
        for p in row.tolist():
            h = (h ^ p) * 0x100000001B3 & 0xFFFFFFFFFFFFFFFF
        out.append(h)
    return out


def qemu_shots():
    with tempfile.TemporaryDirectory() as d:
        key = pathlib.Path(d, "key")
        src = (HERE / "src/lib.rs").read_text()
        body = re.search(r'b"NC110K1\\n\\\n(.*?)";', src, re.S)[1]
        key.write_bytes(b"NC110K1\n" + bytes(int(x, 16) for x in re.findall(r"\\x(..)", body)))
        sock, log = d + "/qmp", d + "/serial"
        q = subprocess.Popen(["qemu-system-x86_64", "-machine", "q35", "-m", "64", "-display", "none", "-no-reboot", "-serial", "file:" + log,
                              "-qmp", f"unix:{sock},server=on,wait=off", "-kernel", elf, "-initrd", str(key), "-append", "bmctl nic=mmio q35fb",
                              "-netdev", "hubport,hubid=0,id=n0", "-device", "rtl8139,netdev=n0"])
        try:
            while not os.path.exists(sock):
                time.sleep(.05)
            s = socket.socket(socket.AF_UNIX)
            s.connect(sock)
            f = s.makefile("rw")
            f.readline()

            def qmp(cmd, **args):
                f.write(json.dumps({"execute": cmd, "arguments": args}) + "\n")
                f.flush()
                while True:
                    r = json.loads(f.readline())
                    if "return" in r or "error" in r:
                        assert "return" in r, r
                        return

            qmp("qmp_capabilities")
            t0 = time.time()
            while "home: menu up" not in open(log, errors="replace").read():
                assert time.time() - t0 < 60, "QEMU never reached the home screen"
                time.sleep(.1)
            time.sleep(6)

            def shot(name):
                p = str(OUT / f"qemu-{name}.png")
                qmp("screendump", filename=p, format="png")
                return np.array(Image.open(p).convert("RGB"))

            def press(k):
                qmp("send-key", keys=[{"type": "qcode", "data": k}])
                time.sleep(.8)

            for name, keys, _ in STILL:
                for k in keys:
                    press(k)
                time.sleep(.5)
                yield name, shot(name)
            press("z")
            press("g")
            time.sleep(4)
            for i in range(3):
                time.sleep(.37)
                yield f"tunnel-{i}", shot(f"tunnel-{i}")
            press("spc")
            for i in range(3):
                time.sleep(.37)
                yield f"plasma-{i}", shot(f"plasma-{i}")
        finally:
            q.kill()
            q.wait()


script = ["wait:7000"]
for name, keys, _ in STILL:
    for k in keys:
        script += ["key:" + SC[k], "wait:800"]
    script += ["wait:500", f"shot:{OUT}/emu-{name}.ppm"]
# Both animations repeat after 512 frames; 18 s covers them if the guest CPU is fast enough (TICKS=2).
anim = lambda name, *keys: ["wait:7000", *(x for k in keys for x in ("key:" + SC[k], "wait:300")), f"rows:18000,{OUT}/{name}.rows"]
runs = [subprocess.Popen([EMU, "run", image, *x], env=dict(os.environ, TICKS="2"), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for x in (script, anim("tunnel", "g"), anim("plasma", "g", "spc"))]
theirs = dict(qemu_shots())
assert [r.wait(100) for r in runs] == [0, 0, 0]
fail = 0
for name, _, ignore in STILL:
    a, b = np.array(Image.open(OUT / f"emu-{name}.ppm")), theirs[name]
    keep = np.ones(a.shape[:2], bool)
    for y0, y1, x0, x1 in ignore:
        keep[y0:y1, x0:x1] = False
    n = int(((a != b).any(2) & keep).sum())
    lit = int((b != b[0, 0]).any(2).sum())
    fail += n > 0
    print(f"{name:12} {n} of {keep.sum()} compared pixels differ ({lit} are not background)")
for effect in ("tunnel", "plasma"):
    mine = {tuple(l.split()) for l in open(OUT / f"{effect}.rows")}
    frames = sum(y == "100" for y, _ in mine)
    fail += frames < 505  # a frame can fall between two samples
    print(f"{effect}: the emulator drew {frames} of the 512 different frames")
    for i in range(3):
        rows = rows_of(theirs[f"{effect}-{i}"])
        miss = [y for y in range(48, 600) if (str(y), f"{rows[y]:x}") not in mine]
        fail += bool(miss)
        print(f"{effect}-{i:<5} {552 - len(miss)} of 552 rows are rows the emulator computed")
sys.exit(bool(fail))
