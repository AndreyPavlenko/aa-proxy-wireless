//! Navigation HUD: a navigation status (instrument cluster) channel the proxy declares to the phone on the car's behalf
//! (when the car has none), so that Android Auto streams turn-by-turn data to the proxy, which logs it. The channel is the
//! proxy's own: nothing on it reaches the car.
//! SPDX-License-Identifier: GPL-2.0-only

use crate::frame::{Header, FIRST, LAST};
use crate::protos::navigation_status::NavigationStatusEnum;
use crate::protos::navigation_status_service::InstrumentClusterType;
use crate::protos::ControlMessageType::*;
use crate::protos::NavigationStatusMessageId::*;
use crate::protos::*;
use crate::proxy::MAX_MSG;
use log::{info, warn};
use protobuf::{Enum, Message};
use std::collections::HashSet;

/// The shortest interval between navigation updates the phone is asked for.
const MIN_INTERVAL_MS: i32 = 500;

/// The navigation state collected from the channel: what a display of the hints needs; each change is logged.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NavState {
    /// Navigation is active (a route is being followed).
    active: bool,
    /// Next maneuver as `NavigationManeuver.NavigationType`, or a newer `androidx.car.app` `Maneuver.TYPE_*` number the
    /// proto does not name (43-50: roundabout enter/exit, ferries); 0 if unknown.
    maneuver: i32,
    /// Roundabout exit number; 0 if none.
    exit: i32,
    /// Roundabout exit angle in degrees, in the direction of travel (the *_WITH_ANGLE maneuvers); 0 if none.
    angle: i32,
    /// The maneuver's road; the cue when the phone names none.
    road: String,
    /// The phone's cue for the maneuver ("Toward DN2 E60 Șoseaua ..."), often the road plus where it leads; empty if none
    /// (only the newer API sends it).
    cue: String,
    /// The route is being recalculated (the phone's NavigationStatus REROUTING).
    rerouting: bool,
    /// Distance to the maneuver in meters; -1 if unknown.
    meters: i32,
    /// Seconds to the maneuver; -1 if unknown.
    seconds: i32,
    /// Distance as the phone displays it, without the unit ("300", "1.2"); empty if unknown.
    value: String,
    /// Unit of `value` as `NavigationDistance.DistanceUnits`.
    unit: i32,
    /// Turn image (PNG) rendered by the phone (only the deprecated API sends it); empty if none.
    image: Vec<u8>,
    /// Seconds to the destination; -1 if unknown (only the newer API sends it).
    arrival_seconds: i32,
    /// Arrival time as the phone formats it ("20:56"); empty if unknown.
    eta: String,
    /// The maneuver after the next one ("then"), as `maneuver`; 0 if none (only the newer API sends it).
    then: i32,
    /// Roundabout exit number of `then`; 0 if none.
    then_exit: i32,
    /// Lanes of the next maneuver, left to right: `NavigationLane.LaneDirection.Shape` bits (1 << shape)
    /// in the low 16 bits, the highlighted (recommended) ones shifted by 16; empty if none.
    lanes: Vec<i32>,
}

impl Default for NavState {
    /// Nothing known: no route, the -1 "unknown" values.
    fn default() -> Self {
        Self {
            active: false,
            maneuver: 0,
            exit: 0,
            angle: 0,
            road: String::new(),
            cue: String::new(),
            rerouting: false,
            meters: -1,
            seconds: -1,
            value: String::new(),
            unit: 0,
            image: Vec::new(),
            arrival_seconds: -1,
            eta: String::new(),
            then: 0,
            then_exit: 0,
            lanes: Vec::new(),
        }
    }
}

impl NavState {
    /// One log line, without the image bytes and the street name.
    fn summary(&self) -> String {
        format!(
            "active={} maneuver={} exit={} angle={} meters={} seconds={} value={:?} unit={} image={}B arrival={}s eta={:?} then={} then_exit={} lanes={:x?} rerouting={} road={}ch cue={}ch",
            self.active,
            self.maneuver,
            self.exit,
            self.angle,
            self.meters,
            self.seconds,
            self.value,
            self.unit,
            self.image.len(),
            self.arrival_seconds,
            self.eta,
            self.then,
            self.then_exit,
            self.lanes,
            self.rerouting,
            self.road.chars().count(),
            self.cue.chars().count()
        )
    }
}

