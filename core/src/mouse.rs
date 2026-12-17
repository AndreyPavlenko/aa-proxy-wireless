//! Virtual mouse pointer over Android Auto's input channel + video overlay.
//! Converts car touchpad events (and optionally D-pad / roller keys) into a GPU-composited cursor
//! and synthesized touchscreen events, so non-touchscreen head units (e.g. Mercedes COMAND touchpad)
//! get pixel-accurate pointer control everywhere in Android Auto and Fermata.
//! SPDX-License-Identifier: GPL-2.0-only

use crate::patch::main_video;
use crate::protos::input_source_service::TouchScreen;
use crate::protos::key_event::Key;
use crate::protos::touch_event::Pointer;
use crate::protos::InputMessageId::INPUT_MESSAGE_INPUT_REPORT;
use crate::protos::{
    InputReport, KeyCode, PointerAction, ServiceDiscoveryResponse, TouchEvent, TouchScreenType,
    VideoCodecResolutionType,
};
use log::info;
use protobuf::Message;
use std::time::{Duration, Instant};

const INPUT_REPORT_ID: u16 = INPUT_MESSAGE_INPUT_REPORT as u16;

/// Cursor auto-hides after this much inactivity so full-screen video stays clean and H.264
/// passthrough resumes automatically.
const IDLE_HIDE: Duration = Duration::from_secs(5);
/// Maximum duration & travel (fraction of touchpad diagonal) to classify a touchpad touch as a tap.
const TAP_MAX_DURATION: Duration = Duration::from_millis(320);
const TAP_MAX_TRAVEL: f32 = 0.035;
/// Delay between synthesized ACTION_DOWN and ACTION_UP for tap-to-click so Android/WebView registers it.
const TAP_RELEASE_DELAY: Duration = Duration::from_millis(28);
/// Initial hold delay before D-pad keys begin continuous smooth gliding.
const DPAD_HOLD_DELAY: Duration = Duration::from_millis(140);

const DPAD_UP: u8 = 1;
const DPAD_DOWN: u8 = 2;
const DPAD_LEFT: u8 = 4;
const DPAD_RIGHT: u8 = 8;

/// Visual cursor state pushed to the Kotlin/OpenGL overlay compositor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorState {
    pub visible: bool,
    /// Normalized [0.0..1.0] inside the visible video viewport.
    pub x: f32,
    pub y: f32,
    pub pressed: bool,
}

/// Disposition of an incoming car->phone input message.
#[derive(Debug)]
pub enum InputAction {
    /// Forward the (possibly modified) message as-is.
    Forward,
    /// Drop the incoming message without forwarding.
    Drop,
    /// Drop the incoming message and transmit these replacement messages on the input channel.
    Replace(Vec<Vec<u8>>),
}

pub struct Mouse {
    touchpad_mouse: bool,
    dpad_mouse: bool,
    /// Main display (display_id == 0) input channel, if any.
    input_ch: Option<u8>,
    /// Touchscreen coordinate space declared to Android Auto.
    ts_size: (u32, u32),
    /// Active H.264 codec frame dimensions.
    vid_size: (i32, i32),
    /// Visible viewport [vx, vy, vw, vh] inside vid_size.
    view: [i32; 4],
    /// Touchpad coordinate span (auto-expands if events exceed declared bounds).
    pad_size: (f32, f32),

    // Cursor state in normalized visible coordinates [0.0..1.0].
    cx: f32,
    cy: f32,
    visible: bool,
    last_activity: Instant,

    // Single-finger touchpad tracking.
    finger_down: bool,
    last_x: f32,
    last_y: f32,
    down_at: Instant,
    moved: f32,

    // Two-finger touchpad drag/scroll tracking.
    two_finger: bool,
    /// Set when a 2-finger gesture ends via ACTION_POINTER_UP so the remaining finger doesn't trigger a jump/tap.
    ignore_until_up: bool,
    two_last_x: f32,
    two_last_y: f32,
    drag_x: f32,
    drag_y: f32,

    // Physical click (DPAD_CENTER / ENTER) held state -> supports click-and-drag.
    click_down: bool,
    click_down_at: Instant,

    // Pending synthetic tap release: (due_at, car_timestamp_us, tx, ty).
    pending_up: Option<(Instant, u64, u32, u32)>,

    // Last observed car InputReport timestamp (us) and when we observed it, to keep synthesized timestamps in the car's domain.
    last_car_ts: Option<(u64, Instant)>,

    // D-pad smooth glide state.
    dpad_held: u8,
    dpad_hold_since: Instant,
    dpad_last_tick: Instant,

    // Last quantized state emitted to the overlay so we don't spam JNI on no-ops.
    last_sent: Option<(bool, i32, i32, bool)>,
}

impl Mouse {
    pub fn new(touchpad_mouse: bool, dpad_mouse: bool) -> Self {
        let now = Instant::now();
        Self {
            touchpad_mouse,
            dpad_mouse,
            input_ch: None,
            ts_size: (1280, 720),
            vid_size: (1280, 720),
            view: [0, 0, 1280, 720],
            pad_size: (1000.0, 1000.0),
            cx: 0.5,
            cy: 0.5,
            visible: false,
            last_activity: now,
            finger_down: false,
            last_x: 0.0,
            last_y: 0.0,
            down_at: now,
            moved: 0.0,
            two_finger: false,
            ignore_until_up: false,
            two_last_x: 0.0,
            two_last_y: 0.0,
            drag_x: 0.5,
            drag_y: 0.5,
            click_down: false,
            click_down_at: now,
            pending_up: None,
            last_car_ts: None,
            dpad_held: 0,
            dpad_hold_since: now,
            dpad_last_tick: now,
            last_sent: None,
        }
    }

