#!/usr/bin/env python3
"""Press every key of the home menu with no network, in the emulator and in real QEMU. keys.py <kernel ELF> <kernel.bin>

After each one, Z must still change the text size: that line in the log shows the home screen is back and listening."""
import json, os, pathlib, re, socket, subprocess, sys, tempfile, time

elf, image = sys.argv[1:3]
HERE = pathlib.Path(__file__).resolve().parent.parent
EMU = next(HERE.glob("target/*/release/nc110-emu"))
KEYS = ["s", "s s", "w esc", "f12 f12", "g spc esc", "d esc", "t esc", "z", "l l", "l s l", "g esc s", "s"]
CODE = dict(esc="01", s="1f", w="11", f12="58", g="22", d="20", t="14", z="2c", l="26", r="13", spc="39")
presses = [k for keys in KEYS for k in (*keys.split(), "z")]


def judge(where, log, restarted):
    alive, want = log.count("home: Z -> text size"), presses.count("z")
    panic = re.search(r"PANIC.*\n.*", log)
    before = re.findall(r"home: .*", log[:panic.start()])[-1:] if panic else ""
    ok = alive == want and not panic and restarted
    print(f"{where}: {'ok' if ok else 'FAIL'}: {alive} of {want} times back at the home screen, R restarted: {restarted}", panic and panic[0].split("\n"), before)
    return ok


def emulator():
    steps = [x for k in presses for x in ("key:" + CODE[k], "wait:800")]
    r = subprocess.run([EMU, "run", image, "wait:4000", *steps, "key:" + CODE["r"], "wait:3000"], capture_output=True, text=True,
                       env=dict(os.environ, TICKS="2"))  # slower, and keys pile up while the tunnel tables are built: the kernel drops what follows Esc
    return judge("emulator", r.stdout, "hard reset via 0xCF9" in r.stdout and "stopped: Reset" in r.stderr)


def qemu():
    with tempfile.TemporaryDirectory() as d:
        body = re.search(r'b"NC110K1\\n\\\n(.*?)";', (HERE / "src/lib.rs").read_text(), re.S)[1]
        pathlib.Path(d, "key").write_bytes(b"NC110K1\n" + bytes(int(x, 16) for x in re.findall(r"\\x(..)", body)))
        log = pathlib.Path(d, "serial")
        log.touch()
        q = subprocess.Popen(["qemu-system-x86_64", "-machine", "q35", "-m", "64", "-display", "none", "-no-reboot", "-serial", f"file:{log}",
                              "-qmp", f"unix:{d}/qmp,server=on,wait=off", "-kernel", elf, "-initrd", f"{d}/key", "-append", "bmctl nic=mmio q35fb",
                              "-netdev", "hubport,hubid=0,id=n0", "-device", "rtl8139,netdev=n0"], stderr=subprocess.DEVNULL)
        try:
            t0 = time.time()
            while "home: menu up" not in log.read_text(errors="replace"):
                assert time.time() - t0 < 60, "QEMU never reached the home screen"
                time.sleep(.1)
            time.sleep(1)
            s = socket.socket(socket.AF_UNIX)
            s.connect(f"{d}/qmp")
            f = s.makefile("rw")
            f.readline()
            for cmd in [{"execute": "qmp_capabilities"}] + [
                    {"execute": "send-key", "arguments": {"keys": [{"type": "qcode", "data": k}]}} for k in (*presses, "r")]:
                f.write(json.dumps(cmd) + "\n")
                f.flush()
                time.sleep(.8)
            try:
                q.wait(5)
            except subprocess.TimeoutExpired:
                pass
            return judge("QEMU", log.read_text(errors="replace"), q.poll() is not None)
        except BrokenPipeError:  # it reset on the way
            return judge("QEMU", log.read_text(errors="replace"), False)
        finally:
            q.kill()
            q.wait()


sys.exit(not all([emulator(), qemu()]))