/// Adds the HUD's navigation status service to `sdr` unless the car declares one; returns its channel.
pub fn declare(sdr: &mut ServiceDiscoveryResponse) -> Option<u8> {
    if sdr
        .services
        .iter()
        .any(|s| s.navigation_status_service.is_some())
    {
        info!("nav: the car has its own navigation status service; HUD off");
        return None;
    }
    // After the car's highest id, in case it uses ids it did not declare (by fixed slots); else the first free one
    let used: Vec<i32> = sdr.services.iter().map(|s| s.id()).collect();
    let after = used
        .iter()
        .copied()
        .max()
        .map_or(1, |m| m.max(0).saturating_add(1));
    let ch = u8::try_from(after)
        .ok()
        .or_else(|| (1..=u8::MAX).find(|c| !used.contains(&i32::from(*c))))?;
    let mut s = Service::new();
    s.set_id(ch.into());
    let n = s.navigation_status_service.mut_or_insert_default();
    n.set_minimum_interval_ms(MIN_INTERVAL_MS);
    // ENUM, not IMAGE: ask for structured turn-by-turn (maneuver type, lanes, the next step) rather than a rendered image;
    // with IMAGE, Google Maps sends only one step and no lanes.
    n.set_type(InstrumentClusterType::ENUM);
    sdr.services.push(s);
    info!("nav: HUD navigation channel {ch} declared to the phone");
    Some(ch)
}

/// The maneuver type's number, kept also when the proto does not name it.
fn maneuver_type(m: &NavigationManeuver) -> i32 {
    m.type_.map_or(0, |t| t.value())
}

/// Turn event (deprecated API) -> `NavigationType`.
fn legacy_maneuver(e: &NavigationNextTurnEvent) -> i32 {
    use navigation_maneuver::NavigationType as T;
    use navigation_next_turn_event::NextTurnEnum as E;
    use navigation_next_turn_event::TurnSide as S;
    let left = e.turn_side() == S::LEFT;
    let right = e.turn_side() == S::RIGHT;
    let side = |l: T, r: T, none: T| {
        if left {
            l
        } else if right {
            r
        } else {
            none
        }
    };
    let t = match e.event() {
        E::UNKNOWN => T::UNKNOWN,
        E::DEPART => T::DEPART,
        E::NAME_CHANGE => T::NAME_CHANGE,
        E::SLIGHT_TURN => side(T::TURN_SLIGHT_LEFT, T::TURN_SLIGHT_RIGHT, T::STRAIGHT),
        E::TURN => side(T::TURN_NORMAL_LEFT, T::TURN_NORMAL_RIGHT, T::STRAIGHT),
        E::SHARP_TURN => side(T::TURN_SHARP_LEFT, T::TURN_SHARP_RIGHT, T::STRAIGHT),
        E::U_TURN => side(T::U_TURN_LEFT, T::U_TURN_RIGHT, T::U_TURN_LEFT),
        E::ON_RAMP => side(T::ON_RAMP_NORMAL_LEFT, T::ON_RAMP_NORMAL_RIGHT, T::STRAIGHT),
        E::OFF_RAMP => side(
            T::OFF_RAMP_NORMAL_LEFT,
            T::OFF_RAMP_NORMAL_RIGHT,
            T::STRAIGHT,
        ),
        E::FORK => side(T::FORK_LEFT, T::FORK_RIGHT, T::STRAIGHT),
        E::MERGE => side(T::MERGE_LEFT, T::MERGE_RIGHT, T::MERGE_SIDE_UNSPECIFIED),
        E::ROUNDABOUT_ENTER => T::ROUNDABOUT_ENTER,
        E::ROUNDABOUT_EXIT => T::ROUNDABOUT_EXIT,
        // Turn side is the traffic side here: RIGHT for right-hand traffic (counterclockwise), whatever the exit,
        // as Google Maps sent it on a drive in right-hand traffic; LEFT for left-hand traffic (clockwise).
        E::ROUNDABOUT_ENTER_AND_EXIT => side(
            T::ROUNDABOUT_ENTER_AND_EXIT_CW,
            T::ROUNDABOUT_ENTER_AND_EXIT_CCW,
            T::ROUNDABOUT_ENTER_AND_EXIT_CCW,
        ),
        E::STRAIGHT => T::STRAIGHT,
        E::FERRY_BOAT => T::FERRY_BOAT,
        E::FERRY_TRAIN => T::FERRY_TRAIN,
        E::DESTINATION => side(T::DESTINATION_LEFT, T::DESTINATION_RIGHT, T::DESTINATION),
    };
    t.value()
}