    pub fn enabled(&self) -> bool {
        self.touchpad_mouse || self.dpad_mouse
    }

    pub fn input_channel(&self) -> Option<u8> {
        self.input_ch
    }

    /// True while a fast poll interval (~16 ms) is needed for tap release, D-pad glide, or idle hide.
    pub fn needs_fast_tick(&self) -> bool {
        self.pending_up.is_some() || self.dpad_held != 0
    }

    /// True while the cursor is visible and waiting on the idle auto-hide deadline.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Inspects and (when mouse mode is enabled) patches the car's ServiceDiscoveryResponse:
    /// ensures a virtual TouchScreen exists on the main InputSourceService and strips TouchPad
    /// declarations when `touchpad_mouse` is active so Android Auto enters full touch mode.
    pub fn on_sdr(&mut self, sdr: &mut ServiceDiscoveryResponse) -> bool {
        let mut vid_w = 1280i32;
        let mut vid_h = 720i32;
        let mut wm = 0i32;
        let mut hm = 0i32;

        if let Some(sink) = sdr
            .services
            .iter()
            .filter_map(|s| s.media_sink_service.as_ref())
            .find(|m| main_video(m))
        {
            // Pick the largest codec resolution offered as default virtual touchscreen dimensions.
            if let Some(best) = sink
                .video_configs
                .iter()
                .max_by_key(|c| {
                    let (w, h) = codec_res(c.codec_resolution());
                    (w as i64) * (h as i64)
                })
            {
                let (w, h) = codec_res(best.codec_resolution());
                vid_w = w;
                vid_h = h;
                wm = best.width_margin() as i32;
                hm = best.height_margin() as i32;
            }
        }
        self.vid_size = (vid_w, vid_h);
        self.view = [
            wm / 2,
            hm / 2,
            (vid_w - wm).max(1),
            (vid_h - hm).max(1),
        ];

        let Some(svc) = sdr.services.iter_mut().find(|s| {
            s.input_source_service
                .as_ref()
                .is_some_and(|i| i.display_id() == 0)
        }) else {
            return false;
        };
        let Ok(ch) = u8::try_from(svc.id()) else {
            return false;
        };
        self.input_ch = Some(ch);
        let input = svc.input_source_service.mut_or_insert_default();

        if let Some(pad) = input.touchpad.first() {
            let pw = pad.width().max(1) as f32;
            let ph = pad.height().max(1) as f32;
            self.pad_size = (pw, ph);
        }

        if let Some(ts) = input.touchscreen.first() {
            self.ts_size = (ts.width().max(1) as u32, ts.height().max(1) as u32);
        } else {
            // Android Auto maps TouchScreen coordinates across the visible display area (dispWidth x dispHeight).
            self.ts_size = (self.view[2].max(1) as u32, self.view[3].max(1) as u32);
        }

        if !self.enabled() {
            return false;
        }

        let mut changed = false;
        if input.touchscreen.is_empty() {
            let mut ts = TouchScreen::new();
            ts.set_width(self.ts_size.0 as i32);
            ts.set_height(self.ts_size.1 as i32);
            ts.set_type(TouchScreenType::CAPACITIVE);
            input.touchscreen.push(ts);
            info!(
                "mouse: injected virtual touchscreen {}x{} on input channel {:?}",
                self.ts_size.0, self.ts_size.1, self.input_ch
            );
            changed = true;
        }
        if self.touchpad_mouse && !input.touchpad.is_empty() {
            info!(
                "mouse: intercepting touchpad ({}x{}) as mouse pointer",
                self.pad_size.0 as i32, self.pad_size.1 as i32
            );
            input.touchpad.clear();
            changed = true;
        }
        changed
    }

    /// Updates exact active video frame size and visible viewport once SPS/PPS is known.
    pub fn on_screen(&mut self, size: (i32, i32), view: [i32; 4]) {
        if size.0 > 0 && size.1 > 0 {
            self.vid_size = size;
            self.view = view;
        }
    }

