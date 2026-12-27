//! Touchpad-to-virtual-mouse engine for non-touchscreen head units.
//!
//! When enabled (`FLAG_TOUCHPAD_MOUSE`), `Patcher` declares a virtual `TouchScreen` on the main
//! display's input service and strips raw `TouchPad` descriptors so Android Auto accepts synthesized
//! touch events. Incoming car touchpad events move a GPU-composited cursor (`Overlay::set_cursor`),
//! convert single-finger taps and `DPAD_CENTER`/`ENTER` presses (while visible) into virtual touches,
//! and convert two-finger drags into virtual touch-drag / scroll gestures.
//!
//! Because `Overlay::set_always(true)` keeps the transcoder running throughout the session in mouse
//! mode (avoiding focus-toggle projection drops on sensitive head units), hiding the cursor on idle
//! stops drawing the pointer without tearing down transcoding.

use crate::protos::touch_event::Pointer;
use crate::protos::InputMessageId::INPUT_MESSAGE_INPUT_REPORT;
use crate::protos::{
    InputReport, KeyCode, PointerAction, ServiceDiscoveryResponse, TouchEvent, TouchScreenType,
    VideoCodecResolutionType,
};
use log::info;
use protobuf::Message;
use std::time::{Duration, Instant};

const INPUT_REPORT: u16 = INPUT_MESSAGE_INPUT_REPORT as u16;
const HIDE_AFTER: Duration = Duration::from_secs(4);
const TAP_MAX_DURATION: Duration = Duration::from_millis(320);
const TAP_RELEASE_DELAY: Duration = Duration::from_millis(60);
const TAP_MAX_MOVE: f32 = 0.035;
const SENSITIVITY: f32 = 1.6;
const SCROLL_GAIN: f32 = 1.8;
const DEFAULT_PAD_SIZE: (f32, f32) = (400.0, 400.0);

/// Input/display metadata extracted from `ServiceDiscoveryResponse` by [`patch_sdr`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseConfig {
    pub channel: u8,
    pub pad_size: (f32, f32),
    pub screen_size: (i32, i32),
}

/// Cursor overlay state pushed to the platform compositor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorUpdate {
    pub visible: bool,
    pub x: f32,
    pub y: f32,
    pub pressed: bool,
}

/// What the relay should do with a car->phone input channel message.
#[derive(Debug, PartialEq, Eq)]
pub enum InputAction {
    /// Forward the original message unchanged.
    Forward,
    /// Drop the original message.
    Drop,
    /// Replace the original message with zero or more synthesized messages.
    Replace(Vec<Vec<u8>>),
}

fn codec_res(r: VideoCodecResolutionType) -> (i32, i32) {
    use VideoCodecResolutionType::*;
    match r {
        VIDEO_800x480 => (800, 480),
        VIDEO_1280x720 => (1280, 720),
        VIDEO_1920x1080 => (1920, 1080),
        VIDEO_2560x1440 => (2560, 1440),
        VIDEO_3840x2160 => (3840, 2160),
        VIDEO_720x1280 => (720, 1280),
        VIDEO_1080x1920 => (1080, 1920),
        VIDEO_1440x2560 => (1440, 2560),
        VIDEO_2160x3840 => (2160, 3840),
    }
}

