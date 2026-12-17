# Linux audio tests

Capture must deliver frames before playback starts. The desktop must expose only the configured software inputs, microphone and mixes. Check both conditions on startup and after recovery.

## Private service manager

The daemon watches PipeWire and WirePlumber through the systemd user bus and process handles. A native check every 30 seconds also catches a server that stops accepting new clients without exiting. If the bus query fails, the daemon can still use `systemctl --user show` within the same deadline.

Install `dbus-daemon` to check service notifications and bus disconnects on a private bus. This test leaves your desktop services running.

```text
cargo test -p librewave-platform-linux --lib services::manager::tests:: -- --ignored --test-threads=1
```

## Private PipeWire session

Install the [build packages](setup.md), PipeWire, WirePlumber, `pw-cli`, `pw-loopback` and `pw-metadata`. The private tests use temporary runtime and configuration directories. They start their own servers and use no hardware.

```text
LIBREWAVE_PIPEWIRE_INTEGRATION=1 cargo test -p librewave-platform-linux --lib audio_host::pipewire_graph::tests::integration::private_ -- --ignored --test-threads=1
```

The stalled-player test pauses a private loopback client on a named input. The mixer must keep processing the microphone and the other inputs. Apps sharing the stalled input can still be interrupted.

Named inputs use [asynchronous PipeWire scheduling](https://docs.pipewire.org/page_scheduling.html). Each asynchronous link adds one graph cycle. At 48 kHz and 256 frames, a synchronous player crosses two such links in about 10.7 ms. Moving a player can briefly interrupt that player while the new route fills. System and microphone timing stay unchanged.

## Desktop session

Run each test separately in your active desktop session.

```text
LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION=1 cargo test -p librewave-platform-linux audio_host::pipewire_graph::tests::integration::desktop_pipewire_keeps_all_filter_buffers_mapped -- --ignored --exact --test-threads=1
LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION=1 cargo test -p librewave-platform-linux audio_host::pipewire_graph::tests::integration::desktop_pipewire_routes_named_streams_without_manual_links -- --ignored --exact --test-threads=1
```

## Check headphone timing

Use [Low latency](ui.md#hear-an-input-sooner) or run `librewavectl mixer show` to find the source ID and current generation. Run `librewavectl mixer low-latency <source> <generation> on` for one software input. Play distinct cues on that input and a second input. Check that only the first cue arrives earlier in the Wave:3 headphones. Both cues should stay together in the virtual mixes. Pause playback, read the new generation and repeat with `off`.

## Software performance checks

Use generated samples to measure processing time without hardware or a running audio session.

```text
cargo run --release -p librewave-engine --example audio_performance
```

The JSON report measures unpaced processing time, including scheduler delays. The resampler delay excludes the FIFO, PCM, USB and acoustic path. Neither measurement gives hardware round-trip latency.

## Not verified

- Recovery after sleep and login.
- Native ALSA partial I/O and the exact PCM status values at a disconnect.
- Latency and long playback runs.

## Acceptance tests

Review the [physical test plan](hardware-safety.md) first. Reconnecting the device can restore saved hardware levels.

- Log in with the Wave:3 already connected.
- Log in with the Wave:3 disconnected, then connect it.
- Disconnect and reconnect during capture and playback.
- Restart PipeWire.
- Restart WirePlumber.
- Stop and restart `librewaved`.
- Change the microphone and output volumes in the desktop sound settings.
- Change the physical Wave:3 knob in each control mode.
- Confirm that only deliberate endpoints appear in the desktop sound settings and `wpctl status`.
- Confirm that saved microphone gain and headphone level survive every recovery case.
- Install a new development build over an older one and confirm that every running path refers to the new build.
- Uninstall and confirm that manifest-owned paths are removed, replaced files are restored, profiles are preserved, and no LibreWave process, unit, rule, or node remains.
