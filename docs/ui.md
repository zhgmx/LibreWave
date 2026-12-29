# Using the mixer

[Install with `--desktop`](setup.md#install-librewave), then open LibreWave from the application menu. Closing the window leaves audio running. Select **Stop** to release the Wave:3 and restore your desktop audio defaults.

## Balance headphones and recordings

Use **Monitor** for the Wave:3 headphones and **Stream** for the mix you send to recording or chat apps. Link an input’s faders to adjust both levels together. Mutes stay independent and the link expires when you close the window.

- Drag a mixer fader to hear a preview. Release to save. Select the dB value to reset to 0 dB.
- Input meters show the signal before the faders. Output meters show the final mix. A dim meter has no recent reading.
- Dragging **Microphone gain** or **Headphone level** previews the number only. Releasing the slider changes the device. Desktop volume changes only software levels.

After a reboot or reconnect, the first device read can restore saved hardware levels. **Read controls** can also restore Clipguard, Low-cut, LED and Gain Lock settings. If the level dots stay dark, hover over the microphone to check whether the [LED mapping](protocol-evidence.md#level-leds-on-api-54) is known.

## Hear an input sooner

Select the pencil on **System** or another software input and switch on **Low latency**. This shortens the wait for every app on that input in the Wave:3 headphones. The virtual Monitor and Stream mixes keep their original timing. If audio is playing, pause all apps on that input briefly so the queued sound can finish before the change takes effect.

Game starts with low latency on in new and reset mixers. Existing inputs keep their saved timing. Use the same setting for inputs that need to stay in sync. If you hear gaps under heavy load, turn it off to give that input more time to absorb delays.

## Route an application

1. Select **Add input** or choose an existing input.
2. Select the pencil on the input.
3. Choose a playing or installed application. For an unlisted app, use the file picker to select its desktop entry or executable.

If the app is playing, choose its **Active** entry. For an idle app you may see both **App ID** and **Executable**. Choose the identity the app reports when it plays. Each creates a separate rule. An executable rule covers every stream identified by that executable name, even if several apps share it.

Type to filter the list. Press `↓` to highlight a result, then `Enter` to select it. Pressing `Enter` in the search field saves the text as an app ID or executable name. Press `Esc` to close the picker.

The rule applies to the whole application, including all browser tabs. The first sounds may play through the previous input. WirePlumber can block the move.

Select an app under **Assigned here** to forget its rule. Current streams stay where they are. **Remove input** deletes its levels and moves its assigned apps to System.

## Restore one input

Choose **Presets** beside **Inputs**. Select **Restore** to bring back Music, Browser, Voice Chat or Game with matching installed apps. A restored Game input starts with low latency on.

If the input already exists, **Assign apps** scans again without changing its levels or low latency setting. The name must match the preset, ignoring case. Rename duplicate inputs first. Use this after installing a new game or recreating Game with **Add input**.

Both actions use the categories in Linux desktop entries. Apps assigned to other named inputs stay there. Leave **Move matching apps from System** on to recover apps moved there by a deletion. Turn it off to keep every System assignment. If a game reports a different identity from its launcher, use the [Active list](#route-an-application).

To restore all default inputs, levels and assignments, press `Ctrl+,` and choose **Audio > Configuration > Reset**. This leaves hardware settings unchanged.