/// Legacy distance units share values with `NavigationDistance.DistanceUnits`.
fn legacy_value(e3: i32, unit: i32) -> String {
    use navigation_distance::DistanceUnits as U;
    let v = f64::from(e3) / 1000.0;
    match U::from_i32(unit) {
        Some(U::KILOMETERS_P1 | U::MILES_P1) => format!("{v:.1}"),
        _ => format!("{v:.0}"),
    }
}

/// The phone side of the HUD channel.
#[derive(Default)]
pub struct Nav {
    ch: Option<u8>,
    asm: Option<Vec<u8>>,
    state: NavState,
    /// Message ids already reported as unhandled or unparsed, to log each once.
    reported: HashSet<u16>,
}

impl Nav {
    pub fn channel(&self) -> Option<u8> {
        self.ch
    }

    pub fn set_channel(&mut self, ch: Option<u8>) {
        self.ch = ch;
    }

    /// One phone->car frame on the HUD channel (never relayed). Returns a reply message for the phone.
    /// A message that cannot be used (oversized, garbled, a continuation without its first frame) is dropped: the channel
    /// is the proxy's own, not worth the session.
    pub fn phone(&mut self, h: Header, plain: &[u8]) -> Option<Vec<u8>> {
        if h.flags & FIRST != 0 {
            self.asm = Some(Vec::new());
        }
        let msg = self.asm.as_mut()?;
        msg.extend_from_slice(plain);
        if msg.len() > MAX_MSG {
            warn!("nav: a message over {MAX_MSG} bytes dropped");
            self.asm = None;
            return None;
        }
        if h.flags & LAST == 0 {
            return None;
        }
        let msg = self.asm.take()?;
        self.message(&msg)
    }

