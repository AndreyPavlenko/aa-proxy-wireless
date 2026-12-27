//! Car->phone message patching.
//! SPDX-License-Identifier: GPL-2.0-only
//! Logic ported from aa-proxy-rs (src/mitm.rs) by Mariusz Białończyk and contributors.

use crate::protos::ControlMessageType::MESSAGE_SERVICE_DISCOVERY_RESPONSE;
use crate::protos::SensorMessageId::SENSOR_MESSAGE_BATCH;
use crate::protos::SensorType::*;
use crate::protos::*;
use log::{info, warn};
use protobuf::Message;

pub const FLAG_NO_TAP_RESTRICTION: i32 = 1;
pub const FLAG_VIDEO_IN_MOTION: i32 = 2;
pub const FLAG_DEVELOPER_MODE: i32 = 4;
/// When the car vanishes mid-session, press its Navigation key for the phone before ending the session: Android Auto leaves
/// a full-screen app (e.g. Fermata's companion display) for the map, so its next session does not crash on that display.
pub const FLAG_LEAVE_TO_MAP: i32 = 8;
/// While the car shows its own screen (reverse camera), keep it from the phone: Android Auto then keeps its displays on and
/// a full-screen app (Fermata) plays on, as behind another Android Auto app ([`crate::overlay`]).
pub const FLAG_KEEP_SCREEN: i32 = 16;
/// Declare a navigation status (instrument cluster) channel to the phone on the car's behalf, for turn-by-turn data (`nav`).
pub const FLAG_NAV_HUD: i32 = 32;
/// Convert car touchpad input into a GPU-composited mouse pointer + virtual touchscreen events (`mouse`).
pub const FLAG_TOUCHPAD_MOUSE: i32 = 64;

const DHU_MAKE: &str = "Google";
const DHU_MODEL: &str = "Desktop Head Unit";
const RAW_GPS_ONLY: u32 = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Opts {
    pub dpi: u16,
    pub no_tap_restriction: bool,
    pub video_in_motion: bool,
    pub developer_mode: bool,
    /// Keep the screen from the phone while the car shows its own ([`FLAG_KEEP_SCREEN`]).
    pub keep_screen: bool,
    /// Declare the Navigation key, to press it when the car vanishes ([`FLAG_LEAVE_TO_MAP`]).
    pub leave_to_map: bool,
    /// Declare a navigation status channel to the phone ([`FLAG_NAV_HUD`]).
    pub nav_hud: bool,
    /// Convert touchpad input into a mouse pointer + virtual touchscreen ([`FLAG_TOUCHPAD_MOUSE`]).
    pub touchpad_mouse: bool,
}

impl Opts {
    /// dpi <= 0 or > u16::MAX: no DPI override.
    pub fn from_flags(dpi: i32, flags: i32) -> Self {
        Self {
            dpi: u16::try_from(dpi).unwrap_or(0),
            no_tap_restriction: flags & FLAG_NO_TAP_RESTRICTION != 0,
            video_in_motion: flags & FLAG_VIDEO_IN_MOTION != 0,
            developer_mode: flags & FLAG_DEVELOPER_MODE != 0,
            keep_screen: flags & FLAG_KEEP_SCREEN != 0,
            leave_to_map: flags & FLAG_LEAVE_TO_MAP != 0,
            nav_hud: flags & FLAG_NAV_HUD != 0,
            touchpad_mouse: flags & FLAG_TOUCHPAD_MOUSE != 0,
        }
    }
}

pub struct Patcher {
    opts: Opts,
    sensor: Option<u8>,
    /// The input channel of the car's main display, to press the Navigation key on ([`FLAG_LEAVE_TO_MAP`]).
    input: Option<u8>,
    /// The proxy added the Navigation key to that channel (the car did not declare it).
    nav_key_added: bool,
    /// The navigation status channel declared to the phone ([`FLAG_NAV_HUD`]).
    hud: Option<u8>,
    /// Input/touchpad geometry extracted when [`FLAG_TOUCHPAD_MOUSE`] is enabled.
    mouse: Option<crate::mouse::MouseConfig>,
}

