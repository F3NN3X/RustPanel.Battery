# RustPanel.Battery

A native [Rust Panel](../rust-panel) plugin that reports the battery levels of
wireless mice, keyboards, headsets, controllers, speakers and phones. It has
133 driver modules, plus fallbacks for any device Windows itself knows a
battery level for.

It is a separate exe that Rust Panel starts, unelevated, and talks to over
stdin and stdout. It installs no driver and needs no vendor software. A driver
that crashes is switched off; the others go on.

This is a GitHub source release for Rust Panel only. It is not published to
crates.io, so build it locally with the steps below.

## Quick start

1. Build it: `scripts\dev-root.ps1`.
2. Add `<this folder>\target\plugin-root` to `[native_plugins] roots` in
   `%LOCALAPPDATA%\RustPanel\config.toml`, with `dev_mode = true`, and restart
   Rust Panel. Or run `scripts\install.ps1` from an elevated PowerShell to
   install to Program Files instead.
3. In Settings, Plugins, choose **Trust this version** on **Battery**. Every
   new build has to be trusted again.

Run one program that reads batteries at a time: close the battery monitor app
and switch off Peripherals in Sidegrid 1.x. Some headsets (ATK serial models,
Razer Kraken V3 Pro) can only be opened by one program.

## Id and old keys

The plugin's id is `f3nn3x.themely.battery`. It was `RustPanel.Battery`, which `plugin.toml`
lists in `aliases`: Rust Panel publishes the same entries under
`plugins.RustPanel.Battery.*` too, so screens made before keep working. Saved settings
are copied to the new id at the first start. The folder and the exe keep their
names.

If you have an older copy with the id `RustPanel.Battery`, close Rust Panel and
remove its `RustPanel.Battery` folder (in `%LOCALAPPDATA%\RustPanel\plugins` or
`C:\Program Files\RustPanel\plugins`) before you install this one. Rust Panel does
not put the new id over the old folder, and two copies would both run. Your
settings are in a file beside the folder and are kept.

## Data API keys

`plugins.f3nn3x.themely.battery.<container>.<entry>`

| Container | Entry | Kind | Value |
| --- | --- | --- | --- |
| `battery` | `status` | text | `Checking devices`, `Running`, `No devices with a battery found`, or which drivers stopped |
| `dev-<8 hex>`, one per device | `name` | text | The device's name |
| | `kind` | text | `mouse`, `keyboard`, `headset`, `controller`, `microphone`, `phone` or `other` |
| | `via` | text | Such as `2.4 GHz receiver`, `Bluetooth`, `USB cable` |
| | `percent` | sensor, % | The charge, 0 to 100. **Not there until the device has reported one**, so a missing key means unknown, never empty |
| | `level` | text | The level in words, for a device that gives no number; else empty |
| | `detail` | text | More about the level, such as both earbuds and the case; else empty |
| | `connected` | text | `yes` or `no` (the receiver answers, the device is off) |
| | `charging` | text | `yes` or `no` |
| | `asleep` | text | `yes` or `no`. A sleeping device keeps its last level |
| | `low` | text | `yes` at or below the low level while not charging, else `no` |

Containers come and go with the devices. The id is a hash of the driver's name
for the device, so it stays the same between starts. Astro, Flydigi and NuPhy
Halo96 devices are named by their USB path, so their id can change with the
port.

A device that stops answering is shown as asleep for as long as its driver
says (30 minutes for many receivers), and then goes.

## Settings

| Key | Default | What |
| --- | --- | --- |
| `poll_seconds` | 60 | How often devices are checked, 30 to 300 s. They are also checked soon after one is plugged in and after the PC wakes |
| `low_percent` | 15 | The level for `low` |
| `ignored_devices` | empty | Separated by commas. A USB id (`046D:C547`) is never opened. A device id (`dev-1a2b3c4d`) is read but not reported |

**Check now** checks at once. If `headsetcontrol.exe`
([HeadsetControl](https://github.com/Sapd/HeadsetControl)) is beside the plugin
or on `PATH`, it is run for headsets no driver here knows.

## Documentation

[docs/development.md](docs/development.md): layout, tests, updating the drivers.

## Credits and licence

The drivers come from the battery monitor app this plugin was made from. They
use protocols reverse-engineered from vendor software, USB captures and
open-source work, and several were ported directly. Each driver's module
comment (`src/drivers/`) names its sources. The major ones:

- [HaloBattery](https://github.com/HeyOkay/HaloBattery) (MIT): Audeze, Turtle
  Beach, SteelSeries Elite, Razer Barracuda, Endgame WE, NZXT, Plantronics, ATK
  mice and keyboards, AJAZZ AK992, Aula mice, Flydigi, MCHOSE A5, Razer
  BlackShark, Skullcandy, Via dongles
- [HeadsetControl](https://github.com/Sapd/HeadsetControl) (GPL-3.0): Corsair,
  Logitech G headsets, Sony INZONE and PULSE 3D, SteelSeries and HyperX headsets
- [OpenMouse mouse-protocol](https://github.com/OpenMouse-Project/mouse-protocol)
  (AGPL-3.0): Finalmouse, MCHOSE A5, Roccat, shared HID request helpers
- [Solaar](https://github.com/pwr-Solaar/Solaar): Logitech HID++ 2.0
- [OpenRazer](https://github.com/openrazer/openrazer): Razer protocol
- [rivalcfg](https://github.com/flozz/rivalcfg): SteelSeries mice
- [B1Chat/BatteryWatch](https://github.com/B1Chat/BatteryWatch) (MIT): CHERRY and
  AKKO receivers, ASUS ROG and Pelta headsets
- Linux kernel `hid-playstation.c` and SDL: controller reports (Sony, Flydigi)
- Vendor web drivers and configurators where no open-source port existed: MCHOSE
  M HUB, Royal Kludge, Sprime, LAMZU Aurora, VGN V HUB, Finalmouse xpanel, ATK
  HUB, Alienware Command Center, Niceboy MW400

No single licence is claimed for the whole plugin. The upstream drivers keep
their own licences, credited above and in each driver module, and this source
release distributes them with the plugin. `publish = false` in `Cargo.toml` is
only because the Rust Panel SDK is a sibling path dependency, not because the
plugin is waiting on a licence.
