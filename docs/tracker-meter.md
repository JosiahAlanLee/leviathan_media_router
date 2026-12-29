# Tracker meter verification

The stereo meter samples the rack's post-limiter peaks every 64 frames. The two CLIP flags come from pre-limiter overs. The monitor and the WAV recording use the existing signal paths. Level changes use the rack's channel slew. The hot path performs no allocation or logarithms.

## Kick check

Run `cargo test --locked --offline --release --lib headroom::kick_headroom -- --ignored --nocapture` to compare five seconds of the factory pattern at 48 kHz.

| Mix | Kick level | Left peak (PCM) | Right peak (PCM) |
| --- | ---: | ---: | ---: |
| Solo | 78% | 8107 | 8107 |
| Full | 78% | 10138 | 9677 |
| Full | 55% | 8438 | 7817 |
| Solo | 125% | 12992 | 12992 |
| Full | 125% | 14102 | 13478 |

None of the renders hit full scale or raised the pre-limiter flags. Mean offsets stayed below one PCM count. The kick uses a driven fast_tanh waveform before its fader. This can sound buzzy even when the mix has headroom. The restored P14s project and headphone path were unavailable for measurement.

## QEMU

With the l14-sse2 build prerequisites, QEMU, OVMF, mtools and ffmpeg installed, run from the repository root.

```sh
bash scripts/build_uefi.sh l14-sse2
bash scripts/test_tracker_meter.sh
STRESS=1 bash scripts/test_tracker_meter.sh
```

The test uses temporary copies of the disk and firmware variables. It sends two decreases and one increase, loops the pattern, switches to the piano roll, stops, saves and shuts down. It checks the serialized gain and CRC, stereo monitor samples, meter pixels in both views and verified shutdown. The stress case starts all eight lanes on the same kick at 125%.

With QEMU 6.2 in TCG instruction-counting mode both cases reported zero XRUNs and zero late blocks. The normal case saved 73% and peaked at 9741 in the mix. The overload case saved 120% and peaked at 32253 with both CLIP indicators held. At 4% monitor gain the captured stereo peaks were 389/370 and 1290/1290 respectively. A separate wall-clock TCG trial triggered the existing safety cutout after an underrun. Virtual-clock results verify behavior only. Physical timing and Secure Boot were not tested in this pass.
