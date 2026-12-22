//! One battery-powered device as seen during a single poll (devices.h / devices.cpp).

use crate::hid::{enum_hid, PollContext, WinHidFactory};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum DeviceKind {
    #[default]
    Other,
    Mouse,
    Headset,
    Keyboard,
    Gamepad,
    Microphone,
    Phone,
}

/// One battery cell of a multi-cell device (earbud left/right, charging case).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatteryCell {
    pub name: String,     // "L", "R", "case", ...
    pub percent: i32,     // 0..100, or -1 when unknown
    pub charging: bool,
}

/// One battery-powered device, as seen during a single poll.
#[derive(Clone, Debug)]
pub struct DeviceStatus {
    pub key: String,          // stable identity across polls (used for the tray icon id)
    pub name: String,        // human readable name
    pub via: String,         // "2.4 GHz receiver", "Bluetooth", "USB cable", ...
    pub kind: DeviceKind,
    pub percent: i32,        // 0..100, or -1 when unknown right now
    pub detail: String,      // extra breakdown for the tooltip, e.g. "L 80%, R 75%, case 40%"
    pub level_text: String,  // set when the device only reports coarse levels ("Low", "Full"...)
    pub charging: bool,
    pub asleep: bool,        // receiver answered but the device is sleeping (keep last value)
    pub connected: bool,     // false: receiver present, device switched off (hidden)
    pub millivolts: i32,     // battery voltage when reported (0 = unknown)
    pub grace_sec: i32,      // keep showing the last value this long if the device stops answering
    // Parity extensions: fields the C++ feature layer (dashboard, history, intelligence, alerts)
    // was written against; see rust/_docs/parity-plan.md.
    pub vid: u16,            // USB vendor id, filled in by PollContext::add (0 = unknown)
    pub pid: u16,            // USB product id, filled in by PollContext::add (0 = unknown)
    pub full: i32,           // charge-limit target percent (100 = charge to full)
    pub note: String,        // one extra tooltip line (e.g. a firmware or pairing hint)
    pub batteries: Vec<BatteryCell>,  // per-cell levels for multi-cell devices; empty = single battery
    pub design_capacity_mwh: i32,     // design capacity when known (0 = unknown)
    pub full_charge_capacity_mwh: i32,// measured full-charge capacity when known (0 = unknown)
    pub has_capacity: bool,  // true when the capacity fields above carry real values
    pub show_last_battery_offline: bool, // keep showing the last level while the device is offline
    pub unsupported: bool,   // no battery info available; listed under "No battery info"
    pub container: String,   // Windows device container id ("{...}"); the idle-disconnect watcher
                             // (controller_idle.h) matches its targets against this
}

impl Default for DeviceStatus {
    fn default() -> Self {
        Self {
            key: String::new(),
            name: String::new(),
            via: String::new(),
            kind: DeviceKind::Other,
            percent: -1,
            detail: String::new(),
            level_text: String::new(),
            charging: false,
            asleep: false,
            connected: true,
            millivolts: 0,
            grace_sec: 0,
            vid: 0,
            pid: 0,
            full: 100,
            note: String::new(),
            batteries: Vec::new(),
            design_capacity_mwh: 0,
            full_charge_capacity_mwh: 0,
            has_capacity: false,
            show_last_battery_offline: false,
            unsupported: false,
            container: String::new(),
        }
    }
}

/// Queries every supported device except the ignored `(vid, pid)` pairs, which no driver ever opens.
/// Blocking (can take seconds). Never overlap two polls: some drivers keep handles between them.
pub fn poll_all_devices(ignored: &[(u16, u16)]) -> Vec<DeviceStatus> {
    let mut colls = enum_hid();
    colls.retain(|c| !ignored.contains(&(c.vid, c.pid)));
    let mut io = WinHidFactory;
    let mut ctx = PollContext::new(&mut io);
    ctx.colls = colls;
    poll::run_all(&mut ctx);
    // HeadsetControl, serial and Bluetooth drivers find devices without the collections above.
    ctx.out.retain(|s| !ignored.contains(&(s.vid, s.pid)));
    ctx.out
}

