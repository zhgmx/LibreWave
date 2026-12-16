# Contributing to LibreWave

[Setup](docs/setup.md) lists the build packages. The [CI workflow](.github/workflows/ci.yml) has the exact checks. For changes that affect a live microphone, identify the controls, audio nodes and files involved. Review the [hardware test plan](docs/hardware-safety.md) before any write. Run [audio integration tests](docs/linux-audio.md) separately.

## Tests

Do not add tautological tests. Exercise the production path and check an independently specified result. Prefer a complete user flow. Add a focused test only for a distinct failure it can catch. Use doubles at external boundaries, never for the behavior under test.

## Git style

Follow [Helium’s Git style](https://github.com/imputnet/helium/blob/main/CONTRIBUTING.md#git-style). Name the affected area and the specific change, for example `audio/alsa: wait for capture before opening playback`. Keep the title within 65 characters to leave room for a pull request number. Explain why in the body when the title needs context.

Split large changes into focused commits. Before review, rebase on main and fold corrections into the commits they fix. Use `git commit --amend` for the tip or `git commit --fixup=<hash>` and an interactive autosquash rebase for older commits. Get approval before rewriting published history or pushing.

## Reporting a problem

Include the revision, distribution, PipeWire and WirePlumber versions, device model, firmware version and steps to reproduce. Remove identifiers from logs. Report [security issues](SECURITY.md) privately.