    /// Processes a car->phone message on the main input channel.
    pub fn on_car_input(
        &mut self,
        msg: &mut Vec<u8>,
        diag: bool,
        now: Instant,
    ) -> InputAction {
        let Some(&id_bytes) = msg.first_chunk::<2>() else {
            return InputAction::Forward;
        };
        if u16::from_be_bytes(id_bytes) != INPUT_REPORT_ID {
            return InputAction::Forward;
        }
        let Ok(mut report) = InputReport::parse_from_bytes(&msg[2..]) else {
            return InputAction::Forward;
        };

        if diag {
            log_input_report(&report);
        }

        if !self.enabled() {
            return InputAction::Forward;
        }

        let mut out_msgs: Vec<Vec<u8>> = Vec::new();
        let mut consumed = false;
        let ts = report.timestamp();
        self.last_car_ts = Some((ts, now));

        // 1. Handle AA TouchPad events -> virtual mouse pointer + tap click + 2-finger scroll.
        if self.touchpad_mouse {
            if let Some(pad) = report.touchpad_event.take() {
                consumed = true;
                self.handle_touchpad(&pad, ts, now, &mut out_msgs);
            }
        }

        // 2. Handle key events:
        //    - DPAD_CENTER / ENTER: press intercepted when cursor is visible; release ONLY intercepted if press was.
        //    - DPAD_UP/DOWN/LEFT/RIGHT when dpad_mouse is ON -> smooth cursor movement;
        //      when dpad_mouse is OFF -> immediately hand back to native AA focus by hiding idle cursor.
        if let Some(mut ke) = report.key_event.take() {
            let mut remaining: Vec<Key> = Vec::with_capacity(ke.keys.len());
            for k in ke.keys {
                let code = k.keycode();
                let down = k.down();
                if code == KeyCode::KEYCODE_DPAD_CENTER as u32
                    || code == KeyCode::KEYCODE_ENTER as u32
                {
                    if down && self.visible && !self.click_down {
                        consumed = true;
                        self.last_activity = now;
                        self.flush_pending_up(&mut out_msgs);
                        if !self.two_finger {
                            self.click_down = true;
                            self.click_down_at = now;
                            let (tx, ty) = self.touch_xy(self.cx, self.cy);
                            out_msgs.push(encode_touch(ts, PointerAction::ACTION_DOWN, tx, ty));
                        }
                        continue;
                    } else if !down && self.click_down {
                        consumed = true;
                        self.last_activity = now;
                        self.click_down = false;
                        let (tx, ty) = self.touch_xy(self.cx, self.cy);
                        let held = now.saturating_duration_since(self.click_down_at);
                        if held < TAP_RELEASE_DELAY {
                            let rem = TAP_RELEASE_DELAY - held;
                            let up_ts = ts.saturating_add(rem.as_micros() as u64);
                            self.pending_up = Some((now + rem, up_ts, tx, ty));
                        } else {
                            out_msgs.push(encode_touch(ts, PointerAction::ACTION_UP, tx, ty));
                        }
                        continue;
                    }
                }
                if let Some(bit) = dpad_bit(code) {
                    if self.dpad_mouse {
                        consumed = true;
                        self.handle_dpad_key(bit, down, ts, now, &mut out_msgs);
                        continue;
                    } else if down && !self.click_down && !self.finger_down && !self.two_finger {
                        self.visible = false;
                    }
                }
                remaining.push(k);
            }
            if !remaining.is_empty() {
                ke.keys = remaining;
                report.key_event = protobuf::MessageField::some(ke);
            }
        }

        // 3. When roller/D-pad mouse is OFF, spinning the rotary wheel hands focus straight back
        //    to native Android Auto so pressing the roller selects the highlighted item immediately.
        if !self.dpad_mouse
            && report.relative_event.is_some()
            && !self.click_down
            && !self.finger_down
            && !self.two_finger
        {
            self.visible = false;
        }

        if !consumed {
            return InputAction::Forward;
        }

        // If any non-consumed fields (e.g. BACK key or rotary event) remain in the same InputReport,
        // keep forwarding them alongside any synthesized touch events.
        let has_remaining = report.touch_event.is_some()
            || report.key_event.is_some()
            || report.absolute_event.is_some()
            || report.relative_event.is_some()
            || report.touchpad_event.is_some();

        if has_remaining {
            let mut rem = INPUT_REPORT_ID.to_be_bytes().to_vec();
            if report.write_to_vec(&mut rem).is_ok() {
                out_msgs.push(rem);
            }
        }

        if out_msgs.is_empty() {
            InputAction::Drop
        } else {
            InputAction::Replace(out_msgs)
        }
    }

    /// Periodic tick: fires delayed tap-release ACTION_UP, drives smooth D-pad glide, and auto-hides idle cursor.
    pub fn poll(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();

        // 1. Delayed tap-to-click release (using car's timestamp domain).
        if let Some((due, up_ts, tx, ty)) = self.pending_up {
            if now >= due {
                self.pending_up = None;
                out.push(encode_touch(up_ts, PointerAction::ACTION_UP, tx, ty));
            }
        }

        // 2. Smooth D-pad hold-to-glide movement.
        if self.dpad_mouse && self.dpad_held != 0 {
            let held_for = now.saturating_duration_since(self.dpad_hold_since);
            if held_for >= DPAD_HOLD_DELAY {
                let dt = now.saturating_duration_since(self.dpad_last_tick);
                if dt >= Duration::from_millis(12) {
                    self.dpad_last_tick = now;
                    let dt_s = dt.as_secs_f32().min(0.1);
                    // Ramp speed smoothly from 0.35 to 0.95 screen/sec over 0.6 s of holding.
                    let ramp = ((held_for - DPAD_HOLD_DELAY).as_secs_f32() / 0.6).clamp(0.0, 1.0);
                    let speed = 0.35 + 0.60 * ramp;
                    let mut dx = 0.0f32;
                    let mut dy = 0.0f32;
                    if self.dpad_held & DPAD_LEFT != 0 {
                        dx -= 1.0;
                    }
                    if self.dpad_held & DPAD_RIGHT != 0 {
                        dx += 1.0;
                    }
                    if self.dpad_held & DPAD_UP != 0 {
                        dy -= 1.0;
                    }
                    if self.dpad_held & DPAD_DOWN != 0 {
                        dy += 1.0;
                    }
                    // Compensate for widescreen aspect ratio so horizontal & vertical speeds feel balanced.
                    let aspect = (self.view[2].max(1) as f32) / (self.view[3].max(1) as f32);
                    let step_x = dx * speed * dt_s;
                    let step_y = dy * speed * aspect.min(2.2) * dt_s;
                    self.cx = (self.cx + step_x).clamp(0.0, 1.0);
                    self.cy = (self.cy + step_y).clamp(0.0, 1.0);
                    self.visible = true;
                    self.last_activity = now;
                    if self.click_down {
                        let (tx, ty) = self.touch_xy(self.cx, self.cy);
                        out.push(encode_touch(self.car_now_us(now), PointerAction::ACTION_MOVED, tx, ty));
                    }
                }
            }
        }

        // 3. Auto-hide cursor when idle so full-screen video stays unobstructed and passthrough resumes.
        if self.visible
            && !self.click_down
            && !self.two_finger
            && !self.finger_down
            && self.dpad_held == 0
            && self.pending_up.is_none()
            && now.saturating_duration_since(self.last_activity) >= IDLE_HIDE
        {
            self.visible = false;
        }

        out
    }