pub use poll::stopped_drivers;

mod poll {
    //! Runs every driver in order. Vendor drivers go first and claim the devices they handle;
    //! the generic fallbacks then only look at what is left.
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Mutex, PoisonError};

    use crate::hid::PollContext;
    use crate::drivers::*;

    /// Drivers that panicked. They stay off until the plugin starts again, so one bad reply
    /// neither ends the plugin nor hides the other devices.
    static STOPPED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    pub fn stopped_drivers() -> Vec<&'static str> {
        STOPPED.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(super) fn run(ctx: &mut PollContext, name: &'static str, driver: fn(&mut PollContext)) {
        if stopped_drivers().contains(&name) { return; }
        if catch_unwind(AssertUnwindSafe(|| driver(ctx))).is_err() {
            tracing::error!(driver = name, "the driver panicked and is off until the plugin restarts");
            STOPPED.lock().unwrap_or_else(PoisonError::into_inner).push(name);
        }
    }

    pub fn run_all(ctx: &mut PollContext) {
        run(ctx, "glorious", poll_glorious);      // also Hitscan
        run(ctx, "glorious_model_i2", poll_glorious_model_i2); // Glorious Model I/O/D/W O 2 on 093A:821D..826D receivers + 821A cable
        run(ctx, "aula", poll_aula);          // AULA F75 / F87 Pro / F99 / HERO 68 Air keyboards (before Kysona)
        run(ctx, "ichip_keyboard", poll_ichip_keyboard); // I-CHIP wireless keyboards on the 056D:C077 receiver
        run(ctx, "eweadn", poll_eweadn);        // EWEADN S7/S9 mice + Royal Kludge M3 on the 372E vendor id
        run(ctx, "piao", poll_piao);          // IPI PIAO mice on the same 372E vendor id
        run(ctx, "solakaka", poll_solakaka);      // SM809 mice (04F3:026F), before fnatic_eweadn_x23 which shares the pid
        run(ctx, "fnatic_eweadn_x23", poll_fnatic_eweadn_x23); // FNATIC BOLT (2F0E) + EWEADN X23 Pro (04F3:026F)
        run(ctx, "dareu", poll_dareu);         // DAREU EM901X receiver (split feature/input collections)
        run(ctx, "darkrim", poll_darkrim);       // DARKRIM SHADOW headset on its 2.4 GHz receiver (3654:6901)
        run(ctx, "darmoshark", poll_darmoshark);    // Darmoshark M3 over its 2.4 GHz receiver
        run(ctx, "dexp", poll_dexp);          // DEXP GS Flare mouse (32C2:0027)
        run(ctx, "atk_serial", poll_atk_serial);    // ATK N9 Pro / N9 Ultra headsets (virtual COM port)
        run(ctx, "atk_keyboard", poll_atk_keyboard);  // Evision keyboards on 320F:5088 receiver / 320F:5055 cable
        run(ctx, "redragon_evision", poll_redragon_evision); // Redragon Evision keyboards on the 320F:226F receiver
        run(ctx, "atk_mercury", poll_atk_mercury);   // ATK Mercury I / M1 headsets (373B:107C, HID version 0x0005 gate)
        run(ctx, "arbiter", poll_arbiter);       // before pulsar/lamzu, which also scan the 373E vendor id
        run(ctx, "pulsar", poll_pulsar);        // before Kysona, which also scans the 3710 vendor id
        run(ctx, "atk_bitmouse", poll_atk_bitmouse);  // before Kysona, which would probe the NK dongle with the wrong protocol
        run(ctx, "chimera", poll_chimera);       // Chimera V2 (3554:F512), before Kysona which also scans 3554
        run(ctx, "zebronics", poll_zebronics);     // Zebronics mice on the 3554:FC0A feature report 0x06
        run(ctx, "kysona", poll_kysona);        // also Pulsar, ATK / VXE, Hitscan Hyperlight
        run(ctx, "keychron", poll_keychron);      // Keychron mice, Nape Pro trackball (Link-KM receiver)
        run(ctx, "akko", poll_akko);          // Akko keyboards on their dongles
        run(ctx, "cherry", poll_cherry);        // CHERRY MX 3.0S / MX-LP 2.1 (cable preferred) and XTRFY 1K mouse
        run(ctx, "lamzu", poll_lamzu);         // LAMZU mice on vendor ids 373E / 37B0
        run(ctx, "endgame", poll_endgame);       // Endgame Gear 4K mice (OP1w 4k, XM2w 4k) on the 4K dongle
        run(ctx, "endgame_we", poll_endgame_we);    // Endgame Gear WE mice (3367:1960 / 1961)
        run(ctx, "vaxee", poll_vaxee);         // VAXEE 4K receiver / NP-01S V2 cable, read-only battery commands
        run(ctx, "wlmouse", poll_wlmouse);       // WLMouse Beast X family (VID 36A7)
        run(ctx, "finalmouse", poll_finalmouse);    // Finalmouse UltralightX / Starlight X dongles (VID 361D), read-only GETs
        run(ctx, "ninjutso", poll_ninjutso);      // Sora V2 1K receiver (1915:AE1C) and Ten / Ten Air (093A:EB01 / 093A:E020)
        run(ctx, "sprime", poll_sprime);        // Sprime PM1 (1915:AC1C / AD8C receivers, AC11-AC13 cable)
        run(ctx, "rawm", poll_rawm);          // RAWM mice on the 1915:23xx vendor ids (before misc_mice generic)
        run(ctx, "ajazz_aj200p", poll_ajazz_aj200p);  // AJAZZ AJ200P on its ask.h receiver
        run(ctx, "sonix_fefc", poll_sonix_fefc);    // SONiX FEFc dongle keyboards (before poll_sonix)
        run(ctx, "aula_f99max", poll_aula_f99max);   // AULA F99 MAX on 05AC:024F, before poll_sonix which shares the dongle
        run(ctx, "vgn_turbo", poll_vgn_turbo);     // VGN turbo mice on 391D, before poll_rongyuan which scans the K-table
        run(ctx, "vgn", poll_vgn);           // VGN family: ZHOU headset (372E:10BB) + mouse/keyboard protocol families
        run(ctx, "rongyuan", poll_rongyuan);      // Rongyuan receivers (Attack Shark, Ajazz keyboards, ...)
        run(ctx, "sonix", poll_sonix);         // SONiX keyboards on their 2.4 GHz dongle (AJAZZ AK820 MAX, AK980 V2, AULA F108 Pro)
        run(ctx, "semico", poll_semico);        // Semico keyboards / mice (1A2C dongle + X98 / AK820 cable)
        run(ctx, "ajazz_ak992", poll_ajazz_ak992);   // AJAZZ AK992 keyboard
        run(ctx, "aula_mouse", poll_aula_mouse);    // AULA X9 / V9 mice on the 320F:22A0 receiver
        run(ctx, "bloody", poll_bloody);        // Bloody Wireless M-Esport mice (wired PIDs polled before receivers)
        run(ctx, "crociris", poll_crociris);      // CROCIRIS X7 series on the 36F9:AA20 8K receiver
        run(ctx, "xiberia", poll_xiberia);       // XIBERIA K03S Wireless 7.1 headset (36F9:C001, product-string gate)
        run(ctx, "nuphy", poll_nuphy);         // NuPhy WH80 over USB (19F5:A011)
        run(ctx, "nuphy_halo96", poll_nuphy_halo96);  // NuPhy Halo96 V2 custom battery firmware (19F5:3247)
        run(ctx, "nzxt", poll_nzxt);          // NZXT Lift Elite on dongle or cable (1E71), before poll_xinput
        run(ctx, "alienware", poll_alienware);     // Alienware AW920H headset on its 413C:A515 dongle
        run(ctx, "armorx", poll_armorx);        // BigBigWon Armor X Pro via cached BLE level; hides the fake Xbox dongle
        run(ctx, "beitong", poll_beitong);       // BEITONG KP20 / KP40D / KP70 controllers (before poll_xinput)
        run(ctx, "endorfy", poll_endorfy);       // ENDORFY Viro / LIV Plus / Celeris 1800 on their receivers
        run(ctx, "sony_inzone", poll_sony_inzone);   // Sony INZONE H9 II / H5 / Buds
        run(ctx, "fractal", poll_fractal);       // Fractal Design Scape headset (dongle or cable)
        run(ctx, "jabra", poll_jabra);         // Jabra headsets behind a Link 380 / 390 dongle
        run(ctx, "jbl", poll_jbl);           // JBL Quantum 520 / 650 / 850 / 950 wireless headsets
        run(ctx, "rog", poll_rog);           // ASUS ROG keyboards, mice and the Pelta headset
        run(ctx, "zowie", poll_zowie);         // BenQ ZOWIE EC-CW / DW / U2 mice
        run(ctx, "royal_kludge", poll_royal_kludge);  // Royal Kludge MG6 Pro (VID 2E3C, QiWang protocol)
        run(ctx, "raigor", poll_raigor);        // RAIGOR mice (1EA7:32C2)
        run(ctx, "roccat", poll_roccat);        // Roccat mice / keyboards / headsets (1E7D, incl. the XP Air protocol)
        run(ctx, "scyrox", poll_scyrox);        // Scyrox mice (395A:0006)
        run(ctx, "wobkey", poll_wobkey);        // Wobkey Rainy75 V2 (36B0 receiver/cable, passive 0xBB telemetry)
        run(ctx, "via_dongle", poll_via_dongle);    // PMO Hub / VIA keyboards on the 36B0:3002 dongle or USB cable
        // Wireless audio: headsets, earbuds and speakers. Specific before the generic vendor
        // drivers below, which share their vendor ids (1532 Razer, 3837 MCHOSE, 0ECB JBL, ...).
        run(ctx, "akg", poll_akg);                // AKG N9 Hybrid (Airoha RACE over the 2.4 GHz dongle)
        run(ctx, "aula_headset", poll_aula_headset);       // AULA A7Pro headset (vendor-page battery query)
        run(ctx, "audeze", poll_audeze);             // Audeze Maxwell (2.4 GHz dongle or Xbox wireless)
        run(ctx, "barracuda_pro", poll_barracuda_pro);      // Razer Barracuda Pro (PA protocol, before poll_razer)
        run(ctx, "hecate_mojhon", poll_hecate_mojhon);      // HECATE G5 + MOJHON (receiver or cable)
        run(ctx, "hub_5565_headsets", poll_hub_5565_headsets);  // "55 65" protocol headsets (Dark Project HS5 V2 family)
        run(ctx, "maono", poll_maono);              // MAONO PD200W (C4 GET frames, register 0x0042)
        run(ctx, "mchose_headset", poll_mchose_headset);     // MCHOSE V9 Pro 2 headset (before the mouse drivers, VID 3837)
        run(ctx, "plantronics", poll_plantronics);        // Plantronics behind the BT600 adapter (VID 047F)
        run(ctx, "sony_pulse3d", poll_sony_pulse3d);       // Sony PULSE 3D (dongle pushes battery frames)
        run(ctx, "turtlebeach", poll_turtlebeach);        // Turtle Beach Stealth 700 Gen 3 (RACE / CoAP)
        run(ctx, "zenith", poll_zenith);             // VID 260D Zenith (receiver or USB cable)
        run(ctx, "razer_kraken_v3pro", poll_razer_kraken_v3pro); // Razer Kraken V3 Pro (COM serial, before poll_razer)
        run(ctx, "huawei_freebuds", poll_huawei_freebuds);    // Huawei FreeBuds (BT RFCOMM; before the Bluetooth fallback)
        run(ctx, "jbl_speaker", poll_jbl_speaker);        // JBL Flip 7 speaker (BLE, JBL Portable AA protocol)
        run(ctx, "marshall", poll_marshall);           // Marshall EMBERTON II (Fast Pair stream + BLE battery)
        run(ctx, "moto_buds", poll_moto_buds);          // Motorola Moto Buds (BT RFCOMM)
        run(ctx, "nothing_ear", poll_nothing_ear);        // Nothing / CMF earbuds (NT Link RFCOMM)
        run(ctx, "sony_headphones", poll_sony_headphones);    // Sony MDR / WH headsets (MDR protocol over RFCOMM)
        run(ctx, "soundcore", poll_soundcore);          // Anker Soundcore earbuds and headsets (RFCOMM)
        run(ctx, "mchose", poll_mchose);        // MCHOSE mice (L7 / M7 / A7 / K7 families, VID 5253)
        run(ctx, "rapoo", poll_rapoo);         // Rapoo VT gaming mice incl. VT1 Pro Max (passive battery reports)
        run(ctx, "areson", poll_areson);        // Areson 25A7 receivers (Redragon M913 / M915)
        run(ctx, "mchose_g3", poll_mchose_g3);     // MCHOSE G3 V2 wireless mouse (VID 3837)
        run(ctx, "msi", poll_msi);           // MSI VERSA 300 ELITE WIRELESS on its dongle (0DB0:9E22)
        run(ctx, "mchose_a5", poll_mchose_a5);     // MCHOSE A5 / A5 Pro Max first-gen mice (VID 2023)
        run(ctx, "mchose_v9pro", poll_mchose_v9pro);  // MCHOSE V9 first-gen headsets (291D:385D, owns the shared BLK reader)
        run(ctx, "mchose_v9turbo", poll_mchose_v9turbo); // MCHOSE V9 Turbo headsets (3837:6009/600A/600D)
        run(ctx, "mchose_keyboard", poll_mchose_keyboard); // MCHOSE keyboards on 3837:3033 (before the generic mouse drivers)
        run(ctx, "machenike", poll_machenike);     // before Ajazz in poll_misc_mice, which shares the L7's 248A vendor id
        run(ctx, "niceboy", poll_niceboy);       // Niceboy MW400 on the 248A:FA02 receiver (before machenike, same vendor id)
        run(ctx, "pressplay_icarus", poll_pressplay_icarus); // ICARUS V2 NearLink + AJAZZ AJ159NL (before misc_mice, which shares the AJ159 family)
        run(ctx, "ml903_nearlink", poll_ml903_nearlink); // ML903 NearLink mice (369B:0024 / 0114 / 0134)
        run(ctx, "mchose_modern", poll_mchose_modern); // MCHOSE K7 V2 Ultra+ and other new-family mice (VID 3837 receiver)
        run(ctx, "misc_mice", poll_misc_mice);     // Motospeed X6, Delux M900 Pro / M800 Pro, Ajazz AJ179 and AJ159/AJ-series
        run(ctx, "fantech", poll_fantech);       // Fantech Helios Go XD5 (wired 25A7:FA7B, dongle 25A7:FA7C)
        run(ctx, "razer_headsets", poll_razer_headsets); // before the generic Razer driver, which shares the vendor id
        run(ctx, "hyperx", poll_hyperx);
        run(ctx, "logitech_g435", poll_logitech_g435); // before the HID++ driver, which shares the vendor id
        run(ctx, "logitech_centurion", poll_logitech_centurion); // Centurion mice on 046D vendor ids (before poll_logitech)
        run(ctx, "logitech_g321", poll_logitech_g321);   // G321 (046D:0B39), same Centurion family reader
        run(ctx, "logitech_g435_0acb", poll_logitech_g435_0acb); // G435 on the 046D:0ACB receiver (before poll_logitech)
        run(ctx, "logitech_g435_jieli", poll_logitech_g435_jieli); // G435 on the 4C4A:4155 Jieli receiver (before poll_logitech)
        run(ctx, "logitech_g735", poll_logitech_g735); // G735 headset on the 046D:0AD8 receiver (before poll_logitech)
        run(ctx, "astro", poll_astro);         // A50 X / Gen 5 vendor protocol (before generic Logitech)
        run(ctx, "logitech", poll_logitech);
        run(ctx, "razer", poll_razer);
        run(ctx, "steelseries_elite", poll_steelseries_elite); // SteelSeries Elite series on 1038:2244 (before poll_steelseries)
        run(ctx, "steelseries_omni", poll_steelseries_omni);  // Omni headsets on 1038:2290 / 2270 (before poll_steelseries)
        run(ctx, "steelseries", poll_steelseries);
        run(ctx, "corsair", poll_corsair);
        run(ctx, "coolermaster", poll_coolermaster);
        run(ctx, "playstation_link", poll_playstation_link); // DualShock/DualSense over the Link Cable on 054C:0ECC
        run(ctx, "switch_pro", poll_switch_pro);       // Switch Pro Controller on 057E:2009 (before poll_playstation)
        run(ctx, "playstation", poll_playstation);
        run(ctx, "steam_controller", poll_steam_controller);
        run(ctx, "gamesir_ble", poll_gamesir_ble);      // GameSir BLE advertising batteries (before poll_gamesir)
        run(ctx, "gamesir_sapjoy", poll_gamesir_sapjoy);   // GameSir SAPJoy gamepads on 3537:100E / 103E / 1050
        run(ctx, "gamesir", poll_gamesir);       // Nova Lite / Nova 2 / Nova 2 Lite
        run(ctx, "flydigi", poll_flydigi);       // Vader 5 Pro vendor battery channel
        run(ctx, "gamesir_cyclone", poll_gamesir_cyclone); // Cyclone 2 (XInput mode)
        run(ctx, "8bitdo", poll_8bitdo);        // Ultimate 2 Wireless in D-input mode (2DC8:6012)
        run(ctx, "airpods", poll_airpods);       // before the Bluetooth fallback, which has no level for AirPods
        run(ctx, "airpods_aap", poll_airpods_aap);      // AAP 1% levels; upgrades the poll_airpods entries in place or adds what the BLE broadcast missed
        run(ctx, "phonelink", poll_phonelink);
        run(ctx, "galaxy_buds", poll_galaxy_buds);   // before the Bluetooth fallback, which skips devices already listed by name
        run(ctx, "moondrop", poll_moondrop);
        run(ctx, "headsetcontrol", poll_headsetcontrol);
        run(ctx, "bluetooth", poll_bluetooth);     // before the generic HID check: Windows' own level wins for the same device
        run(ctx, "generic_hid", poll_generic_hid);
        run(ctx, "autodetect", poll_autodetect);    // family auto-detection on unknown vendor ids (off until enabled)
        run(ctx, "unsupported", poll_unsupported);   // last-resort entry for wireless mice / keyboards nothing claimed
        run(ctx, "xinput", poll_xinput);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::mock::MockFactory;

    #[test]
    fn a_driver_that_panics_is_switched_off_and_the_next_one_runs() {
        let mut io = MockFactory::new();
        let mut ctx = PollContext::new(&mut io);
        poll::run(&mut ctx, "test-bad", |_| panic!("bad reply"));
        poll::run(&mut ctx, "test-bad", |c| c.add(DeviceStatus::default(), 1, 1));
        poll::run(&mut ctx, "test-good", |c| c.add(DeviceStatus::default(), 2, 2));
        assert_eq!(ctx.out.len(), 1);
        assert!(stopped_drivers().contains(&"test-bad"));
    }
}
