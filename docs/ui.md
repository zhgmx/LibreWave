# Using the mixer

[Install with `--desktop`](setup.md#install-librewave), then open LibreWave from the application menu. Closing the window leaves audio running. Select **Stop** to release the Wave:3 and restore your desktop audio defaults.

## Balance headphones and recordings

Use **Monitor** for the Wave:3 headphones and **Stream** for the mix you send to recording or chat apps. Link an input’s faders to adjust both levels together. Mutes stay independent and the link expires when you close the window.

- Drag a mixer fader to hear a preview. Release to save. Select the dB value to reset to 0 dB.
- Input meters show the signal before the faders. Output meters show the final mix. A dim meter has no recent reading.
- Dragging **Microphone gain** or **Headphone level** previews the number only. Releasing the slider changes the device. Desktop volume changes only software levels.

After a reboot or reconnect, the first device read can restore saved hardware levels. **Read controls** can also restore Clipguard, Low-cut, LED and Gain Lock settings. If the level dots stay dark, hover over the microphone to check whether the [LED mapping](protocol-evidence.md#level-leds-on-api-54) is known.

## Route an application

1. Select **Add input** or choose an existing input.
2. Select the pencil on the input.
3. Choose a playing or installed application. For an unlisted app, use the file picker to select its desktop entry or executable.

Type to filter the list. Press `↓` to highlight a result, then `Enter` to select it. Pressing `Enter` in the search field saves the text as an app ID or executable name. Press `Esc` to close the picker.

The rule applies to the whole application, including all browser tabs. The first sounds may play through the previous input. WirePlumber can block the move.

Select an app under **Assigned here** to forget its rule. Current streams stay where they are. **Remove input** deletes its levels and moves its assigned apps to System.

To restore all default inputs, levels and assignments, press `Ctrl+,` and choose **Audio > Configuration > Reset**. This leaves hardware settings unchanged.