    fn message(&mut self, msg: &[u8]) -> Option<Vec<u8>> {
        let id = u16::from_be_bytes(*msg.first_chunk()?);
        let body = &msg[2..];
        let reported = &mut self.reported;
        let s = &mut self.state;
        let before = s.clone();
        match id {
            x if x == MESSAGE_CHANNEL_OPEN_REQUEST as u16 => {
                info!("nav: phone opened the HUD channel");
                let mut r = ChannelOpenResponse::new();
                r.set_status(MessageStatus::STATUS_SUCCESS);
                let mut out = (MESSAGE_CHANNEL_OPEN_RESPONSE as u16)
                    .to_be_bytes()
                    .to_vec();
                r.write_to_vec(&mut out).ok()?;
                return Some(out);
            }
            x if x == INSTRUMENT_CLUSTER_START as u16 => info!("nav: HUD start"),
            x if x == INSTRUMENT_CLUSTER_STOP as u16 => {
                info!("nav: HUD stop");
                *s = NavState::default();
            }
            x if x == INSTRUMENT_CLUSTER_NAVIGATION_STATUS as u16 => {
                if let Some(m) = parse::<NavigationStatus>(id, body, reported) {
                    s.rerouting = m.status() == NavigationStatusEnum::REROUTING;
                    s.active = m.status() == NavigationStatusEnum::ACTIVE || s.rerouting;
                    if !s.active {
                        *s = NavState::default();
                    }
                }
            }
            x if x == INSTRUMENT_CLUSTER_NAVIGATION_TURN_EVENT as u16 => {
                if let Some(m) = parse::<NavigationNextTurnEvent>(id, body, reported) {
                    s.active = true;
                    s.maneuver = legacy_maneuver(&m);
                    s.exit = m.turn_number();
                    s.road = m.road().to_owned();
                    s.image = m.image().to_vec();
                }
            }
            x if x == INSTRUMENT_CLUSTER_NAVIGATION_DISTANCE_EVENT as u16 => {
                if let Some(m) = parse::<NavigationNextTurnDistanceEvent>(id, body, reported) {
                    s.active = true;
                    s.meters = m.distance_meters();
                    s.seconds = m.time_to_turn_seconds();
                    s.unit = m.display_distance_unit().value();
                    s.value = if m.has_display_distance_e3() {
                        legacy_value(m.display_distance_e3(), s.unit)
                    } else {
                        String::new()
                    };
                }
            }
            x if x == INSTRUMENT_CLUSTER_NAVIGATION_STATE as u16 => {
                if let Some(m) = parse::<NavigationState>(id, body, reported) {
                    if let Some(step) = m.steps.first() {
                        s.active = true;
                        s.maneuver = maneuver_type(&step.maneuver);
                        s.exit = step.maneuver.roundabout_exit_number();
                        s.angle = step.maneuver.roundabout_exit_angle();
                        s.road = step.road.name().to_owned();
                        s.cue = step.cue.alternate_text.first().cloned().unwrap_or_default();
                        if s.road.is_empty() {
                            s.road = s.cue.clone();
                        }
                        s.lanes = step
                            .lanes
                            .iter()
                            .map(|l| {
                                l.lane_directions.iter().fold(0, |acc, d| {
                                    let bit = 1 << (d.shape().value() & 15);
                                    acc | bit | if d.is_highlighted() { bit << 16 } else { 0 }
                                })
                            })
                            .collect();
                        let next = m.steps.get(1);
                        s.then = next.map_or(0, |n| maneuver_type(&n.maneuver));
                        s.then_exit = next.map_or(0, |n| n.maneuver.roundabout_exit_number());
                    }
                }
            }
            x if x == INSTRUMENT_CLUSTER_NAVIGATION_CURRENT_POSITION as u16 => {
                if let Some(m) = parse::<NavigationCurrentPosition>(id, body, reported) {
                    if let Some(d) = m.step_distance.as_ref() {
                        s.active = true;
                        s.meters = if d.distance.has_meters() {
                            d.distance.meters()
                        } else {
                            -1
                        };
                        s.seconds = if d.has_time_to_step_seconds() {
                            d.time_to_step_seconds().try_into().unwrap_or(-1)
                        } else {
                            -1
                        };
                        s.value = d.distance.display_value().to_owned();
                        s.unit = d.distance.display_units().value();
                    }
                    if let Some(d) = m.destination_distances.first() {
                        s.arrival_seconds = if d.has_time_to_arrival_seconds() {
                            d.time_to_arrival_seconds().try_into().unwrap_or(-1)
                        } else {
                            -1
                        };
                        s.eta = d.estimated_time_at_arrival().to_owned();
                    }
                }
            }
            x => {
                if reported.insert(x) {
                    warn!("nav: unhandled message {x:#06x}, {} bytes", body.len());
                }
            }
        }
        if *s != before {
            info!("nav: {}", s.summary());
        }
        None
    }
}

