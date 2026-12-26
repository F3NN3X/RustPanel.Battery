# Changelog

## 0.1.1 (2026-12-26)

- The id is now `f3nn3x.themely.battery`, the Themely plugin namespace, so the plugin can be
  published on themely.dev. `aliases = ["RustPanel.Battery"]` keeps the old
  `plugins.RustPanel.Battery.*` keys working, so existing screens need no change.
- Saved settings are copied to the new id at the first start.
- With an older copy (id `RustPanel.Battery`) installed: close Rust Panel and
  remove that plugin's old folder first. Your settings are kept.
- The release build carries no paths of the machine that built it.

## 0.1.0

- First version: battery levels of wireless devices as a Rust Panel plugin
  (protocol 2), with the drivers of the battery monitor app.
- One container per device, which comes and goes with it. A device that sleeps
  keeps its last level.
- Checks every 60 s, soon after a device is plugged in, after the PC wakes, and
  on **Check now**.
- Settings for the interval, the low level and devices to ignore.
- Fixed on the way over: HID replies were read into a buffer that Rust took to
  be read-only, which gave wrong readings in optimised builds.
