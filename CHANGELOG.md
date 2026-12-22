# Changelog

## 0.1.0 (unreleased)

- First version: battery levels of wireless devices as a Rust Panel plugin
  (protocol 2), with the drivers of the battery monitor app.
- One container per device, which comes and goes with it. A device that sleeps
  keeps its last level.
- Checks every 60 s, soon after a device is plugged in, after the PC wakes, and
  on **Check now**.
- Settings for the interval, the low level and devices to ignore.
- Fixed on the way over: HID replies were read into a buffer that Rust took to
  be read-only, which gave wrong readings in optimised builds.
