//! `RustPanel.Battery.exe`: started by Rust Panel with `--rust-panel-plugin`.
//! `--dump [seconds]` runs the same logic standalone and prints the devices,
//! for checking a driver and for finding the ids to ignore.

use std::time::Duration;

use rust_panel_plugin_sdk::{ConfigValue, Describe, Plugin, Result, Updates, run};
use rustpanel_battery::app::App;
use rustpanel_battery::entries;

struct Battery(App);

impl Plugin for Battery {
    fn describe(&self) -> Describe {
        entries::describe(self.0.devices())
    }

    fn update(&mut self, out: &mut Updates) {
        if let Err(e) = self.0.tick() {
            // The SDK reports a panic as the reason, and Rust Panel starts the plugin again.
            panic!("{e:#}");
        }
        entries::publish(self.0.devices(), &self.0.status(), out);
    }

    fn set_config(&mut self, key: &str, value: ConfigValue) -> Result<()> {
        self.0.set_config(key, &value)
    }

    fn action(&mut self, name: &str) -> Result<()> {
        if name == entries::CHECK_NOW {
            self.0.check_now();
        }
        Ok(())
    }

    fn describe_dirty(&mut self) -> bool {
        self.0.take_dirty()
    }
}

fn dump(seconds: u64) -> Result<()> {
    let mut app = App::default();
    for _ in 0..=seconds {
        app.tick()?;
        std::thread::sleep(Duration::from_secs(1));
    }
    println!("status = {}", app.status());
    for d in app.devices() {
        println!("{d:?}");
    }
    Ok(())
}

/// The plugin's id changed from `RustPanel.Battery` to `f3nn3x.themely.battery` for Themely publishing.
/// The SDK names the saved config after the id, so copy the old one once instead of losing the
/// user's settings.
fn migrate_old_config() {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = std::path::PathBuf::from(local)
        .join("RustPanel")
        .join("plugins");
    let old = dir.join("RustPanel.Battery.toml");
    let new = dir.join("f3nn3x.themely.battery.toml");
    let partial = dir.join("f3nn3x.themely.battery.toml.tmp");
    if !new.exists()
        && old.exists()
        && let Err(error) =
            std::fs::copy(&old, &partial).and_then(|_| std::fs::rename(&partial, &new))
    {
        tracing::warn!(%error, "cannot carry the settings to the new plugin id");
    }
}

fn main() -> Result<()> {
    migrate_old_config();
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--dump") {
        return dump(args.next().and_then(|n| n.parse().ok()).unwrap_or(5));
    }
    run(Battery(App::default()))
}
