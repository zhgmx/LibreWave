# Physical Wave:3 tests

Use a development installation from [this checkout](setup.md#development-installs). Identify the device model and API version. Review the plan before sending any USB output. Run one test at a time and state whether it can write before opening the device.

For each writable field, record the original value, requested value, expected readback and safe restoration step. Change one field at a time. If the dial set a gain between 0.5 dB steps, agree on a reachable final value before writing.

Stop on disconnect, reset, a schema mismatch or an unexpected readback. Follow the [hardware incident procedure](../SECURITY.md#hardware-safety-reports). Restore the original value only when safe. Remove identifying data from logs and captures.

[Protocol evidence](protocol-evidence.md) distinguishes physical measurements from recovered behavior.
