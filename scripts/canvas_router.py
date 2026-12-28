# SPDX-License-Identifier: BSD-3-Clause
"""Symbios Canvas client for the isolated QEMU control peer."""
import base64
from contextlib import contextmanager
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile

SIZE = {"width": 1180, "height": 740}
STRIP = ("level", "pan", "delay", "fx")


@contextmanager
def canvas_session(test):
    # A private socket prevents changing or stopping a user's other Canvas boards.
    with tempfile.TemporaryDirectory(prefix="lev-") as work:
        env = dict(os.environ, CANVAS_SOCKET=work + "/desk.sock", CANVAS_SESSION="router",
                   XDG_DATA_HOME=work + "/data", XDG_STATE_HOME=work + "/state")
        if test:
            env["CANVAS_HEADLESS"] = "render"
            env.setdefault("LP_NUM_THREADS", "2")
        cli = env.get("CANVAS_CLI", "canvas")
        subprocess.run([cli, "start"], env=env, check=True, stdout=subprocess.DEVNULL)
        try:
            yield Surface(env["CANVAS_SOCKET"], test)
        finally:
            subprocess.run([cli, "stop"], env=env, timeout=8, stdout=subprocess.DEVNULL)


def fields(line):
    return dict(part.split("=", 1) for part in line.split() if "=" in part)


def board(status, lanes, machines):
    state = dict(playing=status["playing"] == "true", fill=status["fill"] == "true",
                 bpm=float(status["bpm"]), pattern=int(status["pat"]), reset=0, finish=0,
                 word=165, target=2, engine=int(lanes[2]["id"]), load=0,
                 meter="Connecting to firmware", preview="Choose an engine")
    items, rows = [], []

    def add(key, kind, label, **opts):
        items.append(dict(id=key, content=dict(kind=kind, value=key, label=label, **opts)))
        return {"item": key}

    def slider(key, label, lo, hi, step):
        return add(key, "slider", label, min=lo, max=hi, step=step)

    def row(*nodes):
        rows.append(dict(row=list(nodes)))

    def readout(key):
        items.append(dict(id=key, content=dict(kind="markdown", markdown=state[key]),
                          live=dict(markdown=dict(value=key))))
        return {"item": key}

    # Keep the fixed signal path above the live counters and controls.
    ink, mint, amber = "#14252d", "#7ee3c1", "#ffbf77"
    shapes = [dict(rect=[0, 0, 1160, 72], radius=7, fill=ink)]
    for n, (label, sub, color) in enumerate((
        ("01    CONTROL", "TCP 9480   /   Score + mixer", mint),
        ("02    SYNTH", "ByteBus   /   Stream 3", amber),
        ("03    RACK", "8 lanes   /   38 machines", mint),
        ("04    HDA", "48 kHz   /   64 frames", amber),
    )):
        x = n * 290
        shapes.extend([dict(text=label, at=[x+24, 23], align="left", size=16, fill=color),
                       dict(text=sub, at=[x+24, 49], align="left", size=14, fill="#c1cdd4")])
        if n:
            shapes.append(dict(line=[x, 13, x, 59], stroke="#3b5059", stroke_width=1))
    items.append(dict(id="path", content=dict(kind="draw", view=[0, 0, 1160, 72], shapes=shapes)))
    rows.append({"item": "path"})
    rows.append(readout("meter"))
    row(add("playing", "toggle", "Run"), add("reset", "button", "Restart"),
        add("fill", "toggle", "Fill"), add("pattern", "choice", "Pattern", options=list(range(16))))
    row(slider("bpm", "Tempo  /  BPM", 20, 300, 0.1),
        slider("word", "ByteBus  /  stream 3", 0, 255, 1))
    row(add("target", "choice", "Swap lane", options=list(range(8))),
        slider("engine", "Machine", 0, len(machines)-1, 1),
        readout("preview"), add("load", "button", "Load machine"))
    for i, lane in enumerate(lanes):
        mute = f"mute{i}"
        state[mute] = lane["audible"] != "true"
        state[f"name{i}"] = f"{i:02}   {lane['machine']}   /   Mute"
        controls = [add(mute, "toggle", state[f"name{i}"])]
        items[-1]["live"] = {"label": {"value": f"name{i}"}}
        for key, lo, hi in zip(STRIP, (0, -1, 0, 0), (1.25, 1, 1, 1)):
            state[key + str(i)] = float(lane[key])
            controls.append(slider(key + str(i), key.title(), lo, hi, 0.01))
        row(*controls)
    rows.append(add("finish", "button", "End session"))
    return dict(title="Leviathan   /   Media Router", items=items, state=state,
                layout=dict(column=rows), transient=True, reset_state=True, show=True)


