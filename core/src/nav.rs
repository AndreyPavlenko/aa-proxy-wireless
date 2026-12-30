//! Navigation status (instrument cluster) channel, on which Android Auto streams turn-by-turn data. If the car has none,
//! the proxy declares one to the phone on the car's behalf: nothing on it reaches the car, the core terminates it (opening,
//! reassembly, closing). The car's own channel is only listened to: everything on it is relayed as is. Either way each
//! navigation message is handed, unparsed, to the app ([`NavSink`]), which owns the navigation state.
//! SPDX-License-Identifier: GPL-2.0-only

use crate::frame::{Header, FIRST, LAST, MASK};
use crate::nav_events::NavigationStatusMessageId::*;
use crate::protos::navigation_status_service::InstrumentClusterType;
use crate::protos::ControlMessageType::*;
use crate::protos::*;
use crate::proxy::MAX_MSG;
use log::{info, warn};
use protobuf::Message;
use std::collections::HashSet;

/// The shortest interval between navigation updates the phone is asked for.
const MIN_INTERVAL_MS: i32 = 500;

/// The message id the app gets with no body: reset the navigation state now (the channel closed, or delivery failed).
pub const RESET: u16 = INSTRUMENT_CLUSTER_STOP as u16;

/// The app's side: takes one complete navigation message, `body` without the 2-byte id, valid only during the call;
/// `body` None only with [`RESET`]. False if the message could not be delivered.
pub trait NavSink: Send {
    fn nav(&mut self, id: u16, body: Option<&[u8]>) -> bool;
}

/// Navigation messages the app is given; others are dropped before anything is copied.
fn supported(id: u16) -> bool {
    (INSTRUMENT_CLUSTER_STOP as u16..=INSTRUMENT_CLUSTER_NAVIGATION_CURRENT_POSITION as u16)
        .contains(&id)
}

/// The navigation status channel of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    /// Declared by the proxy, which answers the phone on it.
    Proxy(u8),
    /// The car's own: relayed as is, only listened to.
    Car(u8),
}

/// The car's navigation status channel, else one added to `sdr`. `sdr` is unchanged unless [`Channel::Proxy`] is returned.
pub fn declare(sdr: &mut ServiceDiscoveryResponse) -> Option<Channel> {
    if let Some(s) = sdr
        .services
        .iter()
        .find(|s| s.navigation_status_service.is_some())
    {
        let ch = u8::try_from(s.id()).ok().filter(|&c| c != 0)?;
        info!("nav: listening to the car's own navigation status channel {ch}");
        return Some(Channel::Car(ch));
    }
    // After the car's highest id, in case it uses ids it did not declare (by fixed slots); else the first free one
    let used: Vec<i32> = sdr.services.iter().map(|s| s.id()).collect();
    let after = used
        .iter()
        .copied()
        .max()
        .map_or(1, |m| m.max(0).saturating_add(1));
    let Some(ch) = u8::try_from(after)
        .ok()
        .or_else(|| (1..=u8::MAX).find(|c| !used.contains(&i32::from(*c))))
    else {
        warn!("nav: no free channel id; none declared");
        return None;
    };
    let mut s = Service::new();
    s.set_id(ch.into());
    let n = s.navigation_status_service.mut_or_insert_default();
    n.set_minimum_interval_ms(MIN_INTERVAL_MS);
    // ENUM, not IMAGE: ask for structured turn-by-turn (maneuver type, lanes, the next step) rather than a rendered image;
    // with IMAGE, Google Maps sends only one step and no lanes.
    n.set_type(InstrumentClusterType::ENUM);
    sdr.services.push(s);
    info!("nav: navigation status channel {ch} declared to the phone");
    Some(Channel::Proxy(ch))
}

/// A message arriving in several frames.
struct Partial {
    /// Flags of its first frame (control, encryption), for the reply.
    flags: u8,
    /// Declared length.
    total: usize,
    buf: Vec<u8>,
}

/// The phone side of the navigation status channel.
pub struct Nav {
    ch: Option<Channel>,
    /// None without a receiver in the app, or once delivery to it failed: the channel is still consumed.
    sink: Option<Box<dyn NavSink>>,
    partial: Option<Partial>,
    /// Message ids already reported as unhandled, to log each once.
    reported: HashSet<u16>,
    /// Kinds of dropped messages already reported, to log each once: a misbehaving phone cannot flood the log.
    dropped: HashSet<&'static str>,
}