    fn car_now_us(&self, now: Instant) -> u64 {
        match self.last_car_ts {
            Some((ts, at)) => ts.saturating_add(now.saturating_duration_since(at).as_micros() as u64),
            None => now_us(),
        }
    }

    fn flush_pending_up(&mut self, out: &mut Vec<Vec<u8>>) {
        if let Some((_, up_ts, tx, ty)) = self.pending_up.take() {
            out.push(encode_touch(up_ts, PointerAction::ACTION_UP, tx, ty));
        }
    }

    /// Returns a new cursor visual state if visibility, position, or pressed state changed since the last emission.
    pub fn take_cursor_update(&mut self) -> Option<CursorState> {
        let pressed = self.click_down || self.two_finger || self.pending_up.is_some();
        let qx = (self.cx * 2048.0).round() as i32;
        let qy = (self.cy * 2048.0).round() as i32;
        let key = (self.visible, qx, qy, pressed);
        if self.last_sent == Some(key) {
            return None;
        }
        self.last_sent = Some(key);
        Some(CursorState {
            visible: self.visible,
            x: self.cx,
            y: self.cy,
            pressed,
        })
    }

    fn handle_touchpad(
        &mut self,
        ev: &TouchEvent,
        ts: u64,
        now: Instant,
        out: &mut Vec<Vec<u8>>,
    ) {
        let action = ev.action();
        let count = ev.pointer_data.len();

        // Handle release cleanup even if a head unit sends ACTION_UP / ACTION_POINTER_UP with empty pointer_data.
        if self.two_finger
            && matches!(
                action,
                PointerAction::ACTION_POINTER_UP | PointerAction::ACTION_UP
            )
        {
            self.two_finger = false;
            self.finger_down = false;
            self.ignore_until_up = action == PointerAction::ACTION_POINTER_UP;
            let (tx, ty) = self.touch_xy(self.drag_x, self.drag_y);
            out.push(encode_touch(ts, PointerAction::ACTION_UP, tx, ty));
            return;
        }

        if action == PointerAction::ACTION_UP && count == 0 {
            self.finger_down = false;
            self.ignore_until_up = false;
            return;
        }

        let Some(p0) = ev.pointer_data.first() else {
            return;
        };

        // Auto-calibrate touchpad span if coordinates exceed declared dimensions.
        for p in &ev.pointer_data {
            if (p.x() as f32) > self.pad_size.0 {
                self.pad_size.0 = p.x() as f32;
            }
            if (p.y() as f32) > self.pad_size.1 {
                self.pad_size.1 = p.y() as f32;
            }
        }

        self.visible = true;
        self.last_activity = now;

        // Two-finger drag -> smooth scrolling on the car screen at the cursor position (skip if click_down already active).
        if count >= 2
            && !self.click_down
            && matches!(
                action,
                PointerAction::ACTION_POINTER_DOWN | PointerAction::ACTION_MOVED
            )
        {
            let p1 = &ev.pointer_data[1];
            let mx = (p0.x() as f32 + p1.x() as f32) * 0.5;
            let my = (p0.y() as f32 + p1.y() as f32) * 0.5;
            if !self.two_finger {
                self.flush_pending_up(out);
                self.two_finger = true;
                self.finger_down = false;
                self.ignore_until_up = false;
                self.two_last_x = mx;
                self.two_last_y = my;
                self.drag_x = self.cx;
                self.drag_y = self.cy;
                let (tx, ty) = self.touch_xy(self.drag_x, self.drag_y);
                out.push(encode_touch(ts, PointerAction::ACTION_DOWN, tx, ty));
            } else {
                let dx = (mx - self.two_last_x) / self.pad_size.0.max(1.0);
                let dy = (my - self.two_last_y) / self.pad_size.1.max(1.0);
                self.two_last_x = mx;
                self.two_last_y = my;
                if dx.abs() < 0.45 && dy.abs() < 0.45 {
                    self.drag_x = (self.drag_x + dx * 1.25).clamp(0.0, 1.0);
                    self.drag_y = (self.drag_y + dy * 1.25).clamp(0.0, 1.0);
                    let (tx, ty) = self.touch_xy(self.drag_x, self.drag_y);
                    out.push(encode_touch(ts, PointerAction::ACTION_MOVED, tx, ty));
                }
            }
            return;
        }

        // Ignore leftover 1-finger movement/release after ending a 2-finger drag until all fingers lift.
        if self.ignore_until_up {
            if action == PointerAction::ACTION_UP {
                self.ignore_until_up = false;
            }
            return;
        }

        let px = p0.x() as f32;
        let py = p0.y() as f32;

        match action {
            PointerAction::ACTION_DOWN => {
                self.two_finger = false;
                self.ignore_until_up = false;
                self.finger_down = true;
                self.last_x = px;
                self.last_y = py;
                self.down_at = now;
                self.moved = 0.0;
            }
            PointerAction::ACTION_MOVED => {
                if !self.finger_down {
                    self.finger_down = true;
                    self.last_x = px;
                    self.last_y = py;
                    self.down_at = now;
                    self.moved = 0.0;
                    return;
                }
                let dx = (px - self.last_x) / self.pad_size.0.max(1.0);
                let dy = (py - self.last_y) / self.pad_size.1.max(1.0);
                self.last_x = px;
                self.last_y = py;

                // Reject discontinuous jumps (e.g. palm rejection / pointer swap).
                if dx.abs() > 0.45 || dy.abs() > 0.45 {
                    return;
                }
                let dist = (dx * dx + dy * dy).sqrt();
                self.moved += dist;

                // Smooth acceleration curve: fine control for tiny slow moves, snappy full-screen flicks.
                let gain = 1.45 + (dist * 20.0).min(2.0);
                self.cx = (self.cx + dx * gain).clamp(0.0, 1.0);
                self.cy = (self.cy + dy * gain).clamp(0.0, 1.0);

                // If physically holding down touchpad click, drag/scrub at the moving cursor.
                if self.click_down {
                    let (tx, ty) = self.touch_xy(self.cx, self.cy);
                    out.push(encode_touch(ts, PointerAction::ACTION_MOVED, tx, ty));
                }
            }
            PointerAction::ACTION_UP => {
                let was_tap = self.finger_down
                    && !self.click_down
                    && self.moved < TAP_MAX_TRAVEL
                    && now.saturating_duration_since(self.down_at) <= TAP_MAX_DURATION;
                self.finger_down = false;
                if was_tap {
                    self.flush_pending_up(out);
                    let (tx, ty) = self.touch_xy(self.cx, self.cy);
                    out.push(encode_touch(ts, PointerAction::ACTION_DOWN, tx, ty));
                    let up_ts = ts.saturating_add(TAP_RELEASE_DELAY.as_micros() as u64);
                    self.pending_up = Some((now + TAP_RELEASE_DELAY, up_ts, tx, ty));
                }
            }
            _ => {}
        }
    }