/// Inspects and patches `sdr` in place when `FLAG_TOUCHPAD_MOUSE` is enabled:
/// strips raw `TouchPad` descriptors and ensures a virtual `TouchScreen` is declared on the
/// main display's input service. Returns `(Some(config), modified)` if an input service exists.
pub fn patch_sdr(sdr: &mut ServiceDiscoveryResponse) -> (Option<MouseConfig>, bool) {
    let mut screen_size = (800, 480);
    for svc in &sdr.services {
        if let Some(m) = svc.media_sink_service.as_ref() {
            if crate::patch::main_video(m) {
                if let Some(c) = m.video_configs.first() {
                    let (w, h) = codec_res(c.codec_resolution());
                    let vw = (w - c.width_margin() as i32).max(1);
                    let vh = (h - c.height_margin() as i32).max(1);
                    screen_size = (vw, vh);
                }
                break;
            }
        }
    }

    let Some(svc) = sdr.services.iter_mut().find(|s| {
        s.input_source_service
            .as_ref()
            .is_some_and(|i| i.display_id() == 0)
    }) else {
        return (None, false);
    };
    let Ok(ch) = u8::try_from(svc.id()) else {
        return (None, false);
    };
    let inp = svc.input_source_service.mut_or_insert_default();
    let pad_size = inp
        .touchpad
        .first()
        .filter(|p| p.width() > 0 && p.height() > 0)
        .map(|p| (p.width() as f32, p.height() as f32))
        .unwrap_or(DEFAULT_PAD_SIZE);

    let mut changed = false;
    if !inp.touchpad.is_empty() {
        inp.touchpad.clear();
        changed = true;
    }
    if inp.touchscreen.is_empty() {
        let mut ts = crate::protos::input_source_service::TouchScreen::new();
        ts.set_width(screen_size.0);
        ts.set_height(screen_size.1);
        ts.set_type(TouchScreenType::CAPACITIVE);
        inp.touchscreen.push(ts);
        changed = true;
    } else {
        let ts = &inp.touchscreen[0];
        if ts.width() > 0 && ts.height() > 0 {
            screen_size = (ts.width(), ts.height());
        }
    }
    if changed {
        info!(
            "mouse: virtual touchscreen {}x{} on input ch {ch} (pad {}x{})",
            screen_size.0, screen_size.1, pad_size.0 as i32, pad_size.1 as i32
        );
    }
    (
        Some(MouseConfig {
            channel: ch,
            pad_size,
            screen_size,
        }),
        changed,
    )
}

pub struct Mouse {
    enabled: bool,
    input_ch: Option<u8>,
    screen_size: (i32, i32),
    pad_size: (f32, f32),
    pad_from_sdr: bool,
    x: f32,
    y: f32,
    visible: bool,
    pressed: bool,
    last_active: Option<Instant>,
    finger_down: bool,
    last_pad: (f32, f32),
    down_at: Option<Instant>,
    moved: f32,
    two_finger: bool,
    multi_latch: bool,
    drag_pos: (f32, f32),
    click_down: bool,
    center_intercepted: bool,
    pending_tap_up: Option<(Instant, (f32, f32))>,
    dirty: bool,
}

impl Mouse {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            input_ch: None,
            screen_size: (800, 480),
            pad_size: DEFAULT_PAD_SIZE,
            pad_from_sdr: false,
            x: 0.5,
            y: 0.5,
            visible: false,
            pressed: false,
            last_active: None,
            finger_down: false,
            last_pad: (0.0, 0.0),
            down_at: None,
            moved: 0.0,
            two_finger: false,
            multi_latch: false,
            drag_pos: (0.5, 0.5),
            click_down: false,
            center_intercepted: false,
            pending_tap_up: None,
            dirty: false,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn input_channel(&self) -> Option<u8> {
        self.input_ch
    }

    /// Applies the input channel and dimensions discovered by [`patch_sdr`].
    pub fn configure(&mut self, cfg: MouseConfig) {
        self.input_ch = Some(cfg.channel);
        self.screen_size = cfg.screen_size;
        self.pad_size = cfg.pad_size;
        self.pad_from_sdr = cfg.pad_size != DEFAULT_PAD_SIZE;
    }

    /// The phone restarted on the same car session: clear any in-progress gesture and hide the
    /// cursor while keeping the car's discovered input channel and dimensions.
    pub fn restart(&mut self) {
        self.visible = false;
        self.pressed = false;
        self.last_active = None;
        self.finger_down = false;
        self.down_at = None;
        self.moved = 0.0;
        self.two_finger = false;
        self.multi_latch = false;
        self.click_down = false;
        self.center_intercepted = false;
        self.pending_tap_up = None;
        self.dirty = false;
    }

    /// Updates touch target coordinates when the decoded video viewport becomes known.
    pub fn on_screen(&mut self, _size: (i32, i32), view: [i32; 4]) {
        if view[2] > 0 && view[3] > 0 {
            self.screen_size = (view[2], view[3]);
        }
    }

