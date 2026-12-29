# Leviathan Media Router v0.2

A bootable Rust instrument that plays a tracker pattern bank and responds to control messages over Ethernet. It runs as an x86-64 UEFI application. The music is synthesized on the machine that boots it.

[Leviathan](https://github.com/JosiahAlanLee/Leviathan) supplies the tracker, synthesizers and [ByteBus LAN protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md). [Arr-net](https://github.com/JosiahAlanLee/arr_net) supplies the network stack, Ethernet framing and firmware support. This repository connects them to an Intel HD Audio output driver.

**Experimental.** The QEMU prototype exchanges control packets and produces stereo sound. On the test host, KVM passed the 30-second timing check. Software emulation repeated audio buffers and missed deadlines. An offline tracker build, which skips networking, has booted from USB on an HP 15-f033wm laptop ([#4](https://github.com/JosiahAlanLee/leviathan_media_router/pull/4)). Analog sound output and networking on real hardware remain unverified.

## What plays

The first four of sixteen 16-row patterns are populated in place on the firmware heap (`0`: 1x four-on-the-floor drive at 124.0 BPM, `1`: 1x swung broken electro, `2`: 0.5x half-time dub sub, `3`: 2x double-time acid rush). On boot, a kick keeps time under an eighth-note ByteBus pulse, syncopated four-operator FM bass and an Otis Twin drone. The test peer sends `0xA5` to the ByteBus voice. The register published by the tracker stays local, so the two endpoints can influence each other without echoing every received word back.

| Link | Test peer | Firmware | Job |
| --- | --- | --- | --- |
| Control | 192.168.77.1 UDP 9488 | 192.168.77.2 UDP 9489 | Studio routes and health queries, with status and live control on TCP 9480 |
| Synth | 192.168.78.1 UDP 9489 | 192.168.78.2 UDP 9489 | Publishes stream 1 and receives stream 3 (`stealth`, zero TCP listeners, ignores `BBQ1`) |

The QEMU harness sends 0x0F on control stream 2 and expects 0xF0 on synth stream 102, then opens TCP 9480 on the control link to adjust tempo, switch patterns, hot-swap lane 2 to `acid` with updated level/pan/delay sends, and add/remove a live `xor:0x33` cross-NIC route. Ordinary IP traffic stays on its own link. The hardware profile uses the identity transform on the boot route. Single-NIC firmware combines the two roles when only one supported device is found.

Only control state travels over the network. The endpoint sends at most 25 updates per second and releases the remote word after 750 ms without a fresh packet. The [wire protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md) has no authentication. Keep it on a trusted private link. The QEMU test uses two private socket pairs with no network uplink.

## Runtime TCP 9480 control commands (control link only)

Use the control link only on a trusted network. TCP commands are unauthenticated and can change the running score, routes, network configuration, codec settings and screen state. The router serves one client at a time. Read replies as a stream. Each command ends with an `OK`, `ERR` or `LEVIATHAN-EFI` line. Lists can span several packets. Slow readers delay later commands while synthesis continues.

Commands are newline-framed (`\n` or `\r\n`, stream-reassembled up to 256 bytes per line, pipelining-safe):

- `STATUS` / `STAT` / `HELP` — Single-line status record (`bpm`, `pat`, `lanes_mask`, `routes`, `xfab`, HDA `AudioTiming`, and `ReclaimingArenaAllocator` `ArenaStats`) or command summary.
- `ROUTES` / `ROUTE SET <ctrl0|synth1> <src_ip:port> <s_id> <ctrl0|synth1> <dst_ip:port> <d_id> <id|inv|and:MASK|xor:MASK>` / `ROUTE DEL <ctrl0|synth1> <dst_ip:port> <d_id>` / `ROUTE CLEAR` — Inspect, upsert (with fresh egress session entropy), delete, or clear entries in the 8-slot ByteBus Studio forwarding matrix.
- `BPM <20.0..300.0>` — Phase-continuously update Score `SampleClock` BPM and `SynthRack` tempo-synced echo.
- `PATTERN [QUEUE] <0..15>` / `PATTERN NOW <0..15>` / `PATTERN CHAIN` / `CHAIN <p0,p1,...>` — Quantized bar-boundary launch, immediate row-0 jump, or 64-entry chain reprogramming.
- `PLAY` / `STOP` / `RESET` / `FILL <ON|OFF>` / `RX <ON|OFF>` — Score transport, fill gate condition, and remote `BBL1` synthesis modulation toggle.
- `LANES` / `MACHINES` / `LANE <0..7> [GET]` — Inspect all 8 lane strips, all 38 `MachineKind` slugs (`0:kick` .. `37:prism`), or a single lane.
- `LANE <0..7> MACHINE <slug_or_id>` — Hot-swap a lane across all 38 calibrated `SynthRack` engines by slug (`kick`, `fm4`, `acid`, `bbus`, `otis2`, `esq1`, `gendyn`, `prism`, `droid_neural`, ...), PascalCase name, or ID (`0..37`).
- `LANE <0..7> LEVEL <0.0..1.25>` / `PAN <-1.0..1.0>` / `DELAY <0.0..1.0>` / `FX <0.0..1.0>` / `MIX <level> <pan> <delay> [fx]` / `MUTE <ON|OFF>` / `AUDIBLE <ON|OFF>` / `PARAM <0..7> <0.0..1.0>` — Smoothly slew per-lane mixer gains/sends, update audible mute mask, or adjust macro parameters `0..7`.

## Reproduce the prototype

Start in a checkout of this v0.2 router. Clone the tested revisions of [Arr-net #5](https://github.com/JosiahAlanLee/arr_net/pull/5) and [Leviathan #373](https://github.com/JosiahAlanLee/Leviathan/pull/373) as sibling directories. If you already have working copies, use a fresh parent directory for this test.

```sh
git clone https://github.com/JosiahAlanLee/arr_net.git ../arr_net
git -C ../arr_net fetch origin refs/pull/5/head
git -C ../arr_net switch --detach d9786575f7cb9b170c3500f8a0d2ca97106fb849
git clone https://github.com/JosiahAlanLee/Leviathan.git ../Leviathan
git -C ../Leviathan fetch origin refs/pull/373/head
git -C ../Leviathan switch --detach b26c4befbd5da2e7d526f6486b375168b19fc679
```

### Check the instrument on the host

Use stable Rust with rustup. The tests run without a sound card or VM.

```sh
cargo test --locked --features host-check
cargo check --locked --features host-check
cargo check --locked --no-default-features --features hardware,host-check
```

The [audio regression test](tests/bytebus_audio.rs) starts two copies of the same pattern. They must match for half a second. After a state packet enters one copy, the PCM must diverge while the local registers continue to match.

### Boot in QEMU on Linux

Install Bash, Python 3, coreutils, gzip, zip, gdisk, dosfstools, mtools, QEMU x86 with WAV support and OVMF with the 4M firmware pair. The harness expects the Debian/Ubuntu layout under `/usr`. Set `RNET_VM_PREFIX` to a different prefix containing `bin`, `share/qemu` and `share/OVMF` if needed.

```sh
rustup target add x86_64-unknown-uefi
bash scripts/build_uefi.sh snp-qemu
python3 scripts/vm_media_router.py --smoke
```

The [harness](scripts/vm_media_router.py) boots a copy of the virtual USB disk, checks ARP, exchanges state and a health query, exercises live TCP 9480 reconfiguration, verifies non-silent 16-bit stereo audio and reads the guest log from FAT32. The guest uses UEFI boot services for networking and accesses the emulated audio controller directly. No root privileges or physical USB drive are required.

| Output under `target/uefi/test/` | Contents |
| --- | --- |
| `leviathan-out.wav` | Captured Intel HDA output, including any repeated audio |
| `router-serial.log` | Boot milestones and final counters |
| `router.img` | Virtual USB disk containing `LEV0001.TXT` |

### Check timing

The default accelerator is TCG (software emulation). Use `--accel kvm` on a Linux host with access to `/dev/kvm`. This requires hardware virtualization and fails if KVM is unavailable. Each invocation starts a fresh guest and replaces the previous capture. Omit `--smoke` to fail on any underrun or missed deadline in the final USB log.

```sh
python3 scripts/vm_media_router.py --accel kvm
bash scripts/build_uefi.sh soak-qemu
python3 scripts/vm_media_router.py --accel kvm --soak
```

The short test renders about 0.25 seconds. The longer image renders 1,440,000 frames at 48 kHz. After the initial exchange, the harness sends 280 changing words to each port at 10 Hz over 28 seconds. It verifies each inverted relay on the synth port and checks the final counts of accepted words and cross-port relays. WAV capture can be a little shorter than the render because the VM shuts down with audio still queued.

On a Ryzen 5 5600X with QEMU 6.2 and emulated Intel HDA, short TCG runs reported 23–24 underruns and 192 missed deadlines per boot. KVM recorded zero of either in the short and 30-second tests. The harness also counts nonzero 64-frame blocks repeated exactly 1,024 frames later. One TCG capture repeated 1,692 of 1,867 blocks. The first KVM soak repeated 0 of 22,427. This diagnostic is separate from the timing gate because a periodic signal can legitimately repeat.

The driver requests 64 frames every 1.33 ms and queues 16 periods, about 21.33 ms of buffer capacity. End-to-end latency remains unmeasured.

The [driver](src/hda.rs) acknowledges codec responses with controller interrupts masked. Reading time for the network loop preserves the elapsed interval used to detect a full DMA ring wrap. Early health replies and non-silent WAV data alone can miss a buffer repeating while synthesis falls behind.

### Standalone EFI tracker

This workstation runs in the **live-qemu** boot-services image. It uses the EFI keyboard, relative mouse, graphics output and the boot volume. The separate post-ExitBootServices hardware build has no workstation UI. Install the SDL and PulseAudio QEMU modules for interactive playback (PipeWire-Pulse works as the server). Start with the volume down. The demo starts at boot.

```sh
bash scripts/build_uefi.sh live-qemu
bash scripts/workstation.sh
```

The launcher boots without networking and creates a persistent `workstation.img` in `$XDG_DATA_HOME/leviathan-efi` (default `~/.local/share/leviathan-efi`). Rebuilding leaves that disk and its installed firmware alone. Pass an existing raw image as the first argument to open another disk. Close the guest before copying or editing its disk externally.

**First song.** Press F3, then F12 twice for an empty grid. Enter Z, X, C and B. Press F5 to loop it. Press Enter, type `100`, then press Enter again to change the tempo. Use F3 to return to the shell and type `LANE 0 MACHINE fm4`. Return to the grid with F3. Every change is live.

| Tracker keys | Action |
| --- | --- |
| 8 | Switch between tracker and piano roll at the same pattern, lane and step. Escape returns from the roll. |
| Piano roll arrows, Home / End | Move left/right in time, up/down in semitones (MIDI 0–127), jump to the first/last step. Occupied steps focus their pitch. |
| Piano roll 4, Page Up / Down | Write the cursor pitch and advance, or change lanes. Delete clears the lane step regardless of pitch. |
| Arrows, Home, End, Page Up/Down | Move between lanes and rows, jump to the top or bottom, change pattern |
| Z S X D C V G B H N J M and Q 2 W 3 E R 5 T 6 Y 7 U | Two chromatic octaves from C4 |
| Comma / slash, 0, period | Lower / raise octave, cycle advance through 1/2/4/8/0, skip ahead |
| A / F | Undo / redo a grid edit. The numbers next to the shortcuts show how many steps are available. |
| I / O | Slow down / speed up by 1 BPM, including during playback |
| Enter | Type 20–300 BPM with up to one decimal place. Enter applies, Escape cancels, Backspace corrects and Delete clears the entry. F2 saves tempo with the score. |
| Delete / Backspace | Clear cell / clear and advance |
| `<` / `>` (Shift+comma / Shift+period) | Lower / raise the selected lane by 5 percentage points, from 0 to 125%. The arrow buttons beside Redo do the same. |
| Tab, minus / equals | Select and decrease / increase velocity, gate, chance, sound lock, swing, playback rate or lane level |
| [ and ], 9 | Select a named sound parameter, clear that lock on this step. Gold asterisks mark locked notes. Velocities display in hex. |
| Space, F5, F6, F7 | Pause/resume, loop pattern, follow and play order once, mute lane |
| 1, arrows, Home / End | Start a block and extend it in either direction. Press 1 or Escape to deselect. |
| F9 / F10 | Copy the selection or, without one, the whole pattern. Paste the last copy. |
| Backspace / Delete in a block | Cut / clear the selection. Clearing keeps the clipboard. |
| Minus / equals, comma / slash in a block | Shift active notes down / up by one semitone or one octave |
| F11 | Edit the order. Delete clears, Backspace trims, 0–F append up to 64 entries. Enter accepts a nonempty order and Escape cancels. The shell uses decimal IDs. |
| F8 twice / F12 twice | Clear this pattern / all patterns and order. Both retain the mixer. |
| F2 / F4 twice | Save score / load latest valid score, stopped |
| P / Escape during recording | Play the order into a stereo WAV / cancel the take |
| F3 | Switch to the shell and FAT browser. Tab changes pane. |

**Mouse controls in live-qemu and the offline workstation.** Connect a relative mouse before boot. The toolbar below the grid switches views, pauses or resumes playback, and undoes or redoes an edit. Keyboard shortcuts remain available.

| View | Left button | Right button |
| --- | --- | --- |
| Tracker | Click to select a cell. Drag across lanes and steps to select a block for the existing clipboard and transpose controls. | Clear the clicked cell. |
| Piano roll | Click a pitch to write it. Drag an existing note to move it in time or pitch. Click the lane list to change lanes. | Erase a note at its pitch in the active lane. |

Each note move is one undo step. A move to another occupied step is refused. Release outside the roll to cancel. Clicking a different pitch in the same step replaces its pitch and preserves the other fields. Grey notes are references to other lanes.

The workstation accepts UEFI Simple Pointer input. For an unclaimed HID boot mouse it can also request interrupt reports via firmware USB I/O. It leaves bound devices alone and cancels its subscription on shutdown. Attach peripherals before boot and leave them connected for the session. Hot-plug, absolute tablets, wheel input and extra buttons are outside this implementation.

**Instruments.** Click a tracker lane header, or use **INSTRUMENTS** or **?** in either editor. Pick a lane on the left and a machine by name. The star marks the current patch. New instruments start with calibrated defaults. **Apply** commits the patch to this lane across all patterns. **Cancel** or Esc discards the pending choice. The same machine retains its existing patch. Notes, parameter locks and mixer settings remain in place. Locks use the new machine’s parameter meanings. A/F undo and redo the full patch change. F2 saves the assignment with the score after closing the picker.

Use 0–7 for lanes, arrows or Home/End to select, Page Up/Down on compact displays, and Enter to apply. The normal 116×40 view shows all 38 machines and eight parameter values. Selecting a machine alone leaves the current sound unchanged. OtisKit has no loaded kit, and external sample memory is unavailable. Run `ALL_MACHINES=1 bash scripts/test_tracker_instruments.sh` after building l14-sse2 to check assignments in QEMU.

**Synth controls.** Click or drag any of the eight sliders. Use the minus and plus ends for 1% steps or right-click to reset a parameter to its factory value. Compact displays use **Controls** or Tab to switch panels. Space starts or pauses the transport. Changes preview during playback at the existing monitor level. Step locks still override patch values, and some machines leave auxiliary slots unused.

**Apply** groups the edits into one undo step. **Revert** (Backspace) restores the assigned sound and keeps the picker open. **Cancel** (Esc) restores it and closes the picker. Apply or revert before switching lanes or machines. Use F2 after closing the picker to save the project.

**Navigation.** On grids of at least 96 columns by 25 rows, the top bar links Session, Tracker, Roll, Synth, Mixer, FX, Visuals, Files and System. Click a tab or press `:`, use Left and Right to move the highlight and Enter to switch. Esc leaves keyboard navigation. Smaller grids retain their original shortcuts. Visuals needs at least 100 columns and a local workstation display. The tracker remains the startup view.

The blue tab marks the active view. The transport at the right shares playback with the editor. Files is disabled while playback or MIDI monitoring is active. Wait for silence before opening the boot volume. Apply or cancel a synth preview before switching views. Tempo, order and WAV recording keep their own controls until finished.

**Session.** Click a pattern or use the arrows to select one of the 16 patterns without interrupting playback. The colored strip shows note density per step and a star indicates automation. F5 immediately loops the selection. F6 plays the song order once. Enter opens the selected pattern in Tracker. On grids with at least 38 rows, click a lane and step in the map to open Roll at that position. Esc returns to the editor.

**System.** Inspect the build profile, console dimensions, USB MIDI availability, audio counters, order length, undo history and completed visual frames. This view has no hardware configuration controls.

After building l14-sse2, run `bash scripts/test_navigation.sh both` to check tab selection, pattern navigation, the file guard, visual rendering and stereo playback in separate QEMU/KVM visual and audio passes.

**Synth automation.** Press **8** and choose a lane at the right of the piano roll. On grids of at least 80 columns by 34 rows, the graph below the roll shares its 16 steps. Click any of the eight parameter tabs. A star marks a parameter with points. Left-click to set a point or drag to paint across steps. Right-drag to erase. **Clear** removes all points for this parameter in this pattern.

Choose **Hold** for stepped changes, **Linear** for straight ramps or **Smooth** to ease into and out of each point. The last point connects back to the first. A single point sets a constant value. Empty curves use the preset. A note lock takes priority for its parameter. Values range from 0 to 100% and follow pattern rate and swing.

For a live take, click **Record**, then hold the left button in the graph. This loops the selected pattern. Move up or down to set the value at the playhead. Holding still continues writing each step. Release to disarm and keep the loop playing. Another lap overwrites the steps it crosses. Undo reverses the entire gesture. Full pattern copy, paste and clear include curves.

Stop before saving with **F2**. The optional AU01 extension stores nondefault curves with the score CRC. Older builds cannot read scores containing AU01, so keep a backup before switching versions. After building l14-sse2, run `bash scripts/test_automation.sh both` for separate QEMU/KVM visual and real-time audio checks.

**Visuals.** On the local laptop and workstation profiles, click **# VISUALS** in the tracker or piano roll, or press **#**. The view needs a console grid of at least 100 columns and 25 rows. Use **Space** or **Play** to toggle playback. Click a preset or use **1**, **2** or **3**. **Esc** returns to the previous editor while playback continues.

| Preset | Response | Controls |
| --- | --- | --- |
| 1 GYRE | Beat-synced feedback with lane 0 zoom, clip highlights and MIDI color | Warp, Decay, Kick zoom, FX glow, Floor |
| 2 SCOPE | Eight animated traces following lane envelopes, with trails | Decay |
| 3 FX RIBBON | Eight level bars with a send and drive halo | FX glow |

Drag a lit slider to adjust it. Right-click to restore its default. Settings are shared across the three presets and last for the session. SCOPE draws an envelope-driven oscillator for each lane. FX glow estimates send activity from stem peaks and send settings. The extra activity strip appears on grids with at least 36 rows.

The three renderers adapt leviathan-visual-deck v0.2.0. Two 480 × 160 pixel planes and eight stem delays are allocated before HDA starts. The local mixer observes stereo stems only while the view is open. The display loop latches one snapshot per frame and draws four rows per eligible poll through the bounded GOP writer. It skips graphics during multi-block audio catch-up. This view does not load video or use networking.

After building l14-sse2, run `bash scripts/test_visuals.sh both` for separate QEMU/KVM screenshot and audio checks. For a longer run, use `VISUAL_CYCLES=16 bash scripts/test_visuals.sh audio`. The guest logs frame counts per preset, maximum display time, audio timing, xruns and misses.

**Editor colors.** The tracker, piano roll and file manager share a CrunchBang-inspired charcoal theme. Slate blue marks the selection. Sand marks the active corner of a block, the pitch cursor and parameter locks. The piano roll draws the current lane in pale blue and other lanes as thin gray lines. Sage follows playback and lights the stereo meters. Amber and red mark high levels and clipping.

**Graphical mixer.** Click **MIXER** or press **!** from the tracker or piano roll. Each strip controls one lane across every pattern. Drag the vertical fader for 0–125% gain and the horizontal sliders for stereo pan, Delay and Space FX sends. Space FX feeds the shared Spoon Bender return. A zero send removes that lane’s additional contribution. Mute preserves the settings. Right-click a control to center pan, clear a send or restore 100% gain. The green tick marks unity. The stereo peaks and clip lights show the master output.

Use 0–7 or Left/Right to select a strip, Tab to cycle controls, Up/Down for 1% steps, M to mute and Space to play or pause. Each drag is one undo step. A/F undo and redo. Changes take effect immediately. Stop playback and wait for tails before Save (F2). Back or Esc returns to the previous view. Run `bash scripts/test_graphical_mixer.sh` after the l14-sse2 build on a KVM host to test live playback, USB mouse input and project recall.

**FX rack.** Open MIXER and click **FX RACK** or press X. Select a lane across the top. Drag sliders, click a mode to cycle it, or right-click to reset a control. Use ON/BYPASS to switch a module without losing its settings. Tab selects a control, Up/Down adjust it, B toggles its module and Esc returns to the mixer.

- Delay offers Slapback (17/21 ms) and Ping-Pong (125/167 ms). All lanes sets the baseline send. Lane send adds to it. Changing modes clears the delay tail.
- Space feeds Spoon Bender with ±200 Hz shift, feedback and decay. Raise Lane send to hear it. Both lane sends are shared with the mixer. Bypassing either bus stops new input and lets existing tails fade.
- Master EQ adjusts 120 Hz, 500 Hz, 2.2 kHz and 6.5 kHz by up to ±12 dB.
- Master Drive offers Tape, Tube, Diode, Fold and Crush. Raise Wet mix from zero to hear the effect. Watch the stereo clip indicators while adding gain.

Save with playback stopped. This build loads existing LVT1 scores. Nondefault global rack settings add a 31-byte FX01 extension covered by the score CRC. Older builds cannot read those scores and may fall back to an earlier save. Keep a separate copy if switching versions. Run `bash scripts/test_fx_rack.sh` after the l14-sse2 build to exercise the rack in QEMU/KVM.

**Mix levels.** Use Left/Right in the tracker or Page Up/Down in the piano roll to select a lane. The gain controls affect that lane across the score, support A/F undo and redo, and save with F2. The monitor keys only affect headphone playback.

The L/R meters show sample peaks after limiting and before monitor attenuation. They hold for 167 ms and fall about 30 dB per second. Red CLIP means that side crossed full scale **before** limiting within the last 1.5 seconds of rendered audio. Reduce lane gains to leave headroom. A clean meter cannot rule out drive inside a voice or distortion downstream. The kick deliberately saturates its oscillator before the lane fader.

**Piano roll.** Press 8, aim with the arrows and press 4 to place a note. Each of the 16 columns is one tracker step. A lane holds one note per step. Replacing pitch keeps velocity, gate, probability and locks. The gold key marks the cursor, bar width shows gate, thin grey lines show other lanes and green marks playback. The keyboard note keys, Tab and field adjustments, transport, save/load and A/F history work in either view. Use 8 to change patterns in the grid. Starting a block or pasting a block brings up the grid so all affected lanes are visible. Switching views ends a selection and keeps the clipboard.

**Move a phrase.** Press 1, then Right and Down twice to select two lanes by three rows. F9 copies the highlighted cells, including rests, velocities and sound locks. Move to the destination, optionally changing patterns with Page Down. F10 replaces cells from the top left and selects the pasted block. Press equals to raise it a semitone, then Escape to resume note entry. If a paste would run off the grid or a pitch would leave MIDI 0–127, the entire edit is cancelled. Block operations leave pattern timing and ByteBus automation alone. Whole-pattern copies include both. Each block edit is one undo step.

**Undo and redo.** A and F work from the grid. In the order editor they still enter pattern IDs. Accepting an order or tempo, pasting, clearing a pattern or clearing the whole bank counts as one edit. Notes, locks, timing, lane levels and mutes are reversible too. Undoing or redoing a bank clear leaves playback stopped. Moving, copying and saving keep redo available. A new edit discards the redo branch. F2 saves the current score, and a successful load starts a fresh history. History stays in RAM for up to 32 edits or 32 stored patterns, whichever fills first. Each block edit uses one pattern slot. A bank clear uses 16 stored patterns.

Each volume holds one active tracker project plus numbered snapshots. The grid's F2 alternates between `SCOREA.LVT` and `SCOREB.LVT` and checks readback. F4 checks the version, CRC and contents, then recovers the newest valid generation. LVT1 stores sixteen 16-row patterns, the order, tempo, fill, ByteBus words, mixer, lane patches, synth automation and all eight per-step sound locks. Gate, swing and lock values use whole percentages. Shell F2 still saves `LIVE.CFG`, a control snapshot for the router and mixer. Use tracker F2 to preserve music. Only use trusted boot media. Loaded config scripts can issue instrument commands including routing changes.

**File manager.** Stop playback and let the tail finish. Click **FILES** in the grid or piano roll, or press the backtick key. The charcoal, CrunchBang-inspired Places sidebar filters the boot volume root by recovery scores, snapshots and recordings. Select a row, then **Open** and **Replace** to load that exact generation and clear undo history. Cancel preserves the score. WAV rows show metadata only.

**Save copy** (F2 inside the browser) writes and verifies the first free `SONG00.LVT` through `SONG99.LVT`. Snapshots are separate from startup recovery. After opening a snapshot, use tracker F2 to make it the next startup score. RAM copies vanish on shutdown. Keep the root below 64 entries including unrelated files. At the listing limit only the first 64 entries are considered and new copies are disabled. Use 1–4 for Places, arrows and Page Up/Down to navigate, F5 to refresh, Enter to open and Esc to cancel or close. Run `bash scripts/test_tracker_browser.sh` after the l14-sse2 build to check the USB mouse workflow in QEMU.

**Recording.** P captures the synth before HDA, in 64-frame blocks at 48 kHz, 16-bit stereo. It reserves 24 MiB for a take including four seconds of tails. Keep the order under 127 seconds. Longer takes abort without writing. After the tail the firmware pauses control processing to write the next free `TAKE00.WAV` through `TAKE99.WAV`. Wait for confirmation before closing the window. Live monitoring can still underrun. Use mtools on the stopped image to extract a take.

```sh
mcopy -i "$HOME/.local/share/leviathan-efi/workstation.img@@1048576" ::TAKE00.WAV .
```


### Offline USB tracker for Intel laptops

Run `bash scripts/build_uefi.sh l14` and extract `target/uefi/leviathan-l14-usb.zip` to the root of a dedicated writable FAT32 boot volume. Keep `RNET.TAG` beside `EFI`. Optionally copy a tracker project to `SCOREA.LVT`. Use the one-time UEFI boot menu (Esc then F9 on the HP, F12 on the ThinkPad). This build is unsigned.

The offline app keeps UEFI services active, uses the firmware console for keyboard and a single display, and skips network startup. Audio is experimental on the HP 15-f033wm (Intel 8086:0f04) and ThinkPad L14 Gen 3 (Intel 51c8/51ca). The KVM test uses 2668. Check the numbered LEV logs on USB for the controller, codec and output pin readbacks. On shutdown, HDA stop records the DMA cursor, status and highest absolute 16-bit monitor sample rendered for the ring. A nonzero peak alone cannot confirm speaker output. Create `SILENT.TXT` in the root to skip probing. Silent editing uses approximate timing. Connect a mouse before boot. External display management is outside this build.

#### HP headphone trial

See the [physical HP test results](docs/hp-usb-test.md) for the tested binary, codec readbacks and remaining audio limitations.

The HP 15-f033wm test build uses `bash scripts/build_uefi.sh l14-sse2` and `target/uefi/leviathan-l14-sse2-usb.zip`. It requires Python 3, rust-src and a Rust toolchain supporting unstable target specs and build-std. The test here used Rust 1.100 with `RUSTC_BOOTSTRAP=1` for the build command. The script derives a native SSE2 target from the compiler's own UEFI target and rebuilds core and alloc for the same ABI. The stock l14 target remains available.

On the HP with Realtek 10ec:0282 and subsystem 103c:21dd, the jack starts muted at 0%. Leave headphones disconnected during diagnosis. Use a separate recorder or line meter with monitoring off. The [Linux ALC282 initialization](https://github.com/torvalds/linux/blob/v6.12/sound/pci/hda/patch_realtek.c#L3255-L3289) documents the amplifier timing. On Bay Trail 8086:0f04 the driver checks DMA coherency before starting the stream ([Linux HDA reference](https://github.com/torvalds/linux/blob/v6.12/sound/pci/hda/hda_intel.c#L391-L406)). The laptop DMA buffer spans 32 blocks (42.7 ms).

Apostrophe raises monitor level by two percentage points and semicolon lowers it. With playback stopped and gain above zero, tap K for DAC 02 through mixer 0c or L for DAC 03 through mixer 0d. The selected route feeds jack 21 during playback. Each 400 ms, 200 Hz check has a 50 ms fade at either end and stays out of recordings. Space cancels an active check. Leave a second between checks. The tracker mutes both headphone channels and disables the output pin after a check, on pause or at zero gain. The speaker signal stays off. Backslash stops DMA and requests hardware mute until reboot. An overrun during sound or a stalled stream also cuts monitoring. A firmware freeze can delay these checks.

The numbered USB log records initial jack sense (bit 31), the last user gain before cutout, verified gate changes and the stop mute readback. The monitor peaks are software values. KVM uses a different codec and cannot validate analog jack output.

The newest valid project opens stopped. F6 plays, semicolon and apostrophe change monitor level, F2 saves. To shut down from the tracker, wait for any take to finish, then use F3 and press F10 twice in the shell.

### Laptop and stage profiles

Use `NET` in the shell to see the configured addresses. With no adapter, the display reports zero ports and you can still prepare a profile. With one adapter, both peers use `ctrl0`. A second adapter adds `synth1`. This example assumes a private, isolated two-port rig.

```text
NET ctrl0 10.42.0.2/24 GW NONE PEER 10.42.0.1:9488
NET synth1 10.43.0.2/24 GW NONE PEER 10.43.0.1:9489
BLANK TIMEOUT 180
SAVE /STAGE.CFG
```

Use `LOAD /STAGE.CFG` to recall the setup. Save to `/AUTORUN.CFG` to apply it at startup on the live workstation. A profile includes the active mixer, tempo, pattern, transport, routes, blank timeout and explicit codec overrides. Keep a separate tracker save for the song. Scripts apply line by line. Check the error count and `NET` after loading, particularly when changing machines. Routes contain explicit addresses. Review `ROUTES` when moving peers to another subnet.

- `NET_CFG`, `NET` and `IFCONFIG` share the same grammar. Use `NET RESET` to restore network defaults. Use `SYNTH_PEER ip:port` on a shared link to set a distinct synthesis endpoint.
- Send a remote control address change as the last command on that TCP connection. The guest drains its reply on the old address before rebinding and announcing the new IP. Reconnect on port 9480 at the new address. The KVM `--canvas-test` checks the change, ARP announcement, new connection and subsequent controls. Interactive Canvas does not automatically follow an address change.
- `CODEC PINS` lists discovered outputs. `HDA_DUMP` prints the topology. `CODEC SAVE /HDA.TXT` writes a report locally. `HDA_PIN_MUX <nid> GET` inspects one output. Overrides support `MUX`, `CTL`, `EAPD` and `AMP`. The guest queues changes to discovered pins only and rejects remote `FORCE`. A queue acknowledgment cannot confirm sound at a physical jack. Check pin assignments before reusing any hardware profile.
- Shell F12 or `BLANK ON` blacks out the framebuffer while playback continues. The first key wakes the screen and cancels pending confirmations. Use `BLANK TIMEOUT OFF` to disable idle blanking. **Tracker F12 twice clears the song bank.** Use F3 to leave the tracker before blanking manually.

### Play the guest with Symbios Canvas

![Canvas with all eight mixer lanes](docs/canvas.png)

Install `canvas` and `symbios-canvas` from the [Canvas fork](https://github.com/JosiahAlanLee/symbios-canvas) on your PATH. For live playback use a graphical Linux session, KVM, a PulseAudio or PipeWire-Pulse server and QEMU's `pa` audio module (provided here by `qemu-system-gui`). Turn down your playback level before starting. The guest starts playing at boot.

```sh
bash scripts/build_uefi.sh live-qemu
python3 scripts/vm_media_router.py --accel kvm --canvas
```

The harness starts a private Canvas session and connects two virtual NICs over isolated socket pairs. It reads back the guest mixer and machine list over TCP 9480. Pick a lane and a machine, then press **Load machine** to swap engines. Pattern changes are immediate. The mixer, transport and fill controls send TCP commands. The ByteBus slider drives stream 3 on the synth port. Watch the guest readout for underruns and late callbacks. **End session** closes this guest and its board. Changes last for this session only.

To check the controls without playing through the speakers, run a separate 30-second capture. Run one VM at a time because the harness reuses the test directory. Use a display or prefix the Python command with `xvfb-run -a`.

```sh
bash scripts/build_uefi.sh soak-qemu
python3 scripts/vm_media_router.py --accel kvm --canvas-test
```

The test drives the rendered board with simulated clicks, a drag and state changes. It verifies guest replies, checks that muting all eight lanes silences the WAV and that audio returns, and saves `target/uefi/test/canvas.png`. The strict timing check still fails on any underrun or missed deadline. Use `--smoke` for a functional check only.

## AMD analog audio and USB MIDI

The offline l14-sse2 and workstation-release builds include an experimental AMD HD Audio path for controller `1022:15e3` with external analog headphones or line out. The monitor starts muted on AMD. See [controller limits and DMA teardown](docs/offline-dma.md). The controller and codec on each physical board still need verification.

Connect a class-compliant USB MIDI 1.0 keyboard before boot. The firmware must expose its MIDIStreaming interface through USB I/O. The first available interface on alternate setting 0 with a compatible bulk IN endpoint is used. The tracker listens to cable 0, all channels. It never selects a new USB configuration or sends MIDI. A transfer failure disables input for that boot. Firmware bulk reads request a 1 ms timeout at intervals of at least 4 ms. Firmware can take longer.

- **LIVE** is the default. Play the selected tracker or piano roll lane without changing the score. One incoming note sounds at a time. The newest note takes priority, even during playback. A matching note-off, zero-velocity note-on, or a 30-second hold limit releases the gate. While stopped, the monitor allows up to half a second of release. Escape, CC 120/123 with value zero or MIDI system reset clears the live override.
- **STEP** is available via **@** or the MIDI label on the right of the message row. Stop playback first. Each note-on writes pitch and velocity, keeps the cell's timing and locks, and advances the edit cursor using the tracker step size. A and F undo and redo. F2 saves after release and silence. During playback, input is always live only.
- No MIDI output, clock sync, hotplug rescan or polyphonic keyboard mapping is implemented. Menus, dialogs and WAV recording suppress new MIDI notes. If input is absent, check the numbered USB boot log for `USB MIDI`.

### QEMU checks

Build l14-sse2 first. Use KVM, OVMF, mtools and QEMU with usb-redir support. The tests run with a disposable FAT image and a WAV sink.

```sh
bash scripts/test_hardware.sh intel
bash scripts/test_hardware.sh midi
bash scripts/sim-hda.sh
```

The MIDI test uses a local Unix socket and a simulated bulk input endpoint. It checks live audition, pitches, velocities, undo/redo, both saved score checksums, stereo playback and device release. The AMD simulation substitutes the PCI identity at the two read sites in a separate unsigned test build. It exercises discovery, ownership, codec routing, playback and teardown on QEMU's Intel HDA model. The simulation does not validate physical AMD timing or codec quirks. Never install the simulation image on hardware.

## Restricted workstation release candidate

The `workstation-release` build boots directly into the tracker with the monitor at 0%. Keep headphones disconnected during diagnosis. F3 requests power off. F10 confirms within five seconds and any other key cancels. Outside the prompt F10 pastes. Finish or cancel recording and order editing before shutdown. Escape cancels order editing or recording and otherwise stops following the playhead. Save first with F2. F4 twice restores a score, F5 loops, Space toggles transport and P records a stereo take before monitor gain. Backslash cuts monitor audio until reboot.

The firmware uses the boot volume for its marker, silent-start option, numbered logs, two recovery slots, numbered SONG snapshots and numbered WAV takes. The session allows a filtered root listing of tracker files and rejects arbitrary filenames and general directory operations. There is no shell, configuration script execution, manual pin routing, diagnostic tone, or network setup in the release UI. The shared Rust crates still include router and networking dependencies. The release build disables default features and rejects simultaneous SNP or hardware features.

Use the [private signing prerequisites](docs/private-secure-boot.md), Python 3.11+, Git checkouts of the sibling dependencies at the [pinned revisions](scripts/workstation_pins.json), rust-src and rust-docs. Initialize the development key once before building. Use the following steps in a trusted checkout.

```sh
cargo test --locked --no-default-features --features host-check,workstation-release
RUSTC_BOOTSTRAP=1 bash scripts/build_uefi.sh workstation-release
bash scripts/sign_efi.sh sign workstation-release
bash scripts/test_secure_boot.sh workstation-release
```

The build embeds an SPDX 2.3 development inventory in a read-only `.sbom` section and a detached CMS signature in `.sbomsig`. The signing and test scripts verify the embedded inventory against the local development certificate. The inventory binds the [build inputs and license notices](docs/workstation-provenance.md) to the rebuilt runtime components. This format and its provisional identity metadata have not been approved for Microsoft submission.

The privately signed USB ZIP and VM image are under `target/uefi/private-workstation-release/`. The top-level build ZIP has no EFI signature. Only the disposable firmware stores in the test trust the development certificate. The VM verifies a score save, non-silent recording with muted monitoring, shutdown, and firmware rejection of unsigned and altered copies. Use the original l14-sse2 profile for development controls.

## Source map

- [Firmware entry points](src/main.rs) run the QEMU and hardware loops.
- [Router](src/router.rs) connects the network stack to the shared endpoint and services TCP 9480 control commands. Eight optional relay slots support identity, inversion, AND and XOR.
- [DSP engine](src/dsp_engine.rs) owns the 16-pattern bank, 38-machine `SynthRack` mixer control, synthesis and callback timing.
- DMA mappings in Arr-net’s `rnet-efi` and [floating-point setup](src/fpu.rs) support the experimental hardware path.

The hardware profile leaves boot services and attempts direct control of up to two network adapters and one HDA device. It has only been compiled. Device compatibility, DMA isolation and audio performance remain unverified. To compile it locally without writing any physical media, run `bash scripts/build_uefi.sh hardware`.

## License

[BSD 3-Clause](LICENSE). The sibling projects retain their own licenses.