    fn handle_dpad_key(
        &mut self,
        bit: u8,
        down: bool,
        ts: u64,
        now: Instant,
        out: &mut Vec<Vec<u8>>,
    ) {
        self.visible = true;
        self.last_activity = now;
        if down {
            let was_idle = self.dpad_held == 0;
            self.dpad_held |= bit;
            if was_idle {
                self.dpad_hold_since = now;
                self.dpad_last_tick = now;
            }
            // Instant crisp step on press so quick single clicks feel snappy and precise.
            let step_x = 0.024f32;
            let step_y = 0.036f32;
            match bit {
                DPAD_LEFT => self.cx = (self.cx - step_x).clamp(0.0, 1.0),
                DPAD_RIGHT => self.cx = (self.cx + step_x).clamp(0.0, 1.0),
                DPAD_UP => self.cy = (self.cy - step_y).clamp(0.0, 1.0),
                DPAD_DOWN => self.cy = (self.cy + step_y).clamp(0.0, 1.0),
                _ => {}
            }
            if self.click_down {
                let (tx, ty) = self.touch_xy(self.cx, self.cy);
                out.push(encode_touch(ts, PointerAction::ACTION_MOVED, tx, ty));
            }
        } else {
            self.dpad_held &= !bit;
        }
    }

    /// Maps normalized visible viewport coordinates [0.0..1.0] directly to Android Auto TouchScreen coordinates.
    fn touch_xy(&self, nx: f32, ny: f32) -> (u32, u32) {
        let (tw, th) = (self.ts_size.0.max(1), self.ts_size.1.max(1));
        let tx = (nx.clamp(0.0, 1.0) * (tw - 1) as f32).round() as u32;
        let ty = (ny.clamp(0.0, 1.0) * (th - 1) as f32).round() as u32;
        (tx, ty)
    }
}

fn dpad_bit(code: u32) -> Option<u8> {
    if code == KeyCode::KEYCODE_DPAD_UP as u32 {
        Some(DPAD_UP)
    } else if code == KeyCode::KEYCODE_DPAD_DOWN as u32 {
        Some(DPAD_DOWN)
    } else if code == KeyCode::KEYCODE_DPAD_LEFT as u32 {
        Some(DPAD_LEFT)
    } else if code == KeyCode::KEYCODE_DPAD_RIGHT as u32 {
        Some(DPAD_RIGHT)
    } else {
        None
    }
}

fn encode_touch(ts: u64, action: PointerAction, x: u32, y: u32) -> Vec<u8> {
    let mut ptr = Pointer::new();
    ptr.set_x(x);
    ptr.set_y(y);
    ptr.set_pointer_id(0);

    let mut te = TouchEvent::new();
    te.pointer_data.push(ptr);
    te.set_action_index(0);
    te.set_action(action);

    let mut r = InputReport::new();
    r.set_timestamp(ts);
    r.touch_event = protobuf::MessageField::some(te);

    let mut msg = INPUT_REPORT_ID.to_be_bytes().to_vec();
    let _ = r.write_to_vec(&mut msg);
    msg
}

fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

pub fn codec_res(r: VideoCodecResolutionType) -> (i32, i32) {
    match r {
        VideoCodecResolutionType::VIDEO_800x480 => (800, 480),
        VideoCodecResolutionType::VIDEO_1280x720 => (1280, 720),
        VideoCodecResolutionType::VIDEO_1920x1080 => (1920, 1080),
        VideoCodecResolutionType::VIDEO_2560x1440 => (2560, 1440),
        VideoCodecResolutionType::VIDEO_3840x2160 => (3840, 2160),
        VideoCodecResolutionType::VIDEO_720x1280 => (720, 1280),
        VideoCodecResolutionType::VIDEO_1080x1920 => (1080, 1920),
        VideoCodecResolutionType::VIDEO_1440x2560 => (1440, 2560),
        VideoCodecResolutionType::VIDEO_2160x3840 => (2160, 3840),
    }
}