/// `M` from a message body; a failure is logged once per message id.
fn parse<M: Message>(id: u16, body: &[u8], reported: &mut HashSet<u16>) -> Option<M> {
    match M::parse_from_bytes(body) {
        Ok(m) => Some(m),
        Err(e) => {
            if reported.insert(id) {
                warn!("nav: message {id:#06x} not parsed: {e}");
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{CONTROL, ENCRYPTED};
    use protobuf::EnumOrUnknown;

    fn frame(msg: &[u8]) -> (Header, Vec<u8>) {
        let h = Header {
            ch: 9,
            flags: ENCRYPTED | FIRST | LAST,
            total: 0,
            hlen: 4,
            len: msg.len(),
        };
        (h, msg.to_vec())
    }

    fn msg(id: u16, m: &impl Message) -> Vec<u8> {
        let mut v = id.to_be_bytes().to_vec();
        m.write_to_vec(&mut v).unwrap();
        v
    }

    /// One whole message from the phone.
    fn send(nav: &mut Nav, id: u16, m: &impl Message) -> Option<Vec<u8>> {
        let (h, p) = frame(&msg(id, m));
        nav.phone(h, &p)
    }

    /// After the car's highest service id (it may use ids it does not declare), else on the first free one.
    #[test]
    fn declared_once_on_a_free_channel() {
        let mut full = ServiceDiscoveryResponse::new();
        for id in [1, 255] {
            let mut s = Service::new();
            s.set_id(id);
            full.services.push(s);
        }
        assert_eq!(declare(&mut full), Some(2));
        let mut sdr = ServiceDiscoveryResponse::new();
        for id in [1, 2, 4] {
            let mut s = Service::new();
            s.set_id(id);
            sdr.services.push(s);
        }
        assert_eq!(declare(&mut sdr), Some(5));
        let n = sdr
            .services
            .last()
            .unwrap()
            .navigation_status_service
            .as_ref()
            .unwrap();
        assert_eq!(n.type_(), InstrumentClusterType::ENUM);
        // The car's own (or an already added) service: left alone
        assert_eq!(declare(&mut sdr), None);
        assert_eq!(sdr.services.len(), 4);
    }

    /// Garbage ids never give the control channel 0 or overflow.
    #[test]
    fn odd_car_ids() {
        for ids in [[-5, -1], [1, i32::MAX]] {
            let mut sdr = ServiceDiscoveryResponse::new();
            for id in ids {
                let mut s = Service::new();
                s.set_id(id);
                sdr.services.push(s);
            }
            let ch = declare(&mut sdr).unwrap();
            assert!(ch > 0 && !ids.contains(&i32::from(ch)));
        }
    }

    #[test]
    fn channel_open_is_answered() {
        let mut nav = Nav::default();
        let mut req = ChannelOpenRequest::new();
        req.set_priority(0);
        req.set_service_id(9);
        // In two frames, as a control message
        let m = msg(MESSAGE_CHANNEL_OPEN_REQUEST as u16, &req);
        let (mut h, _) = frame(&m);
        h.flags = ENCRYPTED | CONTROL | FIRST;
        assert!(nav.phone(h, &m[..3]).is_none());
        h.flags = ENCRYPTED | CONTROL | LAST;
        let r = nav.phone(h, &m[3..]).unwrap();
        assert_eq!(
            u16::from_be_bytes([r[0], r[1]]),
            MESSAGE_CHANNEL_OPEN_RESPONSE as u16
        );
        let resp = ChannelOpenResponse::parse_from_bytes(&r[2..]).unwrap();
        assert_eq!(resp.status(), MessageStatus::STATUS_SUCCESS);
        assert_eq!(nav.state, NavState::default());
    }

    /// An oversized message is dropped up to the next one, and unknown or garbled ones are skipped.
    #[test]
    fn bad_messages_are_dropped() {
        let mut nav = Nav::default();
        let (mut h, _) = frame(&[]);
        h.flags = ENCRYPTED | FIRST;
        assert!(nav.phone(h, &vec![0; MAX_MSG]).is_none());
        h.flags = ENCRYPTED;
        assert!(nav.phone(h, &[0; 16]).is_none());
        h.flags = ENCRYPTED | LAST;
        assert!(nav.phone(h, &[0; 16]).is_none());
        for m in [&b"\x80\x08"[..], b"\x80\x03\xff\xff", b"\x80"] {
            let (h, p) = frame(m);
            assert!(nav.phone(h, &p).is_none());
        }
        assert_eq!(nav.state, NavState::default());
        // Then a good one
        let mut st = NavigationStatus::new();
        st.set_status(NavigationStatusEnum::ACTIVE);
        send(&mut nav, INSTRUMENT_CLUSTER_NAVIGATION_STATUS as u16, &st);
        let s = &nav.state;
        assert!(s.active);
        // Unknown until the phone says
        assert_eq!((s.meters, s.seconds, s.arrival_seconds), (-1, -1, -1));
    }

    /// Roundabout turn side is the traffic side: RIGHT (as sent in right-hand traffic) is counterclockwise.
    #[test]
    fn legacy_roundabout_direction() {
        use navigation_maneuver::NavigationType as T;
        use navigation_next_turn_event::{NextTurnEnum, TurnSide};
        let mut t = NavigationNextTurnEvent::new();
        t.set_event(NextTurnEnum::ROUNDABOUT_ENTER_AND_EXIT);
        for (side, want) in [
            (TurnSide::RIGHT, T::ROUNDABOUT_ENTER_AND_EXIT_CCW),
            (TurnSide::LEFT, T::ROUNDABOUT_ENTER_AND_EXIT_CW),
        ] {
            t.set_turn_side(side);
            assert_eq!(legacy_maneuver(&t), want.value());
        }
    }

    #[test]
    fn legacy_turn_and_distance() {
        let mut nav = Nav::default();
        let mut t = NavigationNextTurnEvent::new();
        t.set_road("Str. Valea Trandafirilor".into());
        t.set_turn_side(navigation_next_turn_event::TurnSide::LEFT);
        t.set_event(navigation_next_turn_event::NextTurnEnum::TURN);
        t.set_image(vec![0x89, b'P', b'N', b'G']);
        assert!(send(
            &mut nav,
            INSTRUMENT_CLUSTER_NAVIGATION_TURN_EVENT as u16,
            &t
        )
        .is_none());
        let mut d = NavigationNextTurnDistanceEvent::new();
        d.set_distance_meters(1234);
        d.set_time_to_turn_seconds(60);
        d.set_display_distance_e3(1200);
        d.set_display_distance_unit(
            navigation_next_turn_distance_event::DistanceUnits::KILOMETERS_P1,
        );
        send(
            &mut nav,
            INSTRUMENT_CLUSTER_NAVIGATION_DISTANCE_EVENT as u16,
            &d,
        );
        let s = &nav.state;
        assert!(s.active);
        assert_eq!(
            s.maneuver,
            navigation_maneuver::NavigationType::TURN_NORMAL_LEFT.value()
        );
        assert_eq!((s.meters, s.seconds, s.value.as_str()), (1234, 60, "1.2"));
        assert_eq!(s.road, "Str. Valea Trandafirilor");
        assert_eq!(s.image.len(), 4);
        // Navigation ends: the state clears
        let mut st = NavigationStatus::new();
        st.set_status(NavigationStatusEnum::INACTIVE);
        send(&mut nav, INSTRUMENT_CLUSTER_NAVIGATION_STATUS as u16, &st);
        assert_eq!(nav.state, NavState::default());
    }

    #[test]
    fn state_and_position() {
        let mut nav = Nav::default();
        let mut m = NavigationState::new();
        let mut step = NavigationStep::new();
        step.maneuver
            .mut_or_insert_default()
            .set_type(navigation_maneuver::NavigationType::ROUNDABOUT_ENTER_AND_EXIT_CCW);
        step.maneuver
            .mut_or_insert_default()
            .set_roundabout_exit_number(2);
        step.maneuver
            .mut_or_insert_default()
            .set_roundabout_exit_angle(90);
        step.cue
            .mut_or_insert_default()
            .alternate_text
            .push("Bd. Dacia".into());
        use navigation_lane::lane_direction::Shape;
        for dirs in [
            &[(Shape::NORMAL_LEFT, false)][..],
            &[(Shape::STRAIGHT, true), (Shape::SLIGHT_RIGHT, false)],
        ] {
            let mut lane = NavigationLane::new();
            for &(shape, hl) in dirs {
                let mut d = navigation_lane::LaneDirection::new();
                d.set_shape(shape);
                d.set_is_highlighted(hl);
                lane.lane_directions.push(d);
            }
            step.lanes.push(lane);
        }
        m.steps.push(step);
        let mut then = NavigationStep::new();
        then.maneuver
            .mut_or_insert_default()
            .set_type(navigation_maneuver::NavigationType::TURN_NORMAL_LEFT);
        m.steps.push(then);
        send(&mut nav, INSTRUMENT_CLUSTER_NAVIGATION_STATE as u16, &m);
        let mut pos = NavigationCurrentPosition::new();
        let d = pos.step_distance.mut_or_insert_default();
        d.set_time_to_step_seconds(16);
        let dist = d.distance.mut_or_insert_default();
        dist.set_meters(40);
        dist.set_display_value("40".into());
        dist.set_display_units(navigation_distance::DistanceUnits::METERS);
        let mut dest = NavigationDestinationDistance::new();
        dest.set_time_to_arrival_seconds(838);
        dest.set_estimated_time_at_arrival("20:57".into());
        pos.destination_distances.push(dest);
        send(
            &mut nav,
            INSTRUMENT_CLUSTER_NAVIGATION_CURRENT_POSITION as u16,
            &pos,
        );
        let s = &nav.state;
        assert_eq!(
            (s.exit, s.road.as_str(), s.meters, s.seconds),
            (2, "Bd. Dacia", 40, 16)
        );
        // No road name: the cue stands in for it, and is kept as is
        assert_eq!(s.cue, "Bd. Dacia");
        assert_eq!(s.angle, 90);
        assert_eq!(
            (s.value.as_str(), s.unit),
            ("40", navigation_distance::DistanceUnits::METERS.value())
        );
        assert_eq!((s.arrival_seconds, s.eta.as_str()), (838, "20:57"));
        assert_eq!(
            s.then,
            navigation_maneuver::NavigationType::TURN_NORMAL_LEFT.value()
        );
        // NORMAL_LEFT=4; STRAIGHT=1 (recommended) + SLIGHT_RIGHT=3
        assert_eq!(s.lanes, [1 << 4, (1 << 1) | (1 << 3) | (1 << 17)]);
    }

    /// Maneuver types past 42 (androidx.car.app numbering, unnamed in the proto) keep their number, not UNKNOWN.
    #[test]
    fn newer_maneuver_types() {
        let mut nav = Nav::default();
        let mut m = NavigationState::new();
        let mut step = NavigationStep::new();
        // ROUNDABOUT_EXIT_CCW
        step.maneuver.mut_or_insert_default().type_ = Some(EnumOrUnknown::from_i32(46));
        m.steps.push(step);
        send(&mut nav, INSTRUMENT_CLUSTER_NAVIGATION_STATE as u16, &m);
        assert_eq!(nav.state.maneuver, 46);
    }

    #[test]
    fn rerouting() {
        let mut nav = Nav::default();
        let mut st = NavigationStatus::new();
        st.set_status(NavigationStatusEnum::REROUTING);
        send(&mut nav, INSTRUMENT_CLUSTER_NAVIGATION_STATUS as u16, &st);
        assert!(nav.state.active && nav.state.rerouting);
        st.set_status(NavigationStatusEnum::ACTIVE);
        send(&mut nav, INSTRUMENT_CLUSTER_NAVIGATION_STATUS as u16, &st);
        assert!(nav.state.active && !nav.state.rerouting);
    }

    #[test]
    fn multi_frame_message() {
        let mut nav = Nav::default();
        let mut t = NavigationNextTurnEvent::new();
        t.set_road("X".into());
        t.set_image(vec![7; 20_000]);
        let m = msg(INSTRUMENT_CLUSTER_NAVIGATION_TURN_EVENT as u16, &t);
        let (a, b) = m.split_at(10_000);
        let h = |flags| Header {
            ch: 9,
            flags,
            total: m.len() as u32,
            hlen: 8,
            len: 0,
        };
        assert!(nav.phone(h(ENCRYPTED | FIRST), a).is_none());
        assert!(!nav.state.active);
        nav.phone(h(ENCRYPTED | LAST), b);
        assert_eq!(nav.state.image.len(), 20_000);
    }
}
