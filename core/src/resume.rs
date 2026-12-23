//! Puts a restarted Android Auto in the place of one that died, on the car's running session.
//! SPDX-License-Identifier: GPL-2.0-only

use crate::frame::{Header, CONTROL, ENCRYPTED, FIRST, LAST, MASK};
use crate::overlay::{Overlay, MAX_AU};
use crate::protos::ControlMessageType::*;
use crate::protos::MediaMessageId::{
    MEDIA_MESSAGE_MICROPHONE_REQUEST, MEDIA_MESSAGE_START, MEDIA_MESSAGE_STOP,
};
use crate::protos::{
    ChannelOpenResponse, MessageStatus, MicrophoneRequest, PingRequest, PingResponse,
    ServiceDiscoveryResponse,
};
use crate::proxy::{encode, message_id, open, put};
use crate::Result;
use log::info;
use protobuf::Message;
use rustls::Connection;
use std::collections::hash_map::{Entry, HashMap};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const AUTH: u16 = MESSAGE_AUTH_COMPLETE as u16;
const SDR_REQUEST: u16 = MESSAGE_SERVICE_DISCOVERY_REQUEST as u16;
const SDR: u16 = MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16;
const OPEN: u16 = MESSAGE_CHANNEL_OPEN_REQUEST as u16;
const OPENED: u16 = MESSAGE_CHANNEL_OPEN_RESPONSE as u16;
const CLOSE: u16 = MESSAGE_CHANNEL_CLOSE_NOTIFICATION as u16;
const PING: u16 = MESSAGE_PING_REQUEST as u16;
const PONG: u16 = MESSAGE_PING_RESPONSE as u16;
const BYE: u16 = MESSAGE_BYEBYE_REQUEST as u16;
const START: u16 = MEDIA_MESSAGE_START as u16;
const STOP: u16 = MEDIA_MESSAGE_STOP as u16;
const MIC: u16 = MEDIA_MESSAGE_MICROPHONE_REQUEST as u16;

/// An Android Auto that dies again sooner than this is not restarted once more on the same car session.
const MIN_INTERVAL: Duration = Duration::from_secs(30);

/// What becomes of a phone frame.
pub enum Phone {
    Relay,
    /// Not for the car.
    Drop,
    /// Answered in the car's name: frame flags without the kind, and the message.
    Answer(u8, Vec<u8>),
}

/// The phone after a restart.
struct Restart {
    at: Instant,
    /// Its ServiceDiscoveryRequest has started to arrive.
    asked: bool,
    /// Channels it opened; 0 once its service discovery is answered.
    open: HashSet<u8>,
    /// Open channels whose next car message has not started: the rest of one begun before is not for this phone.
    fresh: HashSet<u8>,
}

/// The car's side of the session as the phone set it up.
#[derive(Default)]
pub struct Resume {
    /// The car's VERSION_REQUEST frame.
    pub version: Vec<u8>,
    /// The car's AUTH_COMPLETE and (patched) ServiceDiscoveryResponse: frame flags without the kind, and the message.
    auth: Option<(u8, Vec<u8>)>,
    sdr: Option<(u8, Vec<u8>)>,
    /// Channels the car agreed to open.
    open: HashSet<u8>,
    /// Channels with a START and no STOP yet, or with the microphone open; the ids mean something else on other than
    /// media channels.
    started: HashSet<u8>,
    /// Phone messages partly relayed to the car: channel -> (frame flags without the kind, bytes left).
    partial: HashMap<u8, (u8, usize)>,
    restart: Option<Restart>,
    /// The car's own BYEBYE_REQUEST, not relayed: the proxy answers it and ends the session for the phone.
    pub bye: Option<Vec<u8>>,
}

impl Resume {
    /// The car's session is far enough to be taken over, and the phone does not keep dying.
    pub fn possible(&self) -> bool {
        self.sdr.is_some()
            && self
                .restart
                .as_ref()
                .is_none_or(|r| r.at.elapsed() > MIN_INTERVAL)
    }

    /// The phone is not the one the car's session began with.
    pub fn restarted(&self) -> bool {
        self.restart.is_some()
    }

    /// The car's verdict on the proxy's certificate, for a restarted phone whose TLS is ready.
    pub fn auth(&self) -> Option<&(u8, Vec<u8>)> {
        self.restart.as_ref().and(self.auth.as_ref())
    }

    /// One complete car message on channel 0, as the phone gets it.
    pub fn control(&mut self, flags: u8, msg: &[u8]) {
        let slot = match message_id(msg) {
            Some(AUTH) => &mut self.auth,
            Some(SDR) => &mut self.sdr,
            _ => return,
        };
        *slot = Some((flags & !MASK, msg.to_vec()));
    }

    /// One car message or frame on a service channel: notes the car's consent to open the channel.
    pub fn opened(&mut self, ch: u8, flags: u8, msg: &[u8]) {
        if flags & (FIRST | CONTROL) == FIRST | CONTROL
            && message_id(msg) == Some(OPENED)
            && ChannelOpenResponse::parse_from_bytes(&msg[2..])
                .is_ok_and(|r| r.status() == MessageStatus::STATUS_SUCCESS)
        {
            self.open.insert(ch);
        }
    }