fn log_input_report(r: &InputReport) {
    let mut parts = Vec::new();
    if let Some(te) = r.touch_event.as_ref() {
        let pts: Vec<String> = te
            .pointer_data
            .iter()
            .map(|p| format!("{}:({},{})", p.pointer_id(), p.x(), p.y()))
            .collect();
        parts.push(format!("touch={:?}[{}]", te.action(), pts.join(" ")));
    }
    if let Some(pe) = r.touchpad_event.as_ref() {
        let pts: Vec<String> = pe
            .pointer_data
            .iter()
            .map(|p| format!("{}:({},{})", p.pointer_id(), p.x(), p.y()))
            .collect();
        parts.push(format!("pad={:?}[{}]", pe.action(), pts.join(" ")));
    }
    if let Some(ke) = r.key_event.as_ref() {
        let ks: Vec<String> = ke
            .keys
            .iter()
            .map(|k| {
                format!(
                    "{}:{}",
                    k.keycode(),
                    if k.down() { "D" } else { "U" }
                )
            })
            .collect();
        parts.push(format!("keys=[{}]", ks.join(" ")));
    }
    if let Some(re) = r.relative_event.as_ref() {
        let rs: Vec<String> = re
            .data
            .iter()
            .map(|d| format!("{}:{:+}", d.keycode(), d.delta()))
            .collect();
        parts.push(format!("rel=[{}]", rs.join(" ")));
    }
    if let Some(ae) = r.absolute_event.as_ref() {
        let as_: Vec<String> = ae
            .data
            .iter()
            .map(|d| format!("{}:{}", d.keycode(), d.value()))
            .collect();
        parts.push(format!("abs=[{}]", as_.join(" ")));
    }
    if !parts.is_empty() {
        info!("input: {}", parts.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protos::input_source_service::TouchPad;
    use crate::protos::{DisplayType, Service, VideoConfiguration};

    fn make_sdr(with_touchpad: bool, with_touchscreen: bool) -> ServiceDiscoveryResponse {
        let mut sdr = ServiceDiscoveryResponse::new();

        let mut video = Service::new();
        video.set_id(3);
        let sink = video.media_sink_service.mut_or_insert_default();
        sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
        let mut vc = VideoConfiguration::new();
        vc.set_codec_resolution(VideoCodecResolutionType::VIDEO_1280x720);
        vc.set_height_margin(220);
        sink.video_configs.push(vc);
        sdr.services.push(video);

        let mut inp = Service::new();
        inp.set_id(1);
        let is = inp.input_source_service.mut_or_insert_default();
        is.set_display_id(0);
        is.keycodes_supported.push(KeyCode::KEYCODE_DPAD_UP as i32);
        is.keycodes_supported.push(KeyCode::KEYCODE_DPAD_CENTER as i32);
        if with_touchpad {
            let mut pad = TouchPad::new();
            pad.set_width(1000);
            pad.set_height(500);
            pad.set_ui_navigation(true);
            is.touchpad.push(pad);
        }
        if with_touchscreen {
            let mut ts = TouchScreen::new();
            ts.set_width(800);
            ts.set_height(480);
            is.touchscreen.push(ts);
        }
        sdr.services.push(inp);
        sdr
    }

    fn pad_msg(action: PointerAction, pts: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut te = TouchEvent::new();
        te.set_action(action);
        te.set_action_index(0);
        for &(id, x, y) in pts {
            let mut p = Pointer::new();
            p.set_pointer_id(id);
            p.set_x(x);
            p.set_y(y);
            te.pointer_data.push(p);
        }
        let mut r = InputReport::new();
        r.set_timestamp(1000);
        r.touchpad_event = protobuf::MessageField::some(te);
        let mut m = INPUT_REPORT_ID.to_be_bytes().to_vec();
        r.write_to_vec(&mut m).unwrap();
        m
    }

    fn key_msg(code: KeyCode, down: bool) -> Vec<u8> {
        let mut k = Key::new();
        k.set_keycode(code as u32);
        k.set_down(down);
        k.set_metastate(0);
        let mut r = InputReport::new();
        r.set_timestamp(2000);
        r.key_event.mut_or_insert_default().keys.push(k);
        let mut m = INPUT_REPORT_ID.to_be_bytes().to_vec();
        r.write_to_vec(&mut m).unwrap();
        m
    }

    #[test]
    fn sdr_injects_touchscreen_and_strips_touchpad() {
        let mut mouse = Mouse::new(true, false);
        let mut sdr = make_sdr(true, false);
        assert!(mouse.on_sdr(&mut sdr));
        assert_eq!(mouse.input_channel(), Some(1));
        let is = sdr.services[1].input_source_service.as_ref().unwrap();
        assert_eq!(is.touchscreen.len(), 1);
        assert_eq!(is.touchscreen[0].width(), 1280);
        assert_eq!(is.touchscreen[0].height(), 500);
        assert!(is.touchpad.is_empty());
        // TouchScreen spans the visible display area (1280x500 after 220px vertical margin).
        assert_eq!(mouse.touch_xy(0.5, 0.5), (640, 250));
        assert_eq!(mouse.touch_xy(0.0, 0.0), (0, 0));
        assert_eq!(mouse.touch_xy(1.0, 1.0), (1279, 499));
    }

    #[test]
    fn touchpad_move_and_tap_synthesizes_touch() {
        let mut mouse = Mouse::new(true, false);
        let mut sdr = make_sdr(true, false);
        mouse.on_sdr(&mut sdr);
        let t0 = Instant::now();

        // Swipe right/down on touchpad.
        let mut m1 = pad_msg(PointerAction::ACTION_DOWN, &[(0, 500, 250)]);
        assert!(matches!(mouse.on_car_input(&mut m1, false, t0), InputAction::Drop));
        let mut m2 = pad_msg(PointerAction::ACTION_MOVED, &[(0, 600, 300)]);
        assert!(matches!(mouse.on_car_input(&mut m2, false, t0 + Duration::from_millis(20)), InputAction::Drop));
        let cur = mouse.take_cursor_update().expect("cursor update");
        assert!(cur.visible);
        assert!(cur.x > 0.5 && cur.y > 0.5);
        let mut m3 = pad_msg(PointerAction::ACTION_UP, &[(0, 600, 300)]);
        assert!(matches!(mouse.on_car_input(&mut m3, false, t0 + Duration::from_millis(40)), InputAction::Drop));

        // Short tap -> emits ACTION_DOWN now, ACTION_UP after TAP_RELEASE_DELAY.
        let t1 = t0 + Duration::from_millis(200);
        let mut td = pad_msg(PointerAction::ACTION_DOWN, &[(0, 500, 250)]);
        assert!(matches!(mouse.on_car_input(&mut td, false, t1), InputAction::Drop));
        let mut tu = pad_msg(PointerAction::ACTION_UP, &[(0, 502, 251)]);
        match mouse.on_car_input(&mut tu, false, t1 + Duration::from_millis(50)) {
            InputAction::Replace(msgs) => {
                assert_eq!(msgs.len(), 1);
                let r = InputReport::parse_from_bytes(&msgs[0][2..]).unwrap();
                assert_eq!(r.touch_event.action(), PointerAction::ACTION_DOWN);
            }
            other => panic!("expected Replace, got {other:?}"),
        }
        let ups = mouse.poll(t1 + Duration::from_millis(100));
        assert_eq!(ups.len(), 1);
        let r = InputReport::parse_from_bytes(&ups[0][2..]).unwrap();
        assert_eq!(r.touch_event.action(), PointerAction::ACTION_UP);
    }

    #[test]
    fn center_click_and_drag_while_cursor_visible() {
        let mut mouse = Mouse::new(true, false);
        let mut sdr = make_sdr(true, false);
        mouse.on_sdr(&mut sdr);
        let t0 = Instant::now();

        // Wake cursor with touchpad touch.
        let mut m = pad_msg(PointerAction::ACTION_DOWN, &[(0, 500, 250)]);
        mouse.on_car_input(&mut m, false, t0);

        // Press DPAD_CENTER -> TouchEvent ACTION_DOWN.
        let mut kd = key_msg(KeyCode::KEYCODE_DPAD_CENTER, true);
        match mouse.on_car_input(&mut kd, false, t0 + Duration::from_millis(10)) {
            InputAction::Replace(msgs) => {
                let r = InputReport::parse_from_bytes(&msgs[0][2..]).unwrap();
                assert_eq!(r.touch_event.action(), PointerAction::ACTION_DOWN);
            }
            other => panic!("expected Replace, got {other:?}"),
        }

        // Slide touchpad while holding click -> TouchEvent ACTION_MOVED.
        let mut mv = pad_msg(PointerAction::ACTION_MOVED, &[(0, 550, 250)]);
        match mouse.on_car_input(&mut mv, false, t0 + Duration::from_millis(20)) {
            InputAction::Replace(msgs) => {
                let r = InputReport::parse_from_bytes(&msgs[0][2..]).unwrap();
                assert_eq!(r.touch_event.action(), PointerAction::ACTION_MOVED);
            }
            other => panic!("expected Replace, got {other:?}"),
        }

        // Release DPAD_CENTER after >= 28ms -> immediate TouchEvent ACTION_UP.
        let mut ku = key_msg(KeyCode::KEYCODE_DPAD_CENTER, false);
        match mouse.on_car_input(&mut ku, false, t0 + Duration::from_millis(50)) {
            InputAction::Replace(msgs) => {
                let r = InputReport::parse_from_bytes(&msgs[0][2..]).unwrap();
                assert_eq!(r.touch_event.action(), PointerAction::ACTION_UP);
            }
            other => panic!("expected Replace, got {other:?}"),
        }
    }

    #[test]
    fn dpad_mouse_nudge_glide_and_autohide() {
        let mut mouse = Mouse::new(false, true);
        let mut sdr = make_sdr(false, false);
        mouse.on_sdr(&mut sdr);
        let t0 = Instant::now();

        let mut right_d = key_msg(KeyCode::KEYCODE_DPAD_RIGHT, true);
        assert!(matches!(mouse.on_car_input(&mut right_d, false, t0), InputAction::Drop));
        let c1 = mouse.take_cursor_update().unwrap();
        assert!(c1.visible && c1.x > 0.5);

        // Hold past DPAD_HOLD_DELAY -> glides further right.
        mouse.poll(t0 + Duration::from_millis(200));
        let c2 = mouse.take_cursor_update().unwrap();
        assert!(c2.x > c1.x);

        let mut right_u = key_msg(KeyCode::KEYCODE_DPAD_RIGHT, false);
        assert!(matches!(
            mouse.on_car_input(&mut right_u, false, t0 + Duration::from_millis(220)),
            InputAction::Drop
        ));

        // Idle past IDLE_HIDE -> auto-hides.
        mouse.poll(t0 + Duration::from_millis(220) + IDLE_HIDE);
        let c3 = mouse.take_cursor_update().unwrap();
        assert!(!c3.visible);
    }

    #[test]
    fn two_finger_lift_does_not_fire_phantom_tap() {
        let mut mouse = Mouse::new(true, false);
        let mut sdr = make_sdr(true, false);
        mouse.on_sdr(&mut sdr);
        let t0 = Instant::now();

        let mut d1 = pad_msg(PointerAction::ACTION_DOWN, &[(0, 400, 250)]);
        assert!(matches!(mouse.on_car_input(&mut d1, false, t0), InputAction::Drop));
        let mut d2 = pad_msg(PointerAction::ACTION_POINTER_DOWN, &[(0, 400, 250), (1, 500, 250)]);
        assert!(matches!(
            mouse.on_car_input(&mut d2, false, t0 + Duration::from_millis(10)),
            InputAction::Replace(_)
        ));
        let mut mv = pad_msg(PointerAction::ACTION_MOVED, &[(0, 400, 300), (1, 500, 300)]);
        assert!(matches!(
            mouse.on_car_input(&mut mv, false, t0 + Duration::from_millis(20)),
            InputAction::Replace(_)
        ));
        // Second finger lifts first -> ends drag with ACTION_UP.
        let mut pu = pad_msg(PointerAction::ACTION_POINTER_UP, &[(0, 400, 300)]);
        assert!(matches!(
            mouse.on_car_input(&mut pu, false, t0 + Duration::from_millis(30)),
            InputAction::Replace(_)
        ));
        // Remaining first finger jiggles slightly and lifts -> MUST NOT trigger a phantom tap!
        let mut rem_mv = pad_msg(PointerAction::ACTION_MOVED, &[(0, 402, 301)]);
        assert!(matches!(
            mouse.on_car_input(&mut rem_mv, false, t0 + Duration::from_millis(40)),
            InputAction::Drop
        ));
        let mut rem_up = pad_msg(PointerAction::ACTION_UP, &[(0, 402, 301)]);
        assert!(matches!(
            mouse.on_car_input(&mut rem_up, false, t0 + Duration::from_millis(50)),
            InputAction::Drop
        ));
    }

    #[test]
    fn center_key_up_forwarded_if_down_was_not_intercepted() {
        let mut mouse = Mouse::new(true, false);
        let mut sdr = make_sdr(true, false);
        mouse.on_sdr(&mut sdr);
        let t0 = Instant::now();

        // Cursor hidden: key-down forwarded to AA.
        let mut kd = key_msg(KeyCode::KEYCODE_DPAD_CENTER, true);
        assert!(matches!(mouse.on_car_input(&mut kd, false, t0), InputAction::Forward));
        // Touchpad makes cursor visible before key-up.
        let mut pad = pad_msg(PointerAction::ACTION_DOWN, &[(0, 500, 250)]);
        mouse.on_car_input(&mut pad, false, t0 + Duration::from_millis(10));
        // Key-up must STILL be forwarded so AA does not get a stuck key-down!
        let mut ku = key_msg(KeyCode::KEYCODE_DPAD_CENTER, false);
        assert!(matches!(
            mouse.on_car_input(&mut ku, false, t0 + Duration::from_millis(20)),
            InputAction::Forward
        ));
    }

    #[test]
    fn roller_input_hides_cursor_when_dpad_mouse_off() {
        let mut mouse = Mouse::new(true, false);
        let mut sdr = make_sdr(true, false);
        mouse.on_sdr(&mut sdr);
        let t0 = Instant::now();

        // Touchpad makes cursor visible, then lifts.
        let mut down = pad_msg(PointerAction::ACTION_DOWN, &[(0, 100, 100)]);
        mouse.on_car_input(&mut down, false, t0);
        let mut mv = pad_msg(PointerAction::ACTION_MOVED, &[(0, 150, 100)]);
        mouse.on_car_input(&mut mv, false, t0 + Duration::from_millis(20));
        let mut up = pad_msg(PointerAction::ACTION_UP, &[(0, 0, 0)]);
        mouse.on_car_input(&mut up, false, t0 + Duration::from_millis(40));
        assert!(mouse.take_cursor_update().unwrap().visible);

        // Tilting the roller (DPAD_RIGHT) when dpad_mouse is OFF forwards to AA and immediately hides cursor.
        let mut right = key_msg(KeyCode::KEYCODE_DPAD_RIGHT, true);
        assert!(matches!(
            mouse.on_car_input(&mut right, false, t0 + Duration::from_millis(60)),
            InputAction::Forward
        ));
        assert!(!mouse.take_cursor_update().unwrap().visible);

        // Show cursor again via touchpad, then spin the rotary wheel (relative_event).
        let mut down2 = pad_msg(PointerAction::ACTION_DOWN, &[(0, 100, 100)]);
        mouse.on_car_input(&mut down2, false, t0 + Duration::from_millis(80));
        let mut mv2 = pad_msg(PointerAction::ACTION_MOVED, &[(0, 150, 100)]);
        mouse.on_car_input(&mut mv2, false, t0 + Duration::from_millis(100));
        let mut up2 = pad_msg(PointerAction::ACTION_UP, &[(0, 0, 0)]);
        mouse.on_car_input(&mut up2, false, t0 + Duration::from_millis(120));
        assert!(mouse.take_cursor_update().unwrap().visible);

        let mut report = InputReport::new();
        report.set_timestamp(2000);
        let mut re = crate::protos::RelativeEvent::new();
        let mut rd = crate::protos::relative_event::Rel::new();
        rd.set_keycode(KeyCode::KEYCODE_ROTARY_CONTROLLER as u32);
        rd.set_delta(1);
        re.data.push(rd);
        report.relative_event = protobuf::MessageField::some(re);
        let mut rel_msg = INPUT_REPORT_ID.to_be_bytes().to_vec();
        report.write_to_vec(&mut rel_msg).unwrap();

        assert!(matches!(
            mouse.on_car_input(&mut rel_msg, false, t0 + Duration::from_millis(140)),
            InputAction::Forward
        ));
        assert!(!mouse.take_cursor_update().unwrap().visible);
    }
}
