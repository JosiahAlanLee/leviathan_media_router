# HP 15-f033wm USB tracker test

The offline tracker booted from USB and the Realtek codec confirmed that both headphone channels opened and muted again. **Analog playback remains experimental.** Earlier builds produced buzzing and sputtering. These runs did not measure the analog waveform or establish that the noise is gone. Keep headphones disconnected during diagnosis. For an analog measurement, use a recorder or line input with listening disabled.

## Tested build

- Source commit `234bff8ad564f5dac174f48b4770fff327392ffc`, offline `l14-sse2` profile. UEFI boot services remain active. This profile skips networking.
- Intel Bay Trail HDA `8086:0f04`, Realtek ALC282 `10ec:0282`, subsystem `103c:21dd`. GOP 1366 × 768. Stereo 48 kHz, 16-bit PCM, 32 periods of 64 frames.
- SHA-256 of `EFI/BOOT/BOOTX64.EFI` on the returned USB stick and in the tested ZIP was `13e56517fb1269022176a17569acd93fdfc7951d5a08691fb542bdbd9ef8507f`.

Build with the [offline tracker instructions](../README.md#hp-headphone-trial). Boot from the USB volume, wait for the tracker to show 0% MUTED, then use the following checks on separate boots. In each case use F3, F10, F10 to shut down so the log is complete.

## Physical hardware

| USB log | Action | Observation |
| --- | --- | --- |
| `LEV0006.TXT` | Play the score at 0% | 11,263 music blocks. Mix peak 4,143, monitor peak 0. Jack remained closed. Mean DSP time 1,033 µs, maximum 1,226 µs per 1,333 µs block. Zero DSP deadline misses. |
| `LEV0007.TXT` | With playback stopped, press apostrophe once for 2%, then tap K once | One check through DAC 02, mixer 0c and pin 21. Peak 48 matches 2% of the 2,400-count test signal. One verified open and one verified mute. No music blocks. |

Both boots recorded **one HDA xrun each**. The summary counters do not locate it in time. Both recorded a successful shutdown mute. PCI device control changed from `0x0800` to zero on each boot, clearing No Snoop. Its effect on the audible fault is unresolved.

The driver counts a transition after reading back the output pin, both channel mute bits and the disabled speaker pin. The shutdown mute is a separate check. The second run did not exercise the alternate L route, measure the tone duration at the jack or test audible song playback.

Selected lines from `LEV0007.TXT` follow.

```text
HDA PCI DEVCTL before=0x0800 after=Some(0)
HP21 sense=0x80000000 mux=0x0 ctl=0x0 speaker14=0x0 tag=0x10 fmt=0x11 dac02=57/57 mix0c=0/0 jack21=80/80
HP21 stop mute_verified=true
HDA stop lpib=4948 status=0x20 monitor_peak=48 xruns=1
HP21 verified transitions open=1 mute=1
Monitor keys=1 last_user_gain=2 zero_requests=0
Check peak=48 alternate=0 selected=0 ring=32
Monitor checks=1 music_blocks=0 music_peak=0 mix_peak=0 gain=2 mean_us=0 max_us=0 sse2=true
USB power off frames=0 xruns=1 misses=Some(0)
```

## Software checks on the same revision

- `cargo test --locked --features host-check` passed 32 tests. Adding `,l14` passed 34 tests, including simulated stereo mute failures.
- KVM with the emulated HDA codec played about 23 seconds of the score with zero xruns and zero deadline misses. Silent startup without an audio device and alternate-slot score save also passed.
- Captured checks at 4% and 2% peaked at 96 and 48 respectively. Rapid repeated K presses generated one burst. Space shortened a check to about 150 ms, and a check at 0% produced no burst.
- Backslash triggered manual cutout. A separate 145 ms VM stall triggered overload cutout. KVM uses a different codec and cannot verify the HP analog path.

## Follow-up test with timing diagnostics

Keep headphones disconnected. Leave the HP at 0% MUTED. Use F5 in the tracker to loop a pattern for 15 seconds. During playback, press F3 to show cached files, F5 to check that refresh is refused, then F3 to return. Press Space to stop, wait a second and use F3, F5 to refresh at rest. Shut down with F10 twice. On a separate boot repeat the stopped 2% K check above, waiting one second after K before leaving the tracker.

The offline workstation skips automatic browser reads while busy. Stop playback and let the monitor drain before saving, loading or using shell file commands. Retry blocked commands manually. Completed recording writes wait for silence. At rest the first filesystem access pauses the silent DMA stream, then resumes it after the operation, including on file errors.

Compare the two new LEV logs with LEV0006 and LEV0007. Look for nonzero pauses, zero pause_failures, xruns and misses, and a verified shutdown mute. The USB timing line reports maximum display and disk operation durations. Up to 16 HDA xrun lines give detection times since stream start, the preceding poll gap, audio, controls, disk and display times in microseconds, and transport/check state. These are observations at polling boundaries. Gaps also include firmware stalls and idle time. Extra events are counted as omitted. Diagnostics stay in memory until shutdown.

## HP follow-up results (LEV0008.TXT)

The returned offline `l14-sse2` executable matched the build with SHA-256 `f6db8422ef4ca3a432c8376db292639272bab891ce96d65bfc9071ceaf26c117`.

The HP rendered 17,505 music blocks (23.34 seconds at 48 kHz) with **zero HDA xruns and zero DSP deadline misses**. The two earlier boots each logged one xrun. This single clean run does not isolate the cause. The monitor stayed at 0%, the jack stayed closed and shutdown mute verification passed. No tone or analog output was tested on this build.

The longest display update took 443 µs. Three USB operations paused DMA with no reported pause failures. The longest operation took 40 µs. The blocked counter covers requests reaching the volume guard. The UI can skip a refresh before it reaches the guard.

```text
HP21 stop mute_verified=true
HDA stop lpib=1492 status=0x20 monitor_peak=0 xruns=0
USB timing pauses=3 blocked=0 pause_failures=0 max_usb_us=40 max_display_us=443 xrun_events=0 omitted=0
HP21 verified transitions open=0 mute=0
Monitor keys=0 last_user_gain=0 zero_requests=0
Check peak=0 alternate=0 selected=0 ring=32
Monitor checks=0 music_blocks=17505 music_peak=0 mix_peak=4321 gain=0 mean_us=963 max_us=1173 sse2=true
USB power off frames=2207744 xruns=0 misses=Some(0)
```

Host checks passed 33 tests with `host-check` and 37 with `host-check,l14`. KVM playback, save, refresh and tone checks completed with no xruns or DSP misses. In a separate run, suspending the emulator process for about 160 ms produced one timestamped xrun with a 161,292 µs poll gap.
