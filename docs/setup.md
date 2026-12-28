# Install, run, and remove LibreWave

Install from a source checkout in your local desktop session. Run setup as your own user.

## Requirements

- Linux with PipeWire and WirePlumber running in your desktop session.
- systemd user services, systemd-udev, and systemd-logind.
- An active local desktop session. An SSH connection alone does not get device access.
- `pkexec` with a polkit authentication agent, and the `getfacl` and `setfacl` commands. Setup uses these only for the device access rule.
- One Elgato Wave:3 connected over USB.
- The Rust toolchain from `rust-toolchain.toml`.

## Install the build packages

On Fedora:

```text
sudo dnf install \
  acl \
  alsa-lib-devel \
  clang \
  fontconfig \
  fontconfig-devel \
  libusb1-devel \
  libX11-devel \
  libxcb-devel \
  libxkbcommon-devel \
  libxkbcommon-x11-devel \
  pipewire-devel \
  pkgconf-pkg-config \
  wayland-devel
```

On Ubuntu 24.04:

```text
sudo apt-get update
sudo apt-get install --no-install-recommends \
  acl \
  clang \
  fontconfig \
  libasound2-dev \
  libfontconfig1-dev \
  libpipewire-0.3-dev \
  libusb-1.0-0-dev \
  libx11-dev \
  libxcb1-dev \
  libxcb-render0-dev \
  libxcb-shape0-dev \
  libxcb-xfixes0-dev \
  libxkbcommon-dev \
  libxkbcommon-x11-dev \
  libwayland-dev \
  pkg-config
```

## Install LibreWave

Run these steps from the root of the checkout.

1. Build the CLI, the daemon, and the desktop application:

   ```text
   cargo build --release -p librewavectl -p librewaved -p librewave
   ```

2. Install them:

   ```text
   target/release/librewavectl setup --desktop --autostart --source-root . --profile release
   ```

3. Read the plan that setup prints, then confirm it. Setup asks for your password once to install the device access rule.

4. Open LibreWave from your application menu, or run `librewave`.

Add `--plan` to the setup command to preview the changes without installing. Make sure `~/.local/bin` is on your `PATH`.

Omit `--autostart` to skip login startup. To change this later, rerun setup with `--autostart` or `--no-autostart`. For a CLI-only installation, omit `--desktop` and skip the last step.

## Device access

Setup installs `/etc/udev/rules.d/70-librewave-wave3.rules` to grant the active local user access to the Wave:3. The rule remains in effect when LibreWave closes.

If you already manage USB permissions, add `--device-access existing` to skip the rule and password prompt. Keep the same mode for upgrades. Uninstall before switching modes.

## Start and stop audio

Open LibreWave or run `librewavectl start`. This restarts WirePlumber, hides the raw Wave:3 card and sets the default output to `librewave.system` and input to `librewave.microphone`.

After a reboot or reconnect, the first device read can restore saved hardware levels.

If you reopen LibreWave or log back in while the Wave:3 is unplugged, an existing mixer session waits for it to reconnect. Audio stays inactive until the daemon verifies the microphone. Starting a new session still requires one connected Wave:3.

Run `librewavectl stop` to release the device and restore your previous defaults. Defaults you changed yourself stay in place.

## Troubleshooting

Run `librewavectl doctor` to check the installation. Use `librewaved --check-config` to validate profiles without opening the device.

If another WirePlumber fragment creates competing Wave endpoints, start reports it. Name that file with `--suspend-config` and an absolute path:

```text
librewavectl start --suspend-config /absolute/path/to/wireplumber.conf.d/51-elgato.conf
```

LibreWave backs up that file, suspends it while audio runs, and restores it on stop. In the application, choose the file in **Settings > Audio > WirePlumber conflict**.

If restoration fails, keep the journal and backups and retry `librewavectl stop` before setup or removal. If setup or uninstall was interrupted, rerun that command. For an incompatible manifest, uninstall with the CLI that created it.

## Uninstall

1. Run `librewavectl stop` if audio is running.
2. Run `librewavectl uninstall` and confirm the plan. Add `--purge` if you also want to delete your profiles in `~/.config/librewave/profiles/`.

Uninstall restores replaced files from backups. If it reports that a USB node still grants access after the rule was removed, reconnect the Wave:3 and rerun uninstall.

## Older profiles

For an old schema-2 mixer profile, stop audio and the daemon, then run `librewavectl convert-profile`. It backs up the original file in the LibreWave state directory. `librewavectl convert-profile --rollback` restores that backup when the profile has not been edited since.

## Development installs

```text
cargo xtask dev-install
cargo xtask dev-status
cargo xtask dev-uninstall
```

These commands build and manage a debug CLI and daemon. Use the [release steps](#install-librewave) for a desktop install.

To run the desktop app from source, use `cargo run -p librewave`. Without an installation, run `cargo run -p librewaved` in another terminal. `LIBREWAVE_SOCKET` selects a development socket for device and mixer commands. Start and stop always use the normal session socket.