    /// Next instant when [`Self::poll`] needs to run (either tap release or idle auto-hide).
    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.enabled {
            return None;
        }
        let tap = self.pending_tap_up.map(|(at, _)| at);
        let hide = if self.visible && !self.finger_down && !self.two_finger && !self.click_down {
            self.last_active.map(|t| t + HIDE_AFTER)
        } else {
            None
        };
        match (tap, hide) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        Some(CursorUpdate {
            visible: self.visible,
            x: self.x,
            y: self.y,
            pressed: self.pressed,
        })
    }

    fn set_visible(&mut self, v: bool, now: Instant) {
        if v {
            self.last_active = Some(now);
        }
        if self.visible != v {
            self.visible = v;
            if !v {
                self.pressed = false;
            }
            self.dirty = true;
        }
    }

    fn set_pressed(&mut self, p: bool) {
        if self.pressed != p {
            self.pressed = p;
            self.dirty = true;
        }
    }

    /// Handles one car->phone message on the input channel.
    pub fn on_car_input(&mut self, msg: &[u8], now: Instant) -> InputAction {
        if !self.enabled || !msg.starts_with(&INPUT_REPORT.to_be_bytes()) {
            return InputAction::Forward;
        }
        let Ok(mut report) = InputReport::parse_from_bytes(&msg[2..]) else {
            return InputAction::Forward;
        };

        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut modified = false;

        if let Some(pad) = report.touchpad_event.take() {
            modified = true;
            self.handle_touchpad(&pad, now, &mut out);
        }

        if let Some(rel) = report.relative_event.as_ref() {
            if !rel.data.is_empty() && self.visible {
                self.set_visible(false, now);
            }
        }

        if let Some(key_ev) = report.key_event.as_mut() {
            let mut remaining = Vec::with_capacity(key_ev.keys.len());
            for k in key_ev.keys.drain(..) {
                let code = k.keycode();
                let down = k.down();
                if code == KeyCode::KEYCODE_DPAD_CENTER as u32
                    || code == KeyCode::KEYCODE_ENTER as u32
                {
                    if down {
                        if self.visible {
                            modified = true;
                            self.center_intercepted = true;
                            self.last_active = Some(now);
                            if !self.two_finger && !self.click_down {
                                self.click_down = true;
                                self.set_pressed(true);
                                out.push(self.touch_frame(
                                    PointerAction::ACTION_DOWN,
                                    self.x,
                                    self.y,
                                ));
                            }
                            continue;
                        }
                        self.center_intercepted = false;
                    } else if self.center_intercepted {
                        modified = true;
                        self.center_intercepted = false;
                        self.last_active = Some(now);
                        if self.click_down {
                            self.click_down = false;
                            self.set_pressed(false);
                            out.push(self.touch_frame(PointerAction::ACTION_UP, self.x, self.y));
                        }
                        continue;
                    }
                } else if is_nav_key(code) && self.visible {
                    self.set_visible(false, now);
                }
                remaining.push(k);
            }
            key_ev.keys = remaining;
            if key_ev.keys.is_empty() {
                report.key_event.clear();
            }
        }

        if !modified {
            return InputAction::Forward;
        }
        if has_remaining_events(&report) {
            let mut rem = INPUT_REPORT.to_be_bytes().to_vec();
            if report.write_to_vec(&mut rem).is_ok() {
                out.insert(0, rem);
            }
        }
        if out.is_empty() {
            InputAction::Drop
        } else {
            InputAction::Replace(out)
        }
    }

    /// Processes scheduled tap-release and idle auto-hide deadlines.
    pub fn poll(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if !self.enabled {
            return out;
        }
        if let Some((at, (tx, ty))) = self.pending_tap_up {
            if now >= at {
                self.pending_tap_up = None;
                self.set_pressed(false);
                out.push(self.touch_frame(PointerAction::ACTION_UP, tx, ty));
            }
        }
        if self.visible
            && !self.finger_down
            && !self.two_finger
            && !self.click_down
            && self
                .last_active
                .is_some_and(|t| now.saturating_duration_since(t) >= HIDE_AFTER)
        {
            self.set_visible(false, now);
        }
        out
    }

    fn handle_touchpad(&mut self, ev: &TouchEvent, now: Instant, out: &mut Vec<Vec<u8>>) {
        let action = ev.action();
        let count = ev.pointer_data.len();

        // Action-level cleanup runs before requiring pointer data so empty UP frames cannot stick state.
        if count == 0 {
            if matches!(
                action,
                PointerAction::ACTION_UP | PointerAction::ACTION_POINTER_UP
            ) {
                if self.two_finger {
                    self.two_finger = false;
                    self.set_pressed(false);
                    out.push(self.touch_frame(
                        PointerAction::ACTION_UP,
                        self.drag_pos.0,
                        self.drag_pos.1,
                    ));
                }
                self.finger_down = false;
                self.multi_latch = false;
                self.down_at = None;
            }
            return;
        }

        let p0 = &ev.pointer_data[0];
        let (px, py) = (p0.x() as f32, p0.y() as f32);
        if !self.pad_from_sdr {
            if px > self.pad_size.0 {
                self.pad_size.0 = px;
            }
            if py > self.pad_size.1 {
                self.pad_size.1 = py;
            }
        }

        self.set_visible(true, now);

        // Two-finger gesture -> virtual touch drag / scroll.
        if count >= 2 || action == PointerAction::ACTION_POINTER_DOWN {
            if !self.two_finger {
                self.two_finger = true;
                self.multi_latch = true;
                self.finger_down = false;
                self.down_at = None;
                self.last_pad = (px, py);
                self.drag_pos = (self.x, self.y);
                self.set_pressed(true);
                out.push(self.touch_frame(
                    PointerAction::ACTION_DOWN,
                    self.drag_pos.0,
                    self.drag_pos.1,
                ));
            } else if action == PointerAction::ACTION_POINTER_UP {
                self.two_finger = false;
                self.set_pressed(false);
                out.push(self.touch_frame(
                    PointerAction::ACTION_UP,
                    self.drag_pos.0,
                    self.drag_pos.1,
                ));
            } else {
                let dx = (px - self.last_pad.0) / self.pad_size.0.max(1.0) * SCROLL_GAIN;
                let dy = (py - self.last_pad.1) / self.pad_size.1.max(1.0) * SCROLL_GAIN;
                self.last_pad = (px, py);
                if dx != 0.0 || dy != 0.0 {
                    self.drag_pos.0 = (self.drag_pos.0 + dx).clamp(0.02, 0.98);
                    self.drag_pos.1 = (self.drag_pos.1 + dy).clamp(0.02, 0.98);
                    out.push(self.touch_frame(
                        PointerAction::ACTION_MOVED,
                        self.drag_pos.0,
                        self.drag_pos.1,
                    ));
                }
            }
            return;
        }

        // Single-finger gesture -> cursor movement + tap-to-click.
        match action {
            PointerAction::ACTION_DOWN => {
                // Release any stale two-finger press before starting a fresh gesture.
                if self.two_finger {
                    self.two_finger = false;
                    self.set_pressed(false);
                    out.push(self.touch_frame(
                        PointerAction::ACTION_UP,
                        self.drag_pos.0,
                        self.drag_pos.1,
                    ));
                }
                self.multi_latch = false;
                self.finger_down = true;
                self.last_pad = (px, py);
                self.down_at = Some(now);
                self.moved = 0.0;
            }
            PointerAction::ACTION_MOVED => {
                if self.multi_latch {
                    // Remaining finger after a two-finger lift: ignore until all pointers lift.
                    return;
                }
                if !self.finger_down {
                    self.finger_down = true;
                    self.last_pad = (px, py);
                    self.down_at = Some(now);
                    self.moved = 0.0;
                    return;
                }
                let dx = (px - self.last_pad.0) / self.pad_size.0.max(1.0) * SENSITIVITY;
                let dy = (py - self.last_pad.1) / self.pad_size.1.max(1.0) * SENSITIVITY;
                self.last_pad = (px, py);
                if dx != 0.0 || dy != 0.0 {
                    self.moved += dx.hypot(dy);
                    self.x = (self.x + dx).clamp(0.0, 1.0);
                    self.y = (self.y + dy).clamp(0.0, 1.0);
                    self.dirty = true;
                    if self.click_down {
                        out.push(self.touch_frame(PointerAction::ACTION_MOVED, self.x, self.y));
                    }
                }
            }
            PointerAction::ACTION_UP | PointerAction::ACTION_POINTER_UP => {
                if self.two_finger {
                    self.two_finger = false;
                    self.set_pressed(false);
                    out.push(self.touch_frame(
                        PointerAction::ACTION_UP,
                        self.drag_pos.0,
                        self.drag_pos.1,
                    ));
                } else if !self.multi_latch {
                    let is_tap = self.finger_down
                        && self.moved <= TAP_MAX_MOVE
                        && self
                            .down_at
                            .is_some_and(|t| now.saturating_duration_since(t) <= TAP_MAX_DURATION);
                    if is_tap && !self.click_down {
                        if let Some((_, (px, py))) = self.pending_tap_up.take() {
                            out.push(self.touch_frame(PointerAction::ACTION_UP, px, py));
                        }
                        self.set_pressed(true);
                        out.push(self.touch_frame(PointerAction::ACTION_DOWN, self.x, self.y));
                        self.pending_tap_up = Some((now + TAP_RELEASE_DELAY, (self.x, self.y)));
                    }
                }
                self.finger_down = false;
                self.multi_latch = false;
                self.down_at = None;
            }
            PointerAction::ACTION_POINTER_DOWN => {}
        }
    }

    fn touch_frame(&self, action: PointerAction, nx: f32, ny: f32) -> Vec<u8> {
        let mut r = InputReport::new();
        r.set_timestamp(0);
        let te = r.touch_event.mut_or_insert_default();
        te.set_action(action);
        te.set_action_index(0);
        let mut p = Pointer::new();
        let tx = (nx * self.screen_size.0.max(1) as f32).round() as u32;
        let ty = (ny * self.screen_size.1.max(1) as f32).round() as u32;
        p.set_x(tx);
        p.set_y(ty);
        p.set_pointer_id(0);
        te.pointer_data.push(p);
        let mut out = INPUT_REPORT.to_be_bytes().to_vec();
        let _ = r.write_to_vec(&mut out);
        out
    }
}

