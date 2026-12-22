//! The plugin's settings, edited on Rust Panel's Plugins page.

use anyhow::{Result, bail};
use rust_panel_plugin_sdk::{ConfigKind, ConfigProp, ConfigValue};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub poll_seconds: u32,
    pub low_percent: i32,
    pub ignored: Ignored,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            poll_seconds: 60,
            low_percent: 15,
            ignored: Ignored::default(),
        }
    }
}

/// The devices to leave alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ignored {
    /// USB ids: these are never opened.
    pub usb: Vec<(u16, u16)>,
    /// Container ids (`dev-1a2b3c4d`): read, but not reported.
    pub ids: Vec<String>,
}

impl Ignored {
    fn parse(text: &str) -> Result<Ignored> {
        let mut out = Ignored::default();
        for item in text.split([',', ';', ' ']).filter(|t| !t.is_empty()) {
            let hex = |t: &str| {
                (t.len() == 4)
                    .then(|| u16::from_str_radix(t, 16).ok())
                    .flatten()
            };
            if let Some((vid, pid)) = item.split_once(':')
                && let (Some(vid), Some(pid)) = (hex(vid), hex(pid))
            {
                out.usb.push((vid, pid));
            } else if item.starts_with("dev-") {
                out.ids.push(item.to_ascii_lowercase());
            } else {
                bail!(
                    "{item:?} is neither a USB id such as 046D:C547 nor a device id such as dev-1a2b3c4d"
                );
            }
        }
        Ok(out)
    }
}

impl Config {
    pub fn set(&mut self, key: &str, value: &ConfigValue) -> Result<()> {
        match (key, value) {
            ("poll_seconds", ConfigValue::Int(n)) => self.poll_seconds = in_range(*n, 30, 300)?,
            ("low_percent", ConfigValue::Int(n)) => self.low_percent = in_range(*n, 1, 100)?,
            ("ignored_devices", ConfigValue::String(text)) => self.ignored = Ignored::parse(text)?,
            _ => bail!("{key} does not take {value:?}"),
        }
        Ok(())
    }
}

fn in_range<T: TryFrom<i64>>(n: i64, min: i64, max: i64) -> Result<T> {
    match T::try_from(n) {
        Ok(value) if (min..=max).contains(&n) => Ok(value),
        _ => bail!("{n} is not between {min} and {max}"),
    }
}

pub fn props() -> Vec<ConfigProp> {
    let prop = |key: &str, name: &str, description: &str, kind, default| ConfigProp {
        key: key.into(),
        name: name.into(),
        description: description.into(),
        kind,
        default,
        min: None,
        max: None,
        options: vec![],
        value: None,
        section: String::new(),
    };
    let default = Config::default();
    vec![
        ConfigProp {
            min: Some(30.0),
            max: Some(300.0),
            ..prop(
                "poll_seconds",
                "Check every (seconds)",
                "Devices are also checked soon after one is plugged in and after the PC wakes.",
                ConfigKind::Int,
                ConfigValue::Int(default.poll_seconds.into()),
            )
        },
        ConfigProp {
            min: Some(1.0),
            max: Some(100.0),
            ..prop(
                "low_percent",
                "Low battery at (%)",
                "A device at or below this level, and not charging, is reported as low.",
                ConfigKind::Int,
                ConfigValue::Int(default.low_percent.into()),
            )
        },
        prop(
            "ignored_devices",
            "Devices to ignore",
            "Separated by commas. A USB id (046D:C547) is never opened; a device id (dev-1a2b3c4d) is only hidden.",
            ConfigKind::String,
            ConfigValue::String(String::new()),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_declared_defaults_are_the_defaults() {
        let mut config = Config::default();
        for prop in props() {
            config.set(&prop.key, &prop.default).unwrap();
        }
        assert_eq!(config, Config::default());
    }

    #[test]
    fn ignored_devices_are_usb_ids_or_device_ids() {
        let ignored = Ignored::parse("28bd:0947, 046D:C547;dev-1A2B3C4D").unwrap();
        assert_eq!(ignored.usb, [(0x28BD, 0x0947), (0x046D, 0xC547)]);
        assert_eq!(ignored.ids, ["dev-1a2b3c4d"]);
    }

    #[test]
    fn a_refused_value_leaves_the_setting_as_it_was() {
        let mut config = Config::default();
        for (key, value) in [
            ("poll_seconds", ConfigValue::Int(5)),
            ("low_percent", ConfigValue::Int(1 << 40)),
            ("ignored_devices", ConfigValue::String("046D".into())),
            ("nothing", ConfigValue::Bool(true)),
        ] {
            assert!(config.set(key, &value).is_err(), "{key}");
        }
        assert_eq!(config, Config::default());
    }
}
