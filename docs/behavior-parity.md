# Volume and mute behavior

Hardware gain, hardware mute and headphone level belong to the device. Desktop endpoint volume and mute belong to the software mixer. A device notification must not trigger a write back to its origin.

## Linux controls

| ALSA control | Integer range | Hardware range | Step |
| --- | --- | --- | --- |
| `Mic Capture Volume` | 0 to 80 | 0 to 40 dB | 0.5 dB |
| `PCM Playback Volume` | 0 to 120 | −60 to 0 dB | 0.5 dB |

Each group has a switch and a read-only channel map. The desktop must not use these controls for software volume or mute.

On systems that restore ALSA state when a card appears, saved levels can overwrite changes made with the dial. Restarting the daemon on the same connection preserves the current device values.

## Wave Link reference

**Documented** means the vendor specifies the behavior. **Recovered** identifies a software path. **Unknown** means the physical or visible effect still needs a test.

[Gain Lock](https://help.elgato.com/hc/en-us/articles/360050731352-Elgato-Wave-Link-Wave-Gain-Lock) blocks external input-volume changes. The physical dial and Wave Link can still set gain. The recovered setting applies to volume only.

Windows MMDevice notifications update the endpoint model under a feedback guard. Physical input notifications do not change mixer faders or mutes. CoreAudio uses separate listeners for mute and scalar, unified, per-channel and virtual-main volume. Neither path establishes what the driver writes to the device.

| Behavior | macOS | Windows | Linux target |
| --- | --- | --- | --- |
| Third-party input-volume request with Gain Lock off | Documented to allow hardware gain changes | Documented to allow hardware gain changes | Keep hardware gain separate from LibreWave software levels |
| Third-party input-volume request with Gain Lock on | Documented and recovered as blocked | Documented and recovered as blocked | Preserve the option and keep software endpoint volume usable |
| Exact OS slider display after Gain Lock rejects a request | Unknown | Unknown | Slider feedback unverified |
| OS input mute on the physical Wave endpoint | CoreAudio and Wave setting paths recovered; physical and UI results unknown | Input endpoint notification is ignored as a mixer change; physical and UI results unknown | Keep software source mute separate from hardware microphone mute |
| OS output volume or mute on the physical Wave endpoint | CoreAudio and Wave setting paths recovered; physical and UI results unknown | Endpoint model updates without a mixer or device-setting write; physical result unknown | Pending physical parity test |
| OS volume or mute on an ordinary virtual Wave Link mix output | Recovered as software endpoint state; exact mixer coupling unknown | Recovered as software endpoint state, separate from the mix master fader | Keep it a software value |
| Recovered shutdown behavior | Property listeners have a removal path; post-close device behavior unknown | Endpoint observers unregister without resetting endpoint volume or mute; post-close physical behavior unknown | Restore desktop defaults on stop |
| Wave Link output control changes the headphone port | [Documented](https://help.elgato.com/hc/en-us/articles/360057309711-Wave-Link-First-time-setup-with-macOS) | [Documented](https://help.elgato.com/hc/en-us/articles/360044566172-Wave-Link-First-Time-Setup-for-Windows-10) | Required hardware control |

## Verification

Record device fields, OS endpoint values, Wave Link settings and the physical display before and after each action. Change one control at a time. Cover gain, mute, output level and all three dial modes. Repeat with Wave Link closed and after audio service restart, sign-in and reconnect.