class Surface:
    def __init__(self, path, test):
        self.path = path
        self.test = test

    def call(self, command, **kw):
        req = dict(protocol=1, session="router", request=dict(command=command, board="desk", **kw))
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(5)
            sock.connect(self.path)
            sock.sendall(json.dumps(req).encode() + b"\n")
            with sock.makefile("rb") as stream:
                result = json.loads(stream.readline())
        if not result["ok"]:
            raise RuntimeError(result["error"])
        return result["result"]

    def connect(self, control):
        self.control = control
        data = control.request(b"STATUS\nLANES\nMACHINES\n").splitlines()
        lanes = [fields(line) for line in data if line.startswith("LANE ")]
        self.machines = [v.split(":")[1] for v in fields(data[-1])["list"].split(",")]
        assert len(lanes) == 8 and len(self.machines) == 38
        doc = board(fields(data[0]), lanes, self.machines)
        self.call("board_apply", **doc)
        self.last = doc["state"]
        print("Canvas connected to guest TCP 9480", flush=True)

    def tick(self, i):
        if self.test:
            self.perform(i)
        s = self.call("state_get")["state"]
        commands = []
        if s["finish"]:
            return None
        for key, command in (("playing", "PLAY" if s["playing"] else "STOP"),
                             ("reset", "RESET"), ("fill", "FILL " + ("ON" if s["fill"] else "OFF")),
                             ("pattern", f"PATTERN NOW {int(s['pattern'])}"),
                             ("bpm", f"BPM {s['bpm']:.1f}"),
                             ("load", f"LANE {int(s['target'])} MACHINE {int(s['engine'])}")):
            if self.last[key] != s[key]:
                commands.append(command)
        for lane in range(8):
            mute = f"mute{lane}"
            if self.last[mute] != s[mute]:
                commands.append(f"LANE {lane} MUTE " + ("ON" if s[mute] else "OFF"))
            keys = [key + str(lane) for key in STRIP]
            if any(self.last[k] != s[k] for k in keys):
                commands.append(f"LANE {lane} MIX " + " ".join(f"{s[k]:.3f}" for k in keys))
        update = {}
        if commands or i % (10 if self.test else 25) == 1:
            request = "\n".join(commands + ["STATUS", "LANES"]) + "\n"
            replies = self.control.request(request.encode("ascii")).splitlines()
            if any(line.startswith("ERR ") for line in replies):
                raise RuntimeError(replies)
            status = fields(replies[len(commands)])
            strips = [fields(line) for line in replies if line.startswith("LANE ")]
            assert len(strips) == 8 and status["ports"] == "2"
            for idx, strip in enumerate(strips):
                update[f"name{idx}"] = f"{idx:02}   {strip['machine']}   /   Mute"
            xruns = status["xruns"].removeprefix("Some(").rstrip(")")
            misses = status["misses"].removeprefix("Some(").rstrip(")")
            if self.test and misses != getattr(self, "misses", "0"):
                print("Late callback counter", misses, "at", status["up_ms"], "ms", flush=True)
            self.misses = misses
            update["meter"] = (
                f"**GUEST**     ·     {status['bpm']} BPM     ·     Pattern {status['pat']}"
                f"     ·     {'Playing' if status['playing']=='true' else 'Stopped'}"
                f"     ·     {status['xfab']} relays     ·     {xruns} xruns     ·     {misses} late")
            if commands:
                print("Canvas → TCP", commands, "→", replies[:len(commands)], flush=True)
            if self.test:
                assert float(status["bpm"]) == round(s["bpm"], 1)
                assert int(status["pat"]) == s["pattern"]
                assert status["playing"] == str(s["playing"]).lower()
                assert status["fill"] == str(s["fill"]).lower()
                for idx, strip in enumerate(strips):
                    assert (strip["audible"] == "false") == s[f"mute{idx}"]
                    for key in STRIP:
                        assert abs(float(strip[key]) - s[key + str(idx)]) < 0.001
                if i >= 100:
                    assert strips[2]["machine"] == "fm4"
        update["preview"] = f"**{self.machines[int(s['engine'])]}**  /  Lane {int(s['target'])}"
        changes = {k: v for k, v in update.items() if s[k] != v}
        if changes:
            self.call("state_set", values=changes)
        self.last = s
        return int(s["word"])

    def perform(self, i):
        # Only the isolated test instance accepts simulated pointer input.
        if i == 12:
            self.call("stand_in", size=SIZE, input=[{"click": "fill"},
                      {"drag": "bpm", "from": [0.4, 0.5], "to": [0.55, 0.5]}])
            after = self.call("state_get")["state"]
            assert after["fill"] and after["bpm"] != 138.5, after
        if i in (45, 78):
            self.call("state_set", values={f"mute{lane}": i == 45 for lane in range(8)})
        if i == 100:
            self.call("state_set", values=dict(engine=1, pattern=1, bpm=116, pan2=0.4,
                                                level2=0.8, delay2=0.22, fx2=0.12))
            self.call("stand_in", size=SIZE, input=[{"click": "load"}])
        if i == 125:
            shot = self.call("snapshot", size=SIZE)
            Path("test/canvas.png").write_bytes(base64.b64decode(shot["png"]))
        if i in (145, 160):
            self.call("stand_in", size=SIZE, input=[{"click": "playing"}])
            assert self.call("state_get")["state"]["playing"] == (i == 160)
        if i == 195:
            self.call("state_set", values=dict(bpm=138.5, pattern=2, fill=False))
        self.call("state_set", values={"word": i & 255})
