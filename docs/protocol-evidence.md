# Wave:3 protocol

USB `0fd9:0070`, API 5.3 and 5.4. All offsets are zero-based. Multi-byte control values use signed little-endian Q8.8. Boolean fields accept only 0 and 1.

## Messages

| Path | ID | API 5.3 bytes | API 5.4 bytes | Contents |
| --- | ---: | ---: | ---: | --- |
| `/config` | 0 | 16 | 16 | Hardware controls |
| `/status` | 1 | 8 | 8 | Touch duration and touch signal |
| `/version` | 10 | 52 | 54 | Full version record |

The [codec](../crates/librewave-protocol/src/schema.rs) accepts the full lengths above. The [API probe](../crates/librewave-protocol/src/setup.rs) requests only the two version bytes. No message reports the seven level LEDs or audio peaks.

## Configuration

| Offset | Field | Accepted values |
| --- | --- | --- |
| 0–1 | Microphone gain | 0 to 40 dB, write step 0.5 dB |
| 2–3 | Reserved | Preserve both bytes |
| 4 | Microphone mute | Boolean |
| 5 | Clipguard | Boolean |
| 6 | Low-cut | Boolean |
| 7–8 | Headphone level | −60 to 0 dB, step 0.5 dB |
| 9 | Headphone mute | Boolean |
| 10–11 | Direct monitor balance | 0 to 100%, step 5% |
| 12 | Knob target | 1 Microphone, 2 Headphone, 3 Mix |
| 13 | `all_leds_off` | Boolean |
| 14 | `leds_flip` | Boolean |
| 15 | Gain Lock | Boolean, default off |

A gain read accepts any in-range Q8.8 value. For example, raw 4726 represents 18.4609375 dB. Preserve it exactly when changing another field. Gain Lock applies to OS input-volume `SET_CUR` requests. See [volume and mute behavior](behavior-parity.md).

## Level LEDs on API 5.4

Positions run from 1 on the left to 7 on the right. Measurements pair exact configuration readback with visual counts. Both mutes and LED flags are off unless specified. Rising and falling measurements agree at the tested transitions. The tables bound each transition. The exact cutoff inside each interval is unknown.

### Microphone

The [gain fixture](../crates/librewave-ui/tests/fixtures/wave3-api5-4-microphone-led-counts.json) covers both directions from 0 and 40 dB with audio inactive. The rightmost LED is off at 39.5 dB and fully lit at 40 dB.

| New lit count | Lower tested gain and count | Upper tested gain and count |
| --- | --- | --- |
| 1 | 2.5 dB: 0 | 3.0 dB: 1 |
| 2 | 8.5 dB: 1 | 9.0 dB: 2 |
| 3 | 14.5 dB: 2 | 15.0 dB: 3 |
| 4 | 20.5 dB: 3 | 21.0 dB: 4 |
| 5 | 26.5 dB: 4 | 27.0 dB: 5 |
| 6 | 32.5 dB: 5 | 33.0 dB: 6 |
| 7 | 39.5 dB: 6 | 40.0 dB: 7 |

### Headphone

The [headphone fixture](../crates/librewave-ui/tests/fixtures/wave3-api5-4-headphone-led-counts.json) uses 16 dB gain and 0% monitor balance. LEDs fill from the left.

| New lit count | Lower tested level and count | Upper tested level and count |
| --- | --- | --- |
| 1 | -54.5 dB: 0 | -54.0 dB: 1 |
| 2 | -26.0 dB: 1 | -25.5 dB: 2 |
| 3 | -17.0 dB: 2 | -16.5 dB: 3 |
| 4 | -11.0 dB: 3 | -10.5 dB: 4 |
| 5 | -6.5 dB: 4 | -6.0 dB: 5 |
| 6 | -3.5 dB: 5 | -3.0 dB: 6 |
| 7 | -0.5 dB: 6 | 0.0 dB: 7 |

### Mix

The [balance fixture](../crates/librewave-ui/tests/fixtures/wave3-api5-4-blend-led-positions.json) uses 16 dB gain and −4.5 dB headphone level. One LED lights at each measured setting. Intermediate values are unverified.

| Tested monitor balance | Lit level LED |
| --- | --- |
| 0 percent | 7 (rightmost) |
| 5, 10, 15 percent | 6 |
| 20, 25, 30 percent | 5 |
| 35, 40, 45, 50 percent | 4 (center) |
| 55, 60, 65 percent | 3 |
| 70, 75, 80 percent | 2 |
| 85, 90, 95, 100 percent | 1 (leftmost) |

### Mute and LED flags

At 16 dB gain, −4.5 dB headphone level and 0% balance, the [mute fixture](../crates/librewave-ui/tests/fixtures/wave3-api5-4-mute-led-positions.json) shows positions 1, 2 and 3 lit in Microphone mode. The ring is white when live and red when muted.

| Selector | Microphone mute | Headphone mute |
| --- | --- | --- |
| Microphone | Ring red, level LEDs unchanged | Level LEDs unchanged |
| Headphone | Ring red, level LEDs unchanged | All level LEDs off |
| Mix | Ring red, level LEDs unchanged | Level LEDs unchanged |

With `leds_flip` on, the level pattern is mirrored. The selector mode, mode indicators and dial direction for that observation are unknown. With `all_leds_off` on, no visible change was observed. The visual measurements do not establish audio attenuation, mute timing, Clipguard behavior or monitor feed weights.

## Sources and limits

The message layout comes from Wave Link 3.2.2 build 2896, WaveAPI x86-64, `LWT::Wave3::known_apis` at `0xc5bdc0` and `LWT::Wave3Device::open(bool)` at `0xb16120`. Independent implementations corroborate the gain, headphone and monitor field layouts. Indicator paths for newer models do not apply to Wave:3.

| Static input | SHA-256 |
| --- | --- |
| WaveAPI | `0c9541ff37662b4e35538bd7040d0706783cce132d42fca2c531322e85149860` |
| Wave Link | `6435476d1c041831a09bc5501ec0820603c1b9f9b57cbe1025868405605d197c` |

The fixtures identify the physical measurements and their conditions. API 5.3 LED behavior and physical rejection of OS gain requests remain unverified.
