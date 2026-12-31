#!/usr/bin/env python3
"""image.py <kernel ELF> <out.bin>: the loadable bytes of the kernel, for the emulator.

The WiFi firmware inside the kernel is Intel's, and there is no WiFi card here to use it, so it is blanked."""
import pathlib, struct, sys

elf = pathlib.Path(sys.argv[1]).read_bytes()
phoff, = struct.unpack_from("<Q", elf, 32)
_, _, off, vaddr, _, filesz = struct.unpack_from("<IIQQQQ", elf, phoff)
assert elf[:4] == b"\x7fELF" and vaddr == 0x100000, "not the NC110 kernel"
img = bytearray(elf[off:off + filesz])
fw = (pathlib.Path(__file__).parent.parent / "fw/iwlwifi-6000g2b-6.ucode").read_bytes()
at = img.find(fw)
assert at > 0 and img.find(fw, at + 1) < 0, "expected exactly one copy of the WiFi firmware"
img[at:at + len(fw)] = bytes(len(fw))
pathlib.Path(sys.argv[2]).write_bytes(img)
print(f"{sys.argv[2]}: {len(img)} bytes, {len(fw)} of them blanked firmware")