impl Patcher {
    pub fn new(opts: Opts) -> Self {
        Self {
            opts,
            sensor: None,
            input: None,
            nav_key_added: false,
            hud: None,
            mouse: None,
        }
    }

    /// Touchpad mouse config once the car's ServiceDiscoveryResponse has passed.
    pub fn mouse(&self) -> Option<crate::mouse::MouseConfig> {
        self.mouse
    }

    /// The navigation status channel declared to the phone, once the car's ServiceDiscoveryResponse has passed.
    pub fn hud(&self) -> Option<u8> {
        self.hud
    }

    /// The input channel to press the Navigation key on when the car vanishes; None unless declared.
    pub fn input(&self) -> Option<u8> {
        self.input
    }

    /// The input channel the proxy added the Navigation key to: the phone's key binding request on it must not ask the car
    /// for that key.
    pub fn added_nav_key(&self) -> Option<u8> {
        self.input.filter(|_| self.nav_key_added)
    }

    /// True if car->phone messages on `channel` may be patched, so the relay must deliver them reassembled.
    pub fn wants(&self, channel: u8) -> bool {
        let o = self.opts;
        match channel {
            0 => {
                o.dpi > 0
                    || o.no_tap_restriction
                    || o.video_in_motion
                    || o.developer_mode
                    || o.leave_to_map
                    || o.nav_hud
                    || o.touchpad_mouse
            }
            ch => self.sensor == Some(ch),
        }
    }

    /// `msg`: one complete decrypted car->phone message `[msg_id u16 BE][protobuf]`. Patches in place; Ok(true) if modified.
    pub fn car_to_phone(&mut self, channel: u8, msg: &mut Vec<u8>) -> crate::Result<bool> {
        let Some(&id) = msg.first_chunk::<2>() else {
            return Ok(false);
        };
        if !self.wants(channel) {
            return Ok(false);
        }
        let id = u16::from_be_bytes(id);
        match channel {
            0 if id == MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16 => {
                let (opts, sensor, hud, mouse, input, added_key) = (
                    self.opts,
                    &mut self.sensor,
                    &mut self.hud,
                    &mut self.mouse,
                    &mut self.input,
                    &mut self.nav_key_added,
                );
                apply(msg, |sdr: &mut ServiceDiscoveryResponse| {
                    let mut changed = patch_sdr(opts, sensor, sdr);
                    if opts.leave_to_map {
                        let (ch, added) = declare_nav_key(sdr);
                        *input = ch;
                        *added_key = added;
                        changed |= added;
                    }
                    if opts.nav_hud {
                        *hud = crate::nav::declare(sdr);
                        changed |= hud.is_some();
                    }
                    if opts.touchpad_mouse {
                        let (cfg, added) = crate::mouse::patch_sdr(sdr);
                        *mouse = cfg;
                        changed |= added;
                    }
                    changed
                })
            }
            ch if ch != 0 && id == SENSOR_MESSAGE_BATCH as u16 => apply(msg, patch_batch),
            _ => Ok(false),
        }
    }
}

/// Parses `msg` body as `M`, re-serializes only if `patch` changed it. Parse failure forwards unchanged.
fn apply<M: Message>(msg: &mut Vec<u8>, patch: impl FnOnce(&mut M) -> bool) -> crate::Result<bool> {
    let mut m = match M::parse_from_bytes(&msg[2..]) {
        Ok(m) => m,
        Err(e) => {
            warn!("patch: {} parse failed, forwarding unchanged: {e}", M::NAME);
            return Ok(false);
        }
    };
    if !patch(&mut m) {
        return Ok(false);
    }
    msg.truncate(2);
    m.write_to_vec(msg)?;
    Ok(true)
}

/// Sets `f` to `v`; true if the value changed.
fn put<T: PartialEq>(f: &mut Option<T>, v: T) -> bool {
    let changed = f.as_ref() != Some(&v);
    *f = Some(v);
    changed
}

