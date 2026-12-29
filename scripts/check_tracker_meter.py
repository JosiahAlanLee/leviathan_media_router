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
    def pixel(col, row=23):
        pos = ((144 + row * 12 + 1) * 1024 + 48 + col * 8) * 3
        return rgb[pos:pos+3].hex()
    # Match the shared title, order strip, charcoal workspace and slate selection.
    assert pixel(0, 0) == "141516"
    assert pixel(0, 1) == "2e2f30"
    assert pixel(0, 30) == "242526"
    assert pixel(93, 22) == "4b6373"
    if name in ("roll", "stop"):
        assert pixel(112, 4) == "4b6373"  # selected lane
        assert pixel(112, 5) == "2e2f30"
        assert any(pixel(0, row) == "efcd97" for row in range(4, 20))
    else:
        assert pixel(4, 3) == "4b6373"  # selected tracker header
        assert pixel(18, 3) == "3e4042"
    for col in (5, 40):
        running = name in ("mix", "roll")
        assert pixel(col + 2) == ("abd3b4" if running else "141516"), (name, col)
        assert (pixel(col + 29) == "e74c3c") == (running and stress), (name, col)
    print(name, "L/R and CLIP OK")
