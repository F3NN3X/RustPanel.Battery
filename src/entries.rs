//! The entries the plugin declares and the values it reports.

use rust_panel_plugin_sdk::{
    ActionDesc, ContainerDesc, Describe, EntryDesc, EntryKind, PROTOCOL_VERSION, Updates,
};

use crate::config;
use crate::tracker::Device;

pub const PLUGIN_ID: &str = "f3nn3x.themely.battery";
/// How often results are looked for. How often devices are checked is a setting.
pub const INTERVAL_MS: u64 = 1000;
pub const CHECK_NOW: &str = "check_now";
const PLUGIN_CONTAINER: &str = "battery";

fn entry(id: &str, name: &str, kind: EntryKind, unit: Option<&str>) -> EntryDesc {
    EntryDesc {
        id: id.into(),
        name: name.into(),
        kind,
        unit: unit.map(str::to_string),
    }
}

fn device(device: &Device) -> ContainerDesc {
    use EntryKind::{Sensor, Text};
    let mut entries = vec![
        entry("name", "Name", Text, None),
        entry("kind", "Kind", Text, None),
        entry("via", "Connected by", Text, None),
        entry("connected", "Connected", Text, None),
        entry("charging", "Charging", Text, None),
        entry("asleep", "Asleep", Text, None),
        entry("low", "Low", Text, None),
        entry("level", "Level in words", Text, None),
        entry("detail", "Detail", Text, None),
    ];
    // A declared number is 0 until it is reported, which would read as an empty battery.
    if device.percent.is_some() {
        entries.push(entry("percent", "Charge", Sensor, Some("%")));
    }
    ContainerDesc {
        id: device.id.clone(),
        name: device.name.clone(),
        entries,
    }
}

pub fn describe(devices: &[Device]) -> Describe {
    let mut containers = vec![ContainerDesc {
        id: PLUGIN_CONTAINER.into(),
        name: "Battery".into(),
        entries: vec![entry("status", "Status", EntryKind::Text, None)],
    }];
    containers.extend(devices.iter().map(device));
    Describe {
        protocol: PROTOCOL_VERSION,
        id: PLUGIN_ID.into(),
        name: "Battery".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        interval_ms: INTERVAL_MS,
        containers,
        config: config::props(),
        actions: vec![ActionDesc {
            id: CHECK_NOW.into(),
            name: "Check now".into(),
        }],
    }
}

/// Whether two sets of devices are described the same.
pub fn same_description(a: &[Device], b: &[Device]) -> bool {
    let shape = |d: &Device| (d.id.clone(), d.name.clone(), d.percent.is_some());
    a.iter().map(shape).eq(b.iter().map(shape))
}

pub fn publish(devices: &[Device], status: &str, out: &mut Updates) {
    let yes_no = |yes: bool| if yes { "yes" } else { "no" };
    out.text(PLUGIN_CONTAINER, "status", status);
    for d in devices {
        out.text(&d.id, "name", d.name.as_str());
        out.text(&d.id, "kind", d.kind);
        out.text(&d.id, "via", d.via.as_str());
        out.text(&d.id, "connected", yes_no(d.connected));
        out.text(&d.id, "charging", yes_no(d.charging));
        out.text(&d.id, "asleep", yes_no(d.asleep));
        out.text(&d.id, "low", yes_no(d.low));
        out.text(&d.id, "level", d.level.as_str());
        out.text(&d.id, "detail", d.detail.as_str());
        if let Some(percent) = d.percent {
            out.sensor(&d.id, "percent", percent.into(), Some("%"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(percent: Option<i32>) -> Device {
        Device {
            id: "dev-00000001".into(),
            name: "Mouse".into(),
            kind: "mouse",
            via: String::new(),
            percent,
            level: String::new(),
            detail: String::new(),
            connected: true,
            charging: false,
            asleep: false,
            low: false,
        }
    }

    #[test]
    fn the_charge_is_declared_once_it_is_known() {
        let declares = |percent| {
            describe(&[mouse(percent)]).containers[1]
                .entries
                .iter()
                .any(|e| e.id == "percent")
        };
        assert!(!declares(None));
        assert!(declares(Some(0)));
        assert!(!same_description(&[mouse(None)], &[mouse(Some(50))]));
        assert!(same_description(&[mouse(Some(51))], &[mouse(Some(50))]));
    }

    #[test]
    fn plugin_toml_matches_the_crate() {
        let manifest = include_str!("../plugin.toml");
        let field = |name: &str| {
            manifest
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(" = "))
                .map(|v| v.trim().trim_matches('"').to_string())
        };
        assert_eq!(field("version").as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(field("id").as_deref(), Some(PLUGIN_ID));
        assert_eq!(field("protocol"), Some(PROTOCOL_VERSION.to_string()));
        assert_eq!(field("elevated").as_deref(), Some("false"));
    }
}
