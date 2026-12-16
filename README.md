<p align="center">
  <img src="assets/librewave.svg" width="128" height="128" alt="">
</p>

<h1 align="center">LibreWave</h1>

<p align="center">Device control and a software mixer for the Elgato Wave:3 on Linux.</p>

<p align="center">
  <img src="assets/screenshot.png" alt="The LibreWave window: the Wave:3 with its hardware controls on the left, input strips with Monitor and Stream faders on the right, and the two output mixes below.">
</p>

LibreWave is a Linux beta for the Elgato Wave:3. Use the desktop app or `librewavectl` to adjust microphone gain, headphone level, mute, Clipguard, Low-cut and Gain Lock.

Route applications to separate inputs and balance two mixes independently. Monitor plays through the Wave:3 headphones. Stream supplies audio to recording and chat applications.

## Install

Follow the [source installation guide](docs/setup.md) for build dependencies, desktop and CLI setup, troubleshooting and removal.

## Documentation

- [Desktop application](docs/ui.md)
- [Linux audio tests](docs/linux-audio.md)
- [Hardware safety](docs/hardware-safety.md)
- [Wave Link behavior parity](docs/behavior-parity.md)
- [Roadmap](docs/roadmap.md)

## Hardware support

The [protocol and LED measurements](docs/protocol-evidence.md) cover Wave:3 API 5.4. Unknown firmware layouts stay read-only. LibreWave does not support firmware updates or device resets.

## Project name and trademarks

LibreWave is an independent project. It is not affiliated with, endorsed by, or supported by Elgato or Corsair. Elgato, Wave, and Wave Link are trademarks of their owners.

LibreWave does not contain Wave Link artwork, branding, application binaries, or other proprietary assets.

## License

LibreWave is available under the [MIT License](LICENSE).