fn is_nav_key(code: u32) -> bool {
    matches!(
        code,
        c if c == KeyCode::KEYCODE_DPAD_UP as u32
            || c == KeyCode::KEYCODE_DPAD_DOWN as u32
            || c == KeyCode::KEYCODE_DPAD_LEFT as u32
            || c == KeyCode::KEYCODE_DPAD_RIGHT as u32
    )
}

fn has_remaining_events(r: &InputReport) -> bool {
    r.touch_event.is_some()
        || r.key_event.as_ref().is_some_and(|k| !k.keys.is_empty())
        || r.absolute_event.is_some()
        || r.relative_event.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protos::key_event::Key;
    use crate::protos::relative_event::Rel;
    use crate::protos::{DisplayType, RelativeEvent, Service, VideoConfiguration};

    fn pad_msg(action: PointerAction, pts: &[(u32, u32)]) -> Vec<u8> {
        let mut r = InputReport::new();
        r.set_timestamp(0);
        let te = r.touchpad_event.mut_or_insert_default();
        te.set_action(action);
        te.set_action_index(0);
        for (i, &(x, y)) in pts.iter().enumerate() {
            let mut p = Pointer::new();
            p.set_x(x);
            p.set_y(y);
            p.set_pointer_id(i as u32);
            te.pointer_data.push(p);
        }
        let mut out = INPUT_REPORT.to_be_bytes().to_vec();
        r.write_to_vec(&mut out).unwrap();
        out
    }

    fn key_msg(code: KeyCode, down: bool) -> Vec<u8> {
        let mut r = InputReport::new();
        r.set_timestamp(0);
        let mut k = Key::new();
        k.set_keycode(code as u32);
        k.set_down(down);
        k.set_metastate(0);
        k.set_longpress(false);
        r.key_event.mut_or_insert_default().keys.push(k);
        let mut out = INPUT_REPORT.to_be_bytes().to_vec();
        r.write_to_vec(&mut out).unwrap();
        out
    }

    fn rel_msg(code: u32, delta: i32) -> Vec<u8> {
        let mut r = InputReport::new();
        r.set_timestamp(0);
        let mut rel = Rel::new();
        rel.set_keycode(code);
        rel.set_delta(delta);
        let mut ev = RelativeEvent::new();
        ev.data.push(rel);
        r.relative_event = protobuf::MessageField::some(ev);
        let mut out = INPUT_REPORT.to_be_bytes().to_vec();
        r.write_to_vec(&mut out).unwrap();
        out
    }

    #[test]
    fn sdr_injects_touchscreen_and_strips_touchpad() {
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut vs = Service::new();
        vs.set_id(1);
        let sink = vs.media_sink_service.mut_or_insert_default();
        sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
        let mut vc = VideoConfiguration::new();
        vc.set_codec_resolution(VideoCodecResolutionType::VIDEO_1920x1080);
        vc.set_height_margin(360);
        sink.video_configs.push(vc);
        sdr.services.push(vs);

        let mut is = Service::new();
        is.set_id(3);
        let inp = is.input_source_service.mut_or_insert_default();
        let mut tp = crate::protos::input_source_service::TouchPad::new();
        tp.set_width(600);
        tp.set_height(400);
        inp.touchpad.push(tp);
        sdr.services.push(is);

        let (cfg, changed) = patch_sdr(&mut sdr);
        assert!(changed);
        let cfg = cfg.unwrap();
        assert_eq!(cfg.channel, 3);
        assert_eq!(cfg.screen_size, (1920, 720));
        assert_eq!(cfg.pad_size, (600.0, 400.0));
        let patched_inp = sdr.services[1].input_source_service.as_ref().unwrap();
        assert!(patched_inp.touchpad.is_empty());
        assert_eq!(patched_inp.touchscreen.len(), 1);
        assert_eq!(patched_inp.touchscreen[0].width(), 1920);
        assert_eq!(patched_inp.touchscreen[0].height(), 720);
    }

    #[test]
    fn touchpad_move_tap_and_deadline_autohide() {
        let mut m = Mouse::new(true);
        m.configure(MouseConfig {
            channel: 3,
            pad_size: (500.0, 500.0),
            screen_size: (1920, 720),
        });
        let t0 = Instant::now();
        assert_eq!(m.next_deadline(), None);

        assert_eq!(
            m.on_car_input(&pad_msg(PointerAction::ACTION_DOWN, &[(100, 100)]), t0),
            InputAction::Drop
        );
        assert_eq!(
            m.on_car_input(
                &pad_msg(PointerAction::ACTION_MOVED, &[(150, 100)]),
                t0 + Duration::from_millis(20),
            ),
            InputAction::Drop
        );
        let c = m.take_cursor_update().unwrap();
        assert!(c.visible && c.x > 0.5);
        assert_eq!(
            m.on_car_input(
                &pad_msg(PointerAction::ACTION_UP, &[(150, 100)]),
                t0 + Duration::from_millis(40),
            ),
            InputAction::Drop
        );
        // Idle deadline is armed once finger lifts.
        assert_eq!(
            m.next_deadline(),
            Some(t0 + Duration::from_millis(40) + HIDE_AFTER)
        );

        // Quick tap synthesizes ACTION_DOWN and schedules ACTION_UP via next_deadline().
        let t1 = t0 + Duration::from_millis(500);
        assert_eq!(
            m.on_car_input(&pad_msg(PointerAction::ACTION_DOWN, &[(200, 200)]), t1),
            InputAction::Drop
        );
        let act = m.on_car_input(
            &pad_msg(PointerAction::ACTION_UP, &[(201, 200)]),
            t1 + Duration::from_millis(50),
        );
        let InputAction::Replace(msgs) = act else {
            panic!("expected synthesized touch down");
        };
        assert_eq!(msgs.len(), 1);
        let r = InputReport::parse_from_bytes(&msgs[0][2..]).unwrap();
        assert_eq!(r.touch_event.action(), PointerAction::ACTION_DOWN);
        let tap_dl = t1 + Duration::from_millis(50) + TAP_RELEASE_DELAY;
        assert_eq!(m.next_deadline(), Some(tap_dl));

        let up_msgs = m.poll(tap_dl);
        assert_eq!(up_msgs.len(), 1);
        let r_up = InputReport::parse_from_bytes(&up_msgs[0][2..]).unwrap();
        assert_eq!(r_up.touch_event.action(), PointerAction::ACTION_UP);

        // Idle hide fires at HIDE_AFTER.
        let hide_dl = m.next_deadline().unwrap();
        assert!(m.poll(hide_dl).is_empty());
        assert!(!m.take_cursor_update().unwrap().visible);
        assert_eq!(m.next_deadline(), None);
    }

    #[test]
    fn two_finger_lift_and_stale_two_finger_down() {
        let mut m = Mouse::new(true);
        let t0 = Instant::now();
        let InputAction::Replace(msgs) = m.on_car_input(
            &pad_msg(
                PointerAction::ACTION_POINTER_DOWN,
                &[(100, 100), (200, 100)],
            ),
            t0,
        ) else {
            panic!("expected ACTION_DOWN");
        };
        assert_eq!(msgs.len(), 1);

        // Lifting one finger emits ACTION_UP and latches remaining single-finger moves/up.
        let InputAction::Replace(msgs) = m.on_car_input(
            &pad_msg(PointerAction::ACTION_POINTER_UP, &[(100, 120), (200, 120)]),
            t0 + Duration::from_millis(30),
        ) else {
            panic!("expected ACTION_UP");
        };
        assert_eq!(
            InputReport::parse_from_bytes(&msgs[0][2..])
                .unwrap()
                .touch_event
                .action(),
            PointerAction::ACTION_UP
        );
        assert_eq!(
            m.on_car_input(
                &pad_msg(PointerAction::ACTION_MOVED, &[(101, 121)]),
                t0 + Duration::from_millis(40),
            ),
            InputAction::Drop
        );
        assert_eq!(
            m.on_car_input(
                &pad_msg(PointerAction::ACTION_UP, &[(101, 121)]),
                t0 + Duration::from_millis(60),
            ),
            InputAction::Drop
        );

        // If a head unit drops POINTER_UP and sends a fresh ACTION_DOWN, stale two_finger emits UP.
        let _ = m.on_car_input(
            &pad_msg(
                PointerAction::ACTION_POINTER_DOWN,
                &[(100, 100), (200, 100)],
            ),
            t0 + Duration::from_millis(200),
        );
        let InputAction::Replace(msgs) = m.on_car_input(
            &pad_msg(PointerAction::ACTION_DOWN, &[(150, 150)]),
            t0 + Duration::from_millis(250),
        ) else {
            panic!("expected stale two_finger release ACTION_UP");
        };
        assert_eq!(
            InputReport::parse_from_bytes(&msgs[0][2..])
                .unwrap()
                .touch_event
                .action(),
            PointerAction::ACTION_UP
        );
    }

    #[test]
    fn center_key_intercept_and_two_finger_key_up_match() {
        let mut m = Mouse::new(true);
        let t0 = Instant::now();
        // Hidden: both key-down and key-up forward raw even if cursor appears before key-up.
        assert_eq!(
            m.on_car_input(&key_msg(KeyCode::KEYCODE_DPAD_CENTER, true), t0),
            InputAction::Forward
        );
        let _ = m.on_car_input(
            &pad_msg(PointerAction::ACTION_DOWN, &[(50, 50)]),
            t0 + Duration::from_millis(10),
        );
        assert_eq!(
            m.on_car_input(
                &key_msg(KeyCode::KEYCODE_DPAD_CENTER, false),
                t0 + Duration::from_millis(20),
            ),
            InputAction::Forward
        );

        // During two_finger: center key-down is dropped AND its matching key-up is also dropped.
        let _ = m.on_car_input(
            &pad_msg(PointerAction::ACTION_POINTER_DOWN, &[(50, 50), (150, 50)]),
            t0 + Duration::from_millis(30),
        );
        assert_eq!(
            m.on_car_input(
                &key_msg(KeyCode::KEYCODE_DPAD_CENTER, true),
                t0 + Duration::from_millis(40),
            ),
            InputAction::Drop
        );
        assert_eq!(
            m.on_car_input(
                &key_msg(KeyCode::KEYCODE_DPAD_CENTER, false),
                t0 + Duration::from_millis(50),
            ),
            InputAction::Drop
        );
    }

    #[test]
    fn roller_input_hides_cursor_and_forwards() {
        let mut m = Mouse::new(true);
        let t0 = Instant::now();
        let _ = m.on_car_input(&pad_msg(PointerAction::ACTION_DOWN, &[(50, 50)]), t0);
        assert!(m.take_cursor_update().unwrap().visible);
        assert_eq!(
            m.on_car_input(&rel_msg(65536, 1), t0 + Duration::from_millis(20)),
            InputAction::Forward
        );
        assert!(!m.take_cursor_update().unwrap().visible);
    }
}