    /// The phone is gone: ends on the car what it left open there. From now on the car's frames are held.
    pub fn phone_lost(&mut self, tls: &mut Connection, out: &mut Vec<u8>) -> Result<()> {
        const ZEROS: [u8; 16_000] = [0; 16_000];
        for (ch, (flags, mut left)) in self.partial.drain() {
            if left > MAX_AU {
                return Err(format!("channel {ch}: {left} bytes of a message missing").into());
            }
            // The rest of the message is lost, but its framing must be completed
            loop {
                let n = left.min(ZEROS.len());
                left -= n;
                let last = if left == 0 { LAST } else { 0 };
                put(tls, out, ch, flags | last, 0, &ZEROS[..n])?;
                if left == 0 {
                    break;
                }
            }
        }
        let sdr = self
            .sdr
            .as_ref()
            .and_then(|(_, m)| ServiceDiscoveryResponse::parse_from_bytes(&m[2..]).ok())
            .unwrap_or_default();
        for s in &sdr.services {
            let ch = s.id() as u8;
            if !self.started.contains(&ch) {
                continue;
            }
            let msg = if s.media_sink_service.is_some() {
                STOP.to_be_bytes().to_vec()
            } else if s.media_source_service.is_some() {
                let mut m = MicrophoneRequest::new();
                m.set_open(false);
                encode(MIC, &m)?
            } else {
                continue;
            };
            put(tls, out, ch, ENCRYPTED | FIRST | LAST, 0, &msg)?;
        }
        self.started.clear();
        self.restart = Some(Restart {
            at: Instant::now(),
            asked: false,
            open: HashSet::new(),
            fresh: HashSet::new(),
        });
        Ok(())
    }

    /// One car frame. True if it is not for the phone, which has restarted and not opened the channel yet; the car's pings
    /// are answered meanwhile.
    pub fn car(
        &mut self,
        h: Header,
        payload: &[u8],
        tls: &mut Connection,
        out: &mut Vec<u8>,
        plain: &mut Vec<u8>,
    ) -> Result<bool> {
        let Some(r) = &mut self.restart else {
            return Ok(false);
        };
        let first = h.flags & FIRST != 0;
        if r.open.contains(&h.ch) {
            if first {
                r.fresh.remove(&h.ch);
            }
            if !r.fresh.contains(&h.ch) {
                return Ok(false);
            }
        }
        plain.clear();
        open(tls, h.flags, payload, plain)?;
        self.opened(h.ch, h.flags, plain);
        if h.ch == 0 && first {
            match message_id(plain) {
                Some(PING) => {
                    let req = PingRequest::parse_from_bytes(&plain[2..])?;
                    let mut pong = PingResponse::new();
                    pong.set_timestamp(req.timestamp());
                    pong.data = req.data;
                    put(tls, out, 0, h.flags, 0, &encode(PONG, &pong)?)?;
                }
                Some(BYE) => self.bye = Some(plain.clone()),
                _ => {}
            }
        }
        Ok(true)
    }

    /// One phone frame, before it is relayed.
    pub fn phone(&mut self, h: Header, plain: &[u8], ov: &mut Overlay) -> Result<Phone> {
        let id = message_id(plain).filter(|_| h.flags & FIRST != 0);
        if h.ch == 0 {
            let Some(r) = self.restart.as_mut().filter(|r| !r.open.contains(&0)) else {
                return Ok(Phone::Relay);
            };
            r.asked |= id == Some(SDR_REQUEST);
            if !r.asked || h.flags & LAST == 0 {
                return Ok(Phone::Drop);
            }
            let Some((flags, mut sdr)) = self.sdr.clone() else {
                return Ok(Phone::Drop);
            };
            r.open.insert(0);
            r.fresh.insert(0);
            ov.car(0, &mut sdr);
            info!(
                "Android Auto is back after {} ms, the car kept",
                r.at.elapsed().as_millis()
            );
            return Ok(Phone::Answer(flags, sdr));
        }
        // Without the flag the id is the service's own, e.g. a vendor extension's data
        let control = h.flags & CONTROL != 0;
        match id {
            Some(OPEN) if control => {
                let Some(r) = &mut self.restart else {
                    return Ok(Phone::Relay);
                };
                r.open.insert(h.ch);
                r.fresh.insert(h.ch);
                if self.open.contains(&h.ch) {
                    let mut m = ChannelOpenResponse::new();
                    m.set_status(MessageStatus::STATUS_SUCCESS);
                    return Ok(Phone::Answer(h.flags & !MASK, encode(OPENED, &m)?));
                }
            }
            Some(CLOSE) if control => {
                self.open.remove(&h.ch);
            }
            Some(START) => {
                self.started.insert(h.ch);
            }
            Some(STOP) => {
                self.started.remove(&h.ch);
            }
            Some(MIC) => match MicrophoneRequest::parse_from_bytes(&plain[2..]) {
                Ok(r) if r.open() => {
                    self.started.insert(h.ch);
                }
                Ok(_) => {
                    self.started.remove(&h.ch);
                }
                Err(_) => {}
            },
            _ => {}
        }
        Ok(Phone::Relay)
    }

    /// A phone frame with `len` plaintext bytes was relayed to the car as is.
    pub fn relayed(&mut self, h: Header, len: usize) {
        if h.flags & LAST != 0 {
            if h.flags & FIRST == 0 {
                self.partial.remove(&h.ch);
            }
        } else if h.flags & FIRST != 0 {
            let left = (h.total as usize).saturating_sub(len);
            self.partial.insert(h.ch, (h.flags & !MASK, left));
        } else if let Entry::Occupied(mut e) = self.partial.entry(h.ch) {
            e.get_mut().1 = e.get().1.saturating_sub(len);
        }
    }
}