impl Nav {
    pub fn new(sink: Option<Box<dyn NavSink>>) -> Self {
        Self {
            ch: None,
            sink,
            partial: None,
            reported: HashSet::new(),
            dropped: HashSet::new(),
        }
    }

    /// The app can take navigation messages, so the channel may be declared.
    pub fn available(&self) -> bool {
        self.sink.is_some()
    }

    pub fn channel(&self) -> Option<Channel> {
        self.ch
    }

    pub fn set_channel(&mut self, ch: Option<Channel>) {
        self.ch = ch;
    }

    /// The phone restarted: what it said so far no longer holds.
    pub fn restart(&mut self) {
        self.partial = None;
        if self.ch.is_some() {
            self.deliver(RESET, None);
        }
    }

    /// One phone->car frame on the channel. Returns a reply for the phone, only on the proxy's own channel: its frame flags
    /// and message. A message that cannot be used (oversized, truncated, a continuation without its first frame) is dropped
    /// up to the next first frame: navigation data is not worth the session.
    pub fn phone(&mut self, h: Header, plain: &[u8]) -> Option<(u8, Vec<u8>)> {
        if h.flags & FIRST != 0 {
            if self.partial.take().is_some() {
                self.dropped("incomplete");
            }
            if h.flags & LAST != 0 {
                // The usual case: one frame, used in place
                return self.message(plain, h.flags);
            }
            let total = h.total as usize;
            if total == 0 || total > MAX_MSG || plain.len() > total {
                self.dropped("bad length");
                return None;
            }
            let mut buf = Vec::with_capacity(total);
            buf.extend_from_slice(plain);
            self.partial = Some(Partial {
                flags: h.flags,
                total,
                buf,
            });
            return None;
        }
        let Some(p) = self.partial.as_mut() else {
            self.dropped("orphaned");
            return None;
        };
        if p.buf.len() + plain.len() > p.total {
            self.partial = None;
            self.dropped("overlong");
            return None;
        }
        p.buf.extend_from_slice(plain);
        if h.flags & LAST == 0 {
            return None;
        }
        let p = self.partial.take()?;
        if p.buf.len() != p.total {
            self.dropped("truncated");
            return None;
        }
        self.message(&p.buf, p.flags)
    }

    fn message(&mut self, msg: &[u8], flags: u8) -> Option<(u8, Vec<u8>)> {
        let (id, body) = msg.split_first_chunk::<2>()?;
        let id = u16::from_be_bytes(*id);
        match id {
            x if x == MESSAGE_CHANNEL_OPEN_REQUEST as u16 => {
                // The car answers on its own
                let Some(Channel::Proxy(ch)) = self.ch else {
                    return None;
                };
                let ok = ChannelOpenRequest::parse_from_bytes(body)
                    .is_ok_and(|r| r.service_id() == i32::from(ch));
                let status = if ok {
                    info!("nav: phone opened the channel");
                    MessageStatus::STATUS_SUCCESS
                } else {
                    warn!("nav: bad channel open request refused");
                    MessageStatus::STATUS_INVALID_SERVICE
                };
                let mut r = ChannelOpenResponse::new();
                r.set_status(status);
                let mut out = (MESSAGE_CHANNEL_OPEN_RESPONSE as u16)
                    .to_be_bytes()
                    .to_vec();
                r.write_to_vec(&mut out).ok()?;
                // One frame, the request's control and encryption flags kept
                return Some(((flags & !MASK) | FIRST | LAST, out));
            }
            x if x == MESSAGE_CHANNEL_CLOSE_NOTIFICATION as u16 => {
                info!("nav: phone closed the channel");
                self.deliver(RESET, None);
            }
            x if supported(x) => self.deliver(x, Some(body)),
            x => {
                if self.reported.insert(x) {
                    warn!("nav: unhandled message {x:#06x}, {} bytes", body.len());
                }
            }
        }
        None
    }

    fn dropped(&mut self, what: &'static str) {
        if self.dropped.insert(what) {
            warn!("nav: a message dropped: {what} (logged once a session)");
        }
    }

