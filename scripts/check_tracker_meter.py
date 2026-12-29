#!/usr/bin/env python3
"""Check the saved fader, both HDA channels and the actual OVMF screen pixels."""
from array import array
from pathlib import Path
import struct
import sys
import wave
import zlib

stress = sys.argv[1] == "1"
log = Path("guest.log").read_text()
assert "USB TRACKER READY audio=true" in log
assert "HDA cutout" not in log and "xruns=0 misses=Some(0)" in log
assert "idle=true master_off=true flushed=true released=true" in log
score = Path("saved.lvt").read_bytes()
assert score[:4] == b"LVT1"
assert zlib.crc32(score[:-4]) == int.from_bytes(score[-4:], "little")
level = struct.unpack_from("<h", score, 14 + score[12])[0]
assert level == (1200 if stress else 730), level
with wave.open("monitor.wav") as w:
    assert w.getparams()[:3] == (2, 2, 48000)
    samples = array("h", w.readframes(w.getnframes()))
    if sys.byteorder == "big":
        samples.byteswap()
    peaks = [max(map(abs, samples[ch::2])) for ch in range(2)]
    assert all(0 < p < 32767 for p in peaks)
    print("Saved gain (milli-units)", level, "monitor peaks", peaks)

# OVMF 1024x768, centered 116 by 40 text grid, 8 by 12 pixels per cell.
for name in ("idle", "mix", "roll", "stop"):
    with open(name + ".ppm", "rb") as f:
        assert f.readline().strip() == b"P6"
        assert f.readline().split() == [b"1024", b"768"]
        assert f.readline().strip() == b"255"
        rgb = f.read()
    def pixel(col):
        pos = ((144 + 23 * 12 + 1) * 1024 + 48 + col * 8) * 3
        return rgb[pos:pos+3].hex()
    for col in (5, 40):
        running = name in ("mix", "roll")
        assert pixel(col + 2) == ("2ecc71" if running else "1b2636"), (name, col)
        assert (pixel(col + 29) == "e74c3c") == (running and stress), (name, col)
    print(name, "L/R and CLIP OK")
