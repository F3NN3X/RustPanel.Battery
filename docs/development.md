# Development

## Layout

| File | What |
| --- | --- |
| `src/main.rs` | Entry point, the `Plugin` impl, `--dump` |
| `src/app.rs` | State: settings, the poll thread, the devices now |
| `src/poller.rs` | The poll thread: when to check, and the wait between checks |
| `src/watcher.rs` | Windows' callbacks for devices that come and go, and for wake-up |
| `src/tracker.rs` | What is kept between checks: last levels, sleeping devices |
| `src/entries.rs` | The entries and values |
| `src/config.rs` | The settings |
| `src/devices.rs` | The poll chain: every driver, in order. **The order matters**, since later drivers share USB ids with earlier ones |
| `src/drivers/`, `src/hid.rs`, `src/win.rs`, `src/refresh_policy.rs` | Copied from the battery monitor app |

How it fits together:

- `update()` runs once a second on the SDK's thread and only picks up results.
  Checks run on their own thread, because one can take seconds, and the first
  with HeadsetControl up to 30 s. Rust Panel restarts a plugin that is silent
  for 10 s.
- The thread starts with the first `update()`, not at launch. By then the saved
  settings are in, so an ignored device is never opened.
- A driver that panics is switched off until the plugin restarts
  (`devices::poll::run`). If the thread itself ends, or a check runs for three
  minutes, the plugin exits with the reason and Rust Panel starts it again.
- `percent` is declared only once it is known, because Rust Panel shows a
  declared number as 0 until it is reported.
- On shutdown a running check gets 2.5 s to finish, so that no device is left
  halfway through an exchange.

## Building and testing

`rust-panel` must be checked out beside this repo: the SDK is a path dependency.

```sh
env -u RUSTC_WRAPPER cargo test -q
env -u RUSTC_WRAPPER cargo clippy -q --all-targets -- -D warnings
cargo fmt --check
```

The drivers' tests run against a scripted HID transport and need no hardware.
To see your own devices, and the ids to ignore:

```sh
target/release/rustpanel-battery.exe --dump 5
```

Check with the **release** build. Undefined behaviour in the copied code can be
invisible in a debug build (see below).

## Updating the drivers

The copied files keep the app's formatting (`#[rustfmt::skip]` in `lib.rs`), so
they can be compared and copied over as they are:

```sh
diff -r src/drivers ../batterymon/rust/src/drivers
```

Take over new files in `drivers/`, and add new `poll_*` calls to
`devices::poll::run_all` at the same place in the order, as
`run(ctx, "name", poll_name);`.

`hid.rs` differs from the app's on purpose. The app reads into a buffer that
Rust takes to be read-only (`tmp.as_ptr() as *mut _`), which is undefined
behaviour. At `opt-level = 3` every reply came out shifted by a byte: a mouse
was missing and a headset that was off showed 100 %. Here the buffers are
mutable. Don't copy `hid.rs` over without that fix.

Not used here, because the app never switches them on either: family
auto-detection (`drivers/autodetect.rs`) and GameSir's Bluetooth query.

## Releasing

1. Bump `version` in `Cargo.toml` and `plugin.toml` (a test keeps them equal).
2. Add a section to `CHANGELOG.md`.
3. Build with `scripts\install.ps1` and trust the new version in Rust Panel.

This is a GitHub release, not a crates.io release. Keep `publish = false` in
`Cargo.toml` because the SDK is a sibling path dependency. Driver sources keep
their own licences, credited in the README and in each driver module; no
single whole-plugin licence is claimed.