    /// Hands a message to the app. On failure, one reset without data, then nothing more this session; the channel is
    /// still consumed.
    fn deliver(&mut self, id: u16, body: Option<&[u8]>) {
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        if sink.nav(id, body) {
            return;
        }
        warn!(
            "nav: message {id:#06x} not delivered to the app; no more navigation data this session"
        );
        if body.is_some() {
            sink.nav(RESET, None);
        }
        self.sink = None;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::frame::{CONTROL, ENCRYPTED};
    use std::sync::{Arc, Mutex};

    /// What the app was given.
    pub type Log = Arc<Mutex<Vec<(u16, Option<Vec<u8>>)>>>;

    /// A sink recording the messages; refuses from the `fail_at`-th call on.
    struct Recorder {
        log: Log,
        fail_at: usize,
    }

    impl NavSink for Recorder {
        fn nav(&mut self, id: u16, body: Option<&[u8]>) -> bool {
            let mut log = self.log.lock().unwrap();
            log.push((id, body.map(<[u8]>::to_vec)));
            log.len() < self.fail_at
        }
    }

    pub fn recorder(fail_at: usize) -> (Box<dyn NavSink>, Log) {
        let log = Log::default();
        (
            Box::new(Recorder {
                log: log.clone(),
                fail_at,
            }),
            log,
        )
    }

    const CH: u8 = 9;
    const STATUS: u16 = INSTRUMENT_CLUSTER_NAVIGATION_STATUS as u16;

    fn nav() -> (Nav, Log) {
        let (sink, log) = recorder(usize::MAX);
        let mut nav = Nav::new(Some(sink));
        nav.set_channel(Some(Channel::Proxy(CH)));
        (nav, log)
    }

    fn h(flags: u8, total: usize) -> Header {
        Header {
            ch: CH,
            flags,
            total: total as u32,
            hlen: 4,
            len: 0,
        }
    }

    fn whole(nav: &mut Nav, msg: &[u8]) -> Option<(u8, Vec<u8>)> {
        nav.phone(h(ENCRYPTED | FIRST | LAST, 0), msg)
    }

    fn open_request(service: i32) -> Vec<u8> {
        let mut req = ChannelOpenRequest::new();
        req.set_priority(0);
        req.set_service_id(service);
        let mut m = (MESSAGE_CHANNEL_OPEN_REQUEST as u16).to_be_bytes().to_vec();
        req.write_to_vec(&mut m).unwrap();
        m
    }

    fn open_status(r: &[u8]) -> MessageStatus {
        assert_eq!(
            u16::from_be_bytes([r[0], r[1]]),
            MESSAGE_CHANNEL_OPEN_RESPONSE as u16
        );
        ChannelOpenResponse::parse_from_bytes(&r[2..])
            .unwrap()
            .status()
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
        assert_eq!(declare(&mut full), Some(Channel::Proxy(2)));
        let mut sdr = ServiceDiscoveryResponse::new();
        for id in [1, 2, 4] {
            let mut s = Service::new();
            s.set_id(id);
            sdr.services.push(s);
        }
        assert_eq!(declare(&mut sdr), Some(Channel::Proxy(5)));
        let n = sdr
            .services
            .last()
            .unwrap()
            .navigation_status_service
            .as_ref()
            .unwrap();
        assert_eq!(n.type_(), InstrumentClusterType::ENUM);
        assert_eq!(n.minimum_interval_ms(), MIN_INTERVAL_MS);
        // The car's own (or an already added) service: left alone, listened to if its id is a channel
        assert_eq!(declare(&mut sdr), Some(Channel::Car(5)));
        for id in [0, 256] {
            sdr.services.last_mut().unwrap().set_id(id);
            assert_eq!(declare(&mut sdr), None);
        }
        assert_eq!(sdr.services.len(), 4);
    }

    /// Garbage ids never give the control channel 0 or overflow; with every id taken, nothing is declared.
    #[test]
    fn odd_car_ids() {
        for ids in [[-5, -1], [1, i32::MAX]] {
            let mut sdr = ServiceDiscoveryResponse::new();
            for id in ids {
                let mut s = Service::new();
                s.set_id(id);
                sdr.services.push(s);
            }
            let Some(Channel::Proxy(ch)) = declare(&mut sdr) else {
                panic!()
            };
            assert!(ch > 0 && !ids.contains(&i32::from(ch)));
        }
        let mut sdr = ServiceDiscoveryResponse::new();
        for id in 1..=255 {
            let mut s = Service::new();
            s.set_id(id);
            sdr.services.push(s);
        }
        assert_eq!(declare(&mut sdr), None);
        assert_eq!(sdr.services.len(), 255);
    }

    /// The open request is answered in one frame with its control and encryption flags, even when split; a request for
    /// another service, or garbled, is refused. Nothing reaches the app.
    #[test]
    fn channel_open() {
        let (mut nav, log) = nav();
        let m = open_request(CH.into());
        assert!(nav
            .phone(h(ENCRYPTED | CONTROL | FIRST, m.len()), &m[..3])
            .is_none());
        let (flags, r) = nav.phone(h(ENCRYPTED | LAST, 0), &m[3..]).unwrap();
        assert_eq!(flags, ENCRYPTED | CONTROL | FIRST | LAST);
        assert_eq!(open_status(&r), MessageStatus::STATUS_SUCCESS);
        for bad in [open_request(i32::from(CH) + 1), b"\x00\x07\xff".to_vec()] {
            let (_, r) = whole(&mut nav, &bad).unwrap();
            assert_eq!(open_status(&r), MessageStatus::STATUS_INVALID_SERVICE);
        }
        assert!(log.lock().unwrap().is_empty());
    }

    /// Navigation messages go to the app without their id; others stay here. The close notification resets, and the
    /// channel can be opened again at once.
    #[test]
    fn messages_close_and_reopen() {
        let (mut nav, log) = nav();
        assert!(whole(&mut nav, b"\x80\x03\x08\x01").is_none());
        // Start, energy forecast and an id of nothing: not given to the app
        whole(&mut nav, b"\x80\x01");
        whole(&mut nav, b"\x80\x08\x08\x01");
        whole(&mut nav, b"\x12\x34");
        // Empty body: kept apart from the reset
        whole(&mut nav, b"\x80\x03");
        whole(&mut nav, b"\x00\x09");
        let (_, r) = whole(&mut nav, &open_request(CH.into())).unwrap();
        assert_eq!(open_status(&r), MessageStatus::STATUS_SUCCESS);
        whole(&mut nav, b"\x80\x03\x08\x02");
        assert_eq!(
            *log.lock().unwrap(),
            [
                (STATUS, Some(vec![8, 1])),
                (STATUS, Some(vec![])),
                (RESET, None),
                (STATUS, Some(vec![8, 2]))
            ]
        );
    }

    /// A message in several frames is delivered once whole; oversized, truncated, overlong and orphaned ones are dropped,
    /// and the next whole message gets through.
    #[test]
    fn reassembly() {
        let (mut nav, log) = nav();
        let mut m = STATUS.to_be_bytes().to_vec();
        m.extend([7; 20_000]);
        let (a, b) = m.split_at(10_000);
        nav.phone(h(ENCRYPTED | FIRST, m.len()), a);
        nav.phone(h(ENCRYPTED | LAST, 0), b);
        // Declared over the cap, or zero
        nav.phone(h(ENCRYPTED | FIRST, MAX_MSG + 1), a);
        nav.phone(h(ENCRYPTED | LAST, 0), b);
        nav.phone(h(ENCRYPTED | FIRST, 0), a);
        nav.phone(h(ENCRYPTED | LAST, 0), b);
        // Truncated: LAST before the declared length
        nav.phone(h(ENCRYPTED | FIRST, m.len() + 1), a);
        nav.phone(h(ENCRYPTED | LAST, 0), b);
        // Longer than declared
        nav.phone(h(ENCRYPTED | FIRST, m.len() - 1), a);
        nav.phone(h(ENCRYPTED, 0), b);
        nav.phone(h(ENCRYPTED | LAST, 0), b"x");
        // Cut off by a new first frame, then an orphaned continuation
        nav.phone(h(ENCRYPTED | FIRST, m.len()), a);
        whole(&mut nav, b"\x80\x03\x08\x02");
        nav.phone(h(ENCRYPTED | LAST, 0), b);
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0], (STATUS, Some(m[2..].to_vec())));
        assert_eq!(log[1], (STATUS, Some(vec![8, 2])));
    }

    /// A refused delivery gets one reset, then the app gets nothing more while the channel is still answered.
    #[test]
    fn failed_delivery() {
        let (sink, log) = recorder(2);
        let mut nav = Nav::new(Some(sink));
        nav.set_channel(Some(Channel::Proxy(CH)));
        whole(&mut nav, b"\x80\x03\x08\x01");
        whole(&mut nav, b"\x80\x03\x08\x02");
        whole(&mut nav, b"\x80\x03\x08\x03");
        whole(&mut nav, b"\x00\x09");
        assert!(!nav.available());
        let (_, r) = whole(&mut nav, &open_request(CH.into())).unwrap();
        assert_eq!(open_status(&r), MessageStatus::STATUS_SUCCESS);
        assert_eq!(
            *log.lock().unwrap(),
            [
                (STATUS, Some(vec![8, 1])),
                (STATUS, Some(vec![8, 2])),
                (RESET, None)
            ]
        );
    }
}