/// Logs the services the car declares, if `msg` (`[msg_id u16 BE][protobuf]`, ch0) is its ServiceDiscoveryResponse.
/// Only service kinds: no make/model/vehicle id.
pub fn log_services(msg: &[u8]) {
    let Some(&id) = msg.first_chunk::<2>() else {
        return;
    };
    if u16::from_be_bytes(id) != MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16 {
        return;
    }
    match ServiceDiscoveryResponse::parse_from_bytes(&msg[2..]) {
        Ok(sdr) => info!("car: services {}", services(&sdr)),
        Err(e) => warn!("car: ServiceDiscoveryResponse parse failed: {e}"),
    }
}

fn services(sdr: &ServiceDiscoveryResponse) -> String {
    sdr.services
        .iter()
        .map(|s| format!("{}:{}", s.id(), service_kind(s)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn service_kind(s: &Service) -> String {
    if let Some(m) = s.media_sink_service.as_ref() {
        return if m.video_configs.is_empty() {
            format!("audio_sink({:?})", m.audio_type())
        } else {
            // Every configuration the car offers: resolution, fps, margins, dpi, codec
            let configs: Vec<String> = m
                .video_configs
                .iter()
                .map(|c| {
                    let res = format!("{:?}", c.codec_resolution());
                    // An omitted frame_rate means the enum's first value, VIDEO_FPS_60
                    let fps = match c.frame_rate() {
                        VideoFrameRateType::VIDEO_FPS_60 => 60,
                        VideoFrameRateType::VIDEO_FPS_30 => 30,
                    };
                    let codec = if c.video_codec_type.is_some() {
                        format!(" {:?}", c.video_codec_type())
                    } else {
                        String::new()
                    };
                    format!(
                        "{}@{fps} margins {}x{} dpi {}{codec}",
                        res.trim_start_matches("VIDEO_"),
                        c.width_margin(),
                        c.height_margin(),
                        c.density()
                    )
                })
                .collect();
            format!("video_sink({:?}: {})", m.display_type(), configs.join("; "))
        };
    }
    if let Some(n) = s.navigation_status_service.as_ref() {
        let image = n
            .image_options
            .as_ref()
            .map(|i| format!(" {}x{}x{}bit", i.width(), i.height(), i.colour_depth_bits()))
            .unwrap_or_default();
        return format!(
            "NAVIGATION_STATUS({:?} every {}ms{image})",
            n.type_(),
            n.minimum_interval_ms()
        );
    }
    if let Some(v) = s.vendor_extension_service.as_ref() {
        // Escaped like the name, so an entry cannot break the line; the opaque payload may identify the car: size only
        let apps: Vec<String> = v
            .package_white_list
            .iter()
            .map(|a| format!("{a:?}"))
            .collect();
        return format!(
            "vendor_extension(name={:?} apps=[{}] data={}B)",
            v.service_name(),
            apps.join(" "),
            v.data().len()
        );
    }
    if let Some(src) = s.sensor_source_service.as_ref() {
        let list: Vec<String> = src
            .sensors
            .iter()
            .map(|x| format!("{:?}", x.sensor_type()))
            .collect();
        return format!("sensors({})", list.join(" "));
    }
    if let Some(inp) = s.input_source_service.as_ref() {
        let ts: Vec<String> = inp
            .touchscreen
            .iter()
            .map(|t| format!("{}x{}({:?})", t.width(), t.height(), t.type_()))
            .collect();
        let pads: Vec<String> = inp
            .touchpad
            .iter()
            .map(|p| {
                format!(
                    "{}x{}(nav={},abs={},tap={})",
                    p.width(),
                    p.height(),
                    p.ui_navigation(),
                    p.ui_absolute(),
                    p.tap_as_select()
                )
            })
            .collect();
        return format!(
            "input(disp={} keys={:?} ts=[{}] pad=[{}])",
            inp.display_id(),
            inp.keycodes_supported,
            ts.join(" "),
            pads.join(" ")
        );
    }
    let kind = if s.media_source_service.is_some() {
        "mic"
    } else if s.bluetooth_service.is_some() {
        "bluetooth"
    } else if s.radio_service.is_some() {
        "radio"
    } else if s.media_playback_service.is_some() {
        "media_status"
    } else if s.phone_status_service.is_some() {
        "phone_status"
    } else if s.media_browser_service.is_some() {
        "media_browser"
    } else if s.generic_notification_service.is_some() {
        "notifications"
    } else if s.wifi_projection_service.is_some() {
        "wifi_projection"
    } else {
        "unknown"
    };
    kind.into()
}

/// Adds KEYCODE_NAVIGATION to the input service of the car's main display if missing (a key the car simply never sends),
/// so Android Auto accepts it from the proxy. Returns that input channel (None without one) and whether the SDR changed.
fn declare_nav_key(sdr: &mut ServiceDiscoveryResponse) -> (Option<u8>, bool) {
    // A car may declare an input service per display: the main display's has display_id 0 or none. Without one, no key:
    // pressing it on another display would not do
    let Some(s) = sdr.services.iter_mut().find(|s| {
        s.input_source_service
            .as_ref()
            .is_some_and(|i| i.display_id() == 0)
    }) else {
        return (None, false);
    };
    // Not a channel the relay can address: leave the car's declaration alone
    let Ok(ch) = u8::try_from(s.id()) else {
        return (None, false);
    };
    let keys = &mut s
        .input_source_service
        .mut_or_insert_default()
        .keycodes_supported;
    let nav = KeyCode::KEYCODE_NAVIGATION as i32;
    if keys.contains(&nav) {
        return (Some(ch), false);
    }
    keys.push(nav);
    info!("patch: Navigation key declared on input channel {ch}");
    (Some(ch), true)
}

/// The car's main video sink.
pub fn main_video(m: &MediaSinkService) -> bool {
    m.display_type() == DisplayType::DISPLAY_TYPE_MAIN && !m.video_configs.is_empty()
}

fn patch_sdr(o: Opts, sensor: &mut Option<u8>, sdr: &mut ServiceDiscoveryResponse) -> bool {
    let mut changed = false;

    if o.dpi > 0 {
        let dpi = u32::from(o.dpi);
        if let Some(sink) = sdr
            .services
            .iter_mut()
            .filter_map(|s| s.media_sink_service.as_mut())
            .find(|m| main_video(m))
        {
            for c in &mut sink.video_configs {
                let prev = (c.density(), c.real_density());
                if put(&mut c.density, dpi) | put(&mut c.real_density, dpi) {
                    info!("patch: MAIN DPI density/real_density {prev:?} -> {dpi}");
                    changed = true;
                }
            }
        }
    }

    if let Some(svc) = sdr
        .services
        .iter_mut()
        .find(|s| !s.sensor_source_service.sensors.is_empty())
    {
        let id = u8::try_from(svc.id()).ok();
        let src = svc
            .sensor_source_service
            .as_mut()
            .expect("non-empty sensors");
        let len = src.sensors.len();
        if o.no_tap_restriction {
            src.sensors.retain(|s| s.sensor_type() != SENSOR_SPEED);
            if src.sensors.len() != len {
                info!("patch: tap restriction removed (SENSOR_SPEED stripped)");
                changed = true;
            }
        }
        if o.video_in_motion {
            *sensor = id;
            info!("patch: sensor channel {id:?}");
            let len = src.sensors.len();
            let motion = [
                SENSOR_ACCELEROMETER_DATA,
                SENSOR_GYROSCOPE_DATA,
                SENSOR_DEAD_RECKONING_DATA,
                SENSOR_SPEED,
            ];
            src.sensors.retain(|s| !motion.contains(&s.sensor_type()));
            if (src.sensors.len() != len) | put(&mut src.location_characterization, RAW_GPS_ONLY) {
                info!("patch: video in motion: motion sensors stripped, location_characterization=RAW_GPS_ONLY");
                changed = true;
            }
        }
    }

    if o.developer_mode {
        let mut dev = put(&mut sdr.make, DHU_MAKE.into())
            | put(&mut sdr.model, DHU_MODEL.into())
            | put(&mut sdr.head_unit_make, DHU_MAKE.into())
            | put(&mut sdr.head_unit_model, DHU_MODEL.into());
        if let Some(i) = sdr.headunit_info.as_mut() {
            dev |= put(&mut i.make, DHU_MAKE.into())
                | put(&mut i.model, DHU_MODEL.into())
                | put(&mut i.head_unit_make, DHU_MAKE.into())
                | put(&mut i.head_unit_model, DHU_MODEL.into());
        }
        if dev {
            info!("patch: developer mode (make/model = {DHU_MAKE}/{DHU_MODEL})");
            changed = true;
        }
    }

    changed
}

/// Video in motion: reports a parked, stationary car.
fn patch_batch(b: &mut SensorBatch) -> bool {
    // A batch may carry several samples per sensor; each must look parked.
    let mut changed = false;
    for d in &mut b.driving_status_data {
        changed |= put(&mut d.status, 0);
    }
    for d in &mut b.gear_data {
        changed |= put(&mut d.gear, Gear::GEAR_PARK.into());
    }
    for d in &mut b.parking_brake_data {
        changed |= put(&mut d.parking_brake, true);
    }
    for d in &mut b.speed_data {
        changed |= put(&mut d.speed_e3, 0) | put(&mut d.cruise_engaged, false);
    }
    for d in &mut b.location_data {
        changed |= put(&mut d.speed_e3, 0) | put(&mut d.bearing_e6, 0);
    }
    for d in &mut b.accelerometer_data {
        // Parked car feels gravity only.
        changed |= put(&mut d.acceleration_x_e3, 0)
            | put(&mut d.acceleration_y_e3, 0)
            | put(&mut d.acceleration_z_e3, 9810);
    }
    for d in &mut b.gyroscope_data {
        changed |= put(&mut d.rotation_speed_x_e3, 0)
            | put(&mut d.rotation_speed_y_e3, 0)
            | put(&mut d.rotation_speed_z_e3, 0);
    }
    for d in &mut b.dead_reckoning_data {
        changed |= put(&mut d.steering_angle_e1, 0);
        // Keeps the car's wheel count.
        if d.wheel_speed_e3.iter().any(|&w| w != 0) {
            d.wheel_speed_e3.fill(0);
            changed = true;
        }
    }
    for d in &mut b.compass_data {
        changed |= put(&mut d.pitch_e6, 0) | put(&mut d.roll_e6, 0);
    }
    for d in &mut b.rpm_data {
        // Idle engine.
        changed |= put(&mut d.rpm_e3, 700_000);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENSOR_CH: u8 = 2;

    trait Add<T> {
        fn add(&mut self) -> &mut T;
    }

    impl<T: Default> Add<T> for Vec<T> {
        fn add(&mut self) -> &mut T {
            self.push(T::default());
            self.last_mut().unwrap()
        }
    }

    fn frame(id: u16, m: &impl Message) -> Vec<u8> {
        let mut v = id.to_be_bytes().to_vec();
        m.write_to_vec(&mut v).unwrap();
        v
    }

    fn sdr() -> Vec<u8> {
        let mut r = ServiceDiscoveryResponse::new();
        let mut video = Service::new();
        video.set_id(1);
        let sink = video.media_sink_service.mut_or_insert_default();
        sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
        for d in [140, 160] {
            let mut c = VideoConfiguration::new();
            c.set_density(d);
            c.set_real_density(d);
            sink.video_configs.push(c);
        }
        let mut sensors = Service::new();
        sensors.set_id(SENSOR_CH.into());
        let src = sensors.sensor_source_service.mut_or_insert_default();
        for t in [SENSOR_SPEED, SENSOR_GEAR, SENSOR_GYROSCOPE_DATA] {
            let mut s = sensor_source_service::Sensor::new();
            s.set_sensor_type(t);
            src.sensors.push(s);
        }
        r.services = vec![video, sensors];
        r.set_make("Car".into());
        r.set_model("X".into());
        r.headunit_info
            .mut_or_insert_default()
            .set_make("Car".into());
        frame(MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16, &r)
    }

    fn batch() -> Vec<u8> {
        let mut b = SensorBatch::new();
        b.driving_status_data.add().set_status(31);
        b.gear_data.add().set_gear(Gear::GEAR_DRIVE);
        b.parking_brake_data.add().set_parking_brake(false);
        let s = b.speed_data.add();
        s.set_speed_e3(20_000);
        s.set_cruise_engaged(true);
        b.speed_data.add().set_speed_e3(21_000);
        let l = b.location_data.add();
        l.set_latitude_e7(1);
        l.set_longitude_e7(2);
        l.set_speed_e3(20_000);
        l.set_bearing_e6(90);
        b.accelerometer_data.add().set_acceleration_x_e3(5);
        b.gyroscope_data.add().set_rotation_speed_z_e3(5);
        let d = b.dead_reckoning_data.add();
        d.set_steering_angle_e1(30);
        d.wheel_speed_e3 = vec![1, 2];
        let c = b.compass_data.add();
        c.set_bearing_e6(90);
        c.set_pitch_e6(3);
        b.rpm_data.add().set_rpm_e3(2_500_000);
        frame(SENSOR_MESSAGE_BATCH as u16, &b)
    }

    fn parse<M: Message>(v: &[u8]) -> M {
        M::parse_from_bytes(&v[2..]).unwrap()
    }

    fn run(opts: Opts) -> (Patcher, ServiceDiscoveryResponse) {
        let mut p = Patcher::new(opts);
        let mut v = sdr();
        assert!(p.car_to_phone(0, &mut v).unwrap());
        (p, parse(&v))
    }

    fn sensor_types(r: &ServiceDiscoveryResponse) -> Vec<SensorType> {
        r.services[1]
            .sensor_source_service
            .sensors
            .iter()
            .map(|s| s.sensor_type())
            .collect()
    }

    #[test]
    fn from_flags() {
        assert_eq!(Opts::from_flags(0, 0), Opts::default());
        assert_eq!(Opts::from_flags(-1, 0).dpi, 0);
        assert_eq!(Opts::from_flags(65_536, 0).dpi, 0);
        assert!(Opts::from_flags(0, FLAG_LEAVE_TO_MAP).leave_to_map);
        assert_eq!(
            Opts::from_flags(160, 7),
            Opts {
                dpi: 160,
                no_tap_restriction: true,
                video_in_motion: true,
                developer_mode: true,
                ..Default::default()
            }
        );
        assert!(Opts::from_flags(0, FLAG_KEEP_SCREEN).keep_screen);
        assert!(Opts::from_flags(0, FLAG_NAV_HUD).nav_hud);
    }

    #[test]
    fn nav_key_declared_once() {
        let mut r: ServiceDiscoveryResponse = parse(&sdr());
        assert_eq!(declare_nav_key(&mut r), (None, false));
        let mut s = Service::new();
        s.set_id(7);
        s.input_source_service.mut_or_insert_default();
        r.services.push(s);
        assert_eq!(declare_nav_key(&mut r), (Some(7), true));
        assert_eq!(declare_nav_key(&mut r), (Some(7), false));
        let keys = &r
            .services
            .last()
            .unwrap()
            .input_source_service
            .keycodes_supported;
        assert_eq!(keys, &[KeyCode::KEYCODE_NAVIGATION as i32]);
    }

    /// With an input service per display the key goes to the main display's (none without one); a channel the relay cannot
    /// address is skipped.
    #[test]
    fn nav_key_on_the_main_display() {
        let mut r: ServiceDiscoveryResponse = parse(&sdr());
        for (id, display) in [(7, Some(1)), (8, None)] {
            let mut s = Service::new();
            s.set_id(id);
            let i = s.input_source_service.mut_or_insert_default();
            if let Some(d) = display {
                i.set_display_id(d);
            }
            r.services.push(s);
        }
        assert_eq!(declare_nav_key(&mut r), (Some(8), true));
        // Only another display's input service: none
        let mut r: ServiceDiscoveryResponse = parse(&sdr());
        let mut s = Service::new();
        s.set_id(7);
        s.input_source_service
            .mut_or_insert_default()
            .set_display_id(1);
        r.services.push(s);
        assert_eq!(declare_nav_key(&mut r), (None, false));
        let mut r: ServiceDiscoveryResponse = parse(&sdr());
        let mut s = Service::new();
        s.set_id(300);
        s.input_source_service.mut_or_insert_default();
        r.services.push(s);
        assert_eq!(declare_nav_key(&mut r), (None, false));
        assert!(r
            .services
            .last()
            .unwrap()
            .input_source_service
            .keycodes_supported
            .is_empty());
    }

    #[test]
    fn off_is_noop() {
        let mut p = Patcher::new(Opts::default());
        assert!(!p.wants(0));
        for (ch, orig) in [(0, sdr()), (SENSOR_CH, batch())] {
            let mut v = orig.clone();
            assert!(!p.car_to_phone(ch, &mut v).unwrap());
            assert_eq!(v, orig);
        }
        assert!(!p.wants(SENSOR_CH));
    }

    #[test]
    fn garbage_forwarded() {
        let mut p = Patcher::new(Opts::from_flags(160, 7));
        for orig in [
            vec![],
            vec![0],
            vec![0, 6, 0xff, 0xff, 0xff],
            vec![0, 6, 0x0a, 0x05, 1],
        ] {
            let mut v = orig.clone();
            assert!(!p.car_to_phone(0, &mut v).unwrap());
            assert_eq!(v, orig);
        }
        // Other control messages are not parsed.
        let mut v = vec![0, 5, 0xff];
        assert!(!p.car_to_phone(0, &mut v).unwrap());
    }

    #[test]
    fn dpi() {
        let (p, r) = run(Opts {
            dpi: 200,
            ..Default::default()
        });
        assert!(!p.wants(SENSOR_CH));
        for c in &r.services[0].media_sink_service.video_configs {
            assert_eq!((c.density(), c.real_density()), (200, 200));
        }
        assert_eq!(sensor_types(&r).len(), 3);
        assert_eq!(r.make(), "Car");
    }

    #[test]
    fn tap_restriction() {
        let (_, r) = run(Opts {
            no_tap_restriction: true,
            ..Default::default()
        });
        assert_eq!(sensor_types(&r), [SENSOR_GEAR, SENSOR_GYROSCOPE_DATA]);
        assert_eq!(
            r.services[0].media_sink_service.video_configs[0].density(),
            140
        );
    }

    #[test]
    fn developer_mode() {
        let (_, r) = run(Opts {
            developer_mode: true,
            ..Default::default()
        });
        assert_eq!((r.make(), r.model()), (DHU_MAKE, DHU_MODEL));
        assert_eq!(
            (r.head_unit_make(), r.head_unit_model()),
            (DHU_MAKE, DHU_MODEL)
        );
        let i = &r.headunit_info;
        assert_eq!(
            (i.make(), i.model(), i.head_unit_make(), i.head_unit_model()),
            (DHU_MAKE, DHU_MODEL, DHU_MAKE, DHU_MODEL)
        );
        assert_eq!(sensor_types(&r).len(), 3);
    }

    #[test]
    fn video_in_motion() {
        let opts = Opts {
            video_in_motion: true,
            ..Default::default()
        };
        let mut p = Patcher::new(opts);
        assert!(p.wants(0) && !p.wants(SENSOR_CH));
        let mut v = batch();
        assert!(!p.car_to_phone(SENSOR_CH, &mut v).unwrap());
        let (mut p, r) = run(opts);
        assert!(p.wants(SENSOR_CH) && !p.wants(1));
        assert_eq!(sensor_types(&r), [SENSOR_GEAR]);
        assert_eq!(
            r.services[1]
                .sensor_source_service
                .location_characterization(),
            RAW_GPS_ONLY
        );

        let mut v = batch();
        assert!(p.car_to_phone(SENSOR_CH, &mut v).unwrap());
        let b: SensorBatch = parse(&v);
        assert_eq!(b.driving_status_data[0].status(), 0);
        assert_eq!(b.gear_data[0].gear(), Gear::GEAR_PARK);
        assert!(b.parking_brake_data[0].parking_brake());
        assert!(b
            .speed_data
            .iter()
            .all(|s| (s.speed_e3(), s.cruise_engaged()) == (0, false)));
        let l = &b.location_data[0];
        assert_eq!((l.latitude_e7(), l.speed_e3(), l.bearing_e6()), (1, 0, 0));
        let a = &b.accelerometer_data[0];
        assert_eq!(
            (
                a.acceleration_x_e3(),
                a.acceleration_y_e3(),
                a.acceleration_z_e3()
            ),
            (0, 0, 9810)
        );
        assert_eq!(b.gyroscope_data[0].rotation_speed_z_e3(), 0);
        assert_eq!(
            (
                b.dead_reckoning_data[0].steering_angle_e1(),
                &b.dead_reckoning_data[0].wheel_speed_e3[..]
            ),
            (0, &[0; 2][..])
        );
        let c = &b.compass_data[0];
        assert_eq!((c.bearing_e6(), c.pitch_e6(), c.roll_e6()), (90, 0, 0));
        assert_eq!(b.rpm_data[0].rpm_e3(), 700_000);

        // Already patched: no re-serialize.
        let orig = v.clone();
        assert!(!p.car_to_phone(SENSOR_CH, &mut v).unwrap());
        assert_eq!(v, orig);
    }

    #[test]
    fn all() {
        let (p, r) = run(Opts::from_flags(240, 7));
        assert!(p.wants(SENSOR_CH));
        assert_eq!(
            r.services[0].media_sink_service.video_configs[1].real_density(),
            240
        );
        assert_eq!(sensor_types(&r), [SENSOR_GEAR]);
        assert_eq!(r.model(), DHU_MODEL);
    }

    #[test]
    fn services_listed() {
        let mut r: ServiceDiscoveryResponse = parse(&sdr());
        assert_eq!(
            services(&r),
            "1:video_sink(DISPLAY_TYPE_MAIN: 800x480@60 margins 0x0 dpi 140; 800x480@60 margins 0x0 dpi 160), 2:sensors(SENSOR_SPEED SENSOR_GEAR SENSOR_GYROSCOPE_DATA)"
        );
        let mut ext = Service::new();
        ext.set_id(10);
        let v = ext.vendor_extension_service.mut_or_insert_default();
        v.set_service_name("com.example.ext".into());
        v.package_white_list = vec!["a.b".into(), "c\nd".into()];
        v.set_data(vec![0xab, 0x01]);
        r.services.push(ext);
        assert!(services(&r).ends_with(
            ", 10:vendor_extension(name=\"com.example.ext\" apps=[\"a.b\" \"c\\nd\"] data=2B)"
        ));
        let mut nav = Service::new();
        nav.set_id(8);
        let n = nav.navigation_status_service.mut_or_insert_default();
        n.set_minimum_interval_ms(500);
        n.set_type(navigation_status_service::InstrumentClusterType::IMAGE);
        let i = n.image_options.mut_or_insert_default();
        i.set_width(256);
        i.set_height(256);
        i.set_colour_depth_bits(16);
        r.services.push(nav);
        assert!(services(&r).ends_with(", 8:NAVIGATION_STATUS(IMAGE every 500ms 256x256x16bit)"));
        // Not a ServiceDiscoveryResponse, too short: ignored
        log_services(&frame(SENSOR_MESSAGE_BATCH as u16, &SensorBatch::new()));
        log_services(&[0]);
    }
}
