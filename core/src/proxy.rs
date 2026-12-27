//! One MITM session: version exchange and a TLS handshake per side, then car<->phone relay.
// Ported from aa-proxy-rs mitm.rs proxy() (Copyright (C) Mariusz Białończyk and aa-proxy-rs contributors), GPL-2.0-only.

use crate::frame::{self, Header, ENCRYPTED, FIRST, LAST, MASK};
use crate::mouse::{InputAction, Mouse};
use crate::nav::{Nav, NavSink};
use crate::overlay::{Codec, Overlay};
use crate::patch::{log_services, Opts, Patcher};
use crate::protos::key_event::Key;
use crate::protos::ControlMessageType::{
    MESSAGE_BYEBYE_REQUEST, MESSAGE_BYEBYE_RESPONSE, MESSAGE_ENCAPSULATED_SSL,
};
use crate::protos::InputMessageId::{
    INPUT_MESSAGE_INPUT_REPORT, INPUT_MESSAGE_KEY_BINDING_REQUEST,
};
use crate::protos::{
    ByeByeReason, ByeByeRequest, ByeByeResponse, InputReport, KeyBindingRequest, KeyCode,
};
use crate::resume::{Phone, Resume};
use crate::{diag, tls, Result};
use log::{debug, info, warn};
use protobuf::Message;
use rustls::Connection;
use std::collections::hash_map::{Entry, HashMap};
use std::io::ErrorKind::WouldBlock;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

/// Soft cap on buffered bytes per direction; reading pauses above it (backpressure).
const CAP: usize = 1 << 20;
const READ_CHUNK: usize = 64 << 10;
/// Hard cap on a reassembled message.
pub(crate) const MAX_MSG: usize = 1 << 20;
/// Best-effort time to deliver queued data after a peer disconnects.
const LINGER: Duration = Duration::from_secs(1);
/// Read timeout per side, as in aa-proxy-rs.
const TIMEOUT: Duration = Duration::from_secs(15);
/// A side silent for longer is reported with its TCP state.
const STALL: Duration = Duration::from_secs(2);
const SSL: [u8; 2] = (MESSAGE_ENCAPSULATED_SSL as u16).to_be_bytes();
/// How long the proxy waits on the phone when ending the session in a vanished car's name: for the answer to its goodbye,
/// or to deliver its answer to the phone's.
const BYE_WAIT: Duration = Duration::from_secs(1);
/// How long Android Auto has to switch to the map after the proxy presses Navigation for a vanished car.
const MAP_WAIT: Duration = Duration::from_secs(1);
/// A dead Android Auto's server is down for about a second; one still closing its session would waste a connection.
const RESTART_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 1000 });
/// How long the car is kept waiting for Android Auto's server to come back, and then for the phone's handshake.
const RESTART_WAIT: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 8000 });
const RESTART_HANDSHAKE: Duration = Duration::from_secs(5);
/// Between attempts to connect to the restarted server.
const RESTART_POLL: Duration = Duration::from_millis(250);
const BYE_REQUEST: u16 = MESSAGE_BYEBYE_REQUEST as u16;
const BYE_RESPONSE: u16 = MESSAGE_BYEBYE_RESPONSE as u16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// Not this side's turn yet.
    Wait,
    /// Next frame is the car's VERSION_REQUEST.
    Request,
    /// Next frame is the phone's VERSION_RESPONSE.
    Response,
    Handshake,
    Ready,
}

struct Side {
    name: &'static str,
    sock: TcpStream,
    tls: Connection,
    stage: Stage,
    /// Received, not yet consumed bytes.
    inb: Vec<u8>,
    /// Bytes to send, of which `sent` are already written.
    out: Vec<u8>,
    sent: usize,
    rx_at: Instant,
    /// Gone for this session: EOF, an I/O error or silence past [`TIMEOUT`]; for the phone also any failure on its side
    /// (TLS, protocol). Nothing more is exchanged with it.
    closed: bool,
    /// The phone's last BYEBYE message id, if it said goodbye (the car's goodbye is seen by its [`Rewriter`]).
    bye: Option<u16>,
}

impl Side {
    fn new(
        name: &'static str,
        sock: std::net::TcpStream,
        tls: Connection,
        stage: Stage,
    ) -> Result<Self> {
        sock.set_nodelay(true)?;
        sock.set_nonblocking(true)?;
        Ok(Self {
            name,
            sock: TcpStream::from_std(sock)?,
            tls,
            stage,
            inb: Vec::with_capacity(2 * READ_CHUNK),
            out: Vec::with_capacity(2 * READ_CHUNK),
            sent: 0,
            rx_at: Instant::now(),
            closed: false,
            bye: None,
        })
    }

    fn pending(&self) -> usize {
        self.out.len() - self.sent
    }

    /// Reading pauses while either this side's input or the other side's output is backed up.
    fn can_read(&self, other: &Side) -> bool {
        self.inb.len() < CAP && other.pending() < CAP
    }

    /// Reads what is available without blocking; false on EOF.
    fn read(&mut self) -> Result<bool> {
        self.inb.reserve(READ_CHUNK);
        match self.sock.try_read_buf(&mut self.inb) {
            Ok(0) => {
                self.closed = true;
                Ok(false)
            }
            Ok(_) => {
                self.rx_at = Instant::now();
                Ok(true)
            }
            Err(e) if e.kind() == WouldBlock => Ok(true),
            Err(e) => {
                self.closed = true;
                Err(format!("{}: read: {e}", self.name).into())
            }
        }
    }

    /// Writes as much as the socket accepts without blocking.
    fn flush(&mut self) -> Result<()> {
        while self.pending() > 0 {
            match self.sock.try_write(&self.out[self.sent..]) {
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == WouldBlock => break,
                Err(e) => {
                    self.closed = true;
                    return Err(format!("{}: write: {e}", self.name).into());
                }
            }
        }
        if self.sent == self.out.len() {
            self.out.clear();
            self.sent = 0;
        } else if self.sent >= CAP {
            self.out.drain(..self.sent);
            self.sent = 0;
        }
        Ok(())
    }

    /// Whether the session is stalled until this side sends something (arms the read timeout).
    fn awaited(&self, other: &Side) -> bool {
        match self.stage {
            Stage::Wait => false,
            Stage::Ready => other.stage == Stage::Ready,
            _ => true,
        }
    }

    /// Writes all queued output, waiting for the socket as needed.
    async fn drain(&mut self) -> Result<()> {
        loop {
            self.flush()?;
            if self.pending() == 0 {
                return Ok(());
            }
            self.sock.writable().await?;
        }
    }

    fn eof(&self, other: &Side) -> Result<()> {
        if self.stage == Stage::Ready && other.stage == Stage::Ready {
            info!("{} disconnected", self.name);
            Ok(())
        } else if other.stage == Stage::Response {
            Err(format!(
                "{} disconnected: {} sent no version response",
                self.name, other.name
            )
            .into())
        } else {
            Err(format!("{} disconnected during handshake", self.name).into())
        }
    }
}

/// Delivers car->phone messages reassembled on ch0, the overlay's video channel, the car's input channel, and channels the patcher wants patched.
struct Rewriter {
    patcher: Patcher,
    mouse: Mouse,
    /// Channel -> (FIRST frame flags, max length, plaintext so far).
    asm: HashMap<u8, (u8, usize, Vec<u8>)>,
    diag: bool,
    /// The car sent a BYEBYE request or response.
    bye: bool,
}

impl Rewriter {
    fn wants_input(&self, ch: u8) -> bool {
        self.mouse.enabled() && self.mouse.input_channel() == Some(ch)
    }

    /// False if the frame is not part of a patchable message and must be relayed as is.
    fn frame(
        &mut self,
        h: Header,
        payload: &[u8],
        src: &mut Connection,
        dst: &mut Connection,
        out: &mut Vec<u8>,
        ov: &mut Overlay,
        rs: &mut Resume,
    ) -> Result<bool> {
        let first = h.flags & FIRST != 0;
        let wants_input = self.wants_input(h.ch);
        let mut e = match self.asm.entry(h.ch) {
            Entry::Occupied(_) if first => {
                return Err(format!(
                    "channel {}: new message before the previous one ended",
                    h.ch
                )
                .into())
            }
            Entry::Occupied(e) => e,
            // Single-frame video messages (HU acks) are left to the caller's reused buffer.
            Entry::Vacant(e)
                if first
                    && (h.ch == 0
                        || (ov.video == Some(h.ch) && h.flags & LAST == 0)
                        || self.patcher.wants(h.ch)
                        || wants_input) =>
            {
                // total is 0 on single-frame messages.
                let max = match h.total as usize {
                    0 => MAX_MSG,
                    total => total.min(MAX_MSG),
                };
                e.insert_entry((h.flags, max, Vec::new()))
            }
            Entry::Vacant(_) => return Ok(false),
        };
        let (_, max, msg) = e.get_mut();
        open(src, h.flags, payload, msg)?;
        if msg.len() > *max {
            return Err(format!("channel {}: message exceeds {max} bytes", h.ch).into());
        }
        if h.flags & LAST == 0 {
            return Ok(true);
        }
        let (flags, _, mut msg) = e.remove();
        let base = flags & !MASK;
        if h.ch == 0 {
            let bye = bye_id(&msg);
            car_control(&msg, self.diag)?;
            // With a Navigation key to press first, the goodbye is said by the proxy at the end of the session
            if bye == Some(BYE_REQUEST) && self.patcher.input().is_some() {
                rs.bye = Some(msg);
                return Ok(true);
            }
            self.bye |= bye.is_some();
            // Before patching: what the car itself declares (e.g. an instrument cluster navigation channel)
            log_services(&msg);
        }
        self.patcher.car_to_phone(h.ch, &mut msg)?;
        if h.ch == 0 {
            rs.control(flags, &msg);
            if let Some(cfg) = self.patcher.mouse() {
                if self.mouse.input_channel().is_none() {
                    self.mouse.configure(cfg);
                }
            }
        } else {
            rs.opened(h.ch, flags, &msg);
            if self.wants_input(h.ch) {
                if let Some((size, view)) = ov.geometry() {
                    self.mouse.on_screen(size, view);
                }
                let action = self.mouse.on_car_input(&msg, Instant::now());
                if let Some(c) = self.mouse.take_cursor_update() {
                    ov.set_cursor(c.visible, c.x, c.y, c.pressed);
                }
                match action {
                    InputAction::Forward => {}
                    InputAction::Drop => return Ok(true),
                    InputAction::Replace(msgs) => {
                        for m in msgs {
                            for (kind, range) in frame::fragments(m.len()) {
                                put(dst, out, h.ch, base | kind, m.len() as u32, &m[range])?;
                            }
                        }
                        return Ok(true);
                    }
                }
            }
        }
        if !ov.car(h.ch, &mut msg) {
            return Ok(true);
        }
        for (kind, range) in frame::fragments(msg.len()) {
            put(dst, out, h.ch, base | kind, msg.len() as u32, &msg[range])?;
        }
        Ok(true)
    }
}

/// Always surfaces the car's channel-0 auth verdict: relay on success, fail on rejection.
/// Other control messages stay behind the diag flag.
fn car_control(msg: &[u8], diag: bool) -> Result<()> {
    let Some(status) = diag::auth_status(msg) else {
        if diag {
            diag::log_control("car", msg);
        }
        return Ok(());
    };
    info!("car: AUTH_COMPLETE AuthResponse.status={status}");
    if status != 0 {
        return Err(format!(
            "car rejected auth (AuthResponse.status={status}); the car refused the car-facing identity — present a valid, non-expired phone certificate (subject O=CarService) the car trusts"
        )
        .into());
    }
    Ok(())
}

/// The message id if a channel-0 message is a BYEBYE request or response.
fn bye_id(msg: &[u8]) -> Option<u16> {
    message_id(msg).filter(|&id| id == BYE_REQUEST || id == BYE_RESPONSE)
}

pub(crate) fn message_id(msg: &[u8]) -> Option<u16> {
    msg.first_chunk().map(|b| u16::from_be_bytes(*b))
}

/// `[id][message]`.
pub(crate) fn encode(id: u16, m: &impl Message) -> Result<Vec<u8>> {
    let mut msg = id.to_be_bytes().to_vec();
    m.write_to_vec(&mut msg)?;
    Ok(msg)
}

/// Removes KEYCODE_NAVIGATION from the phone's KEY_BINDING_REQUEST, `[id][KeyBindingRequest]`: the proxy declared the key
/// in the car's name (`FLAG_LEAVE_TO_MAP`), and a car that never offered it may reject the whole request. True if changed.
fn unbind_nav_key(msg: &mut Vec<u8>) -> bool {
    if !msg.starts_with(&(INPUT_MESSAGE_KEY_BINDING_REQUEST as u16).to_be_bytes()) {
        return false;
    }
    let Ok(mut r) = KeyBindingRequest::parse_from_bytes(&msg[2..]) else {
        return false;
    };
    let nav = KeyCode::KEYCODE_NAVIGATION as i32;
    if !r.keycodes.contains(&nav) {
        return false;
    }
    r.keycodes.retain(|&k| k != nav);
    let mut out = msg[..2].to_vec();
    if r.write_to_vec(&mut out).is_err() {
        return false;
    }
    *msg = out;
    true
}

/// The phone's key binding requests on the input channel whose Navigation key the proxy declared: a request split into
/// frames is collected whole, so that the key can be taken out of it.
#[derive(Default)]
struct Unbind {
    ch: Option<u8>,
    /// FIRST frame flags and the request so far.
    asm: Option<(u8, Vec<u8>)>,
}

/// What becomes of a phone frame on the input channel.
enum Bind {
    /// Relayed as is.
    Relay,
    /// Part of a key binding request being collected.
    Held,
    /// The whole request, without the key, and its FIRST frame flags.
    Whole(u8, Vec<u8>),
}

impl Unbind {
    fn frame(&mut self, h: Header, plain: &[u8]) -> Result<Bind> {
        if self.ch != Some(h.ch) {
            return Ok(Bind::Relay);
        }
        if h.flags & FIRST != 0 {
            if self.asm.is_some() {
                return Err(format!(
                    "channel {}: new message before the previous one ended",
                    h.ch
                )
                .into());
            }
            if !plain.starts_with(&(INPUT_MESSAGE_KEY_BINDING_REQUEST as u16).to_be_bytes()) {
                return Ok(Bind::Relay);
            }
            self.asm = Some((h.flags, Vec::new()));
        }
        let Some((_, msg)) = &mut self.asm else {
            return Ok(Bind::Relay);
        };
        msg.extend_from_slice(plain);
        if msg.len() > MAX_MSG {
            return Err(format!("channel {}: message exceeds {MAX_MSG} bytes", h.ch).into());
        }
        if h.flags & LAST == 0 {
            return Ok(Bind::Held);
        }
        let Some((flags, mut msg)) = self.asm.take() else {
            return Ok(Bind::Held);
        };
        if unbind_nav_key(&mut msg) {
            info!("input: Navigation kept out of the key bindings asked of the car");
        }
        Ok(Bind::Whole(flags, msg))
    }
}

/// Appends the plaintext of a frame payload to `out`.
pub(crate) fn open(
    tls: &mut Connection,
    flags: u8,
    payload: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    if flags & ENCRYPTED != 0 {
        tls::read(tls, payload, out)
    } else {
        out.extend_from_slice(payload);
        Ok(())
    }
}

/// Appends one frame carrying `data`, encrypted if `flags` says so.
pub(crate) fn put(
    tls: &mut Connection,
    out: &mut Vec<u8>,
    ch: u8,
    flags: u8,
    total: u32,
    data: &[u8],
) -> Result<()> {
    let at = frame::begin(out, ch, flags, total);
    if flags & ENCRYPTED != 0 {
        tls::encrypt(tls, data, out)?;
    } else {
        out.extend_from_slice(data);
    }
    frame::end(out, at)
}

/// Appends the messages the overlay queued, on the video channel.
fn inject(ov: &mut Overlay, car: &mut Side, phone: &mut Side) -> Result<()> {
    let Some(ch) = ov.video else {
        return Ok(());
    };
    ov.flush(
        |m| {
            frame::fragments(m.len()).try_for_each(|(kind, r)| {
                put(
                    &mut car.tls,
                    &mut car.out,
                    ch,
                    ENCRYPTED | kind,
                    m.len() as u32,
                    &m[r],
                )
            })
        },
        |m| {
            put(
                &mut phone.tls,
                &mut phone.out,
                ch,
                ENCRYPTED | FIRST | LAST,
                0,
                m,
            )
        },
    )
}

/// Appends pending handshake records as one ENCAPSULATED_SSL control frame.
fn ssl_out(tls: &mut Connection, out: &mut Vec<u8>) -> Result<()> {
    if !tls.wants_write() {
        return Ok(());
    }
    let at = frame::begin(out, 0, FIRST | LAST, 0);
    out.extend_from_slice(&SSL);
    tls::flush(tls, out)?;
    frame::end(out, at)
}

/// Consumes buffered frames from `src` as far as the session stage allows; true if any was consumed.
fn pump(
    src: &mut Side,
    dst: &mut Side,
    mut rw: Option<&mut Rewriter>,
    ov: &mut Overlay,
    // Phone side: the proxy's own navigation status channel, answered here and never relayed to the car
    mut nav: Option<&mut Nav>,
    // Phone side: key binding requests that must not ask the car for the Navigation key
    mut unbind: Option<&mut Unbind>,
    rs: &mut Resume,
    plain: &mut Vec<u8>,
    diag: bool,
) -> Result<bool> {
    let mut pos = 0;
    while let Some(h) = frame::parse(&src.inb[pos..]) {
        let frame = &src.inb[pos..pos + h.hlen + h.len];
        let payload = &frame[h.hlen..];
        if diag && h.ch == 0 {
            info!(
                "{}: ch0 frame stage={:?} flags={:#04x} len={} head={}",
                src.name,
                src.stage,
                h.flags,
                h.len,
                diag::hex(&payload[..payload.len().min(8)])
            );
        }
        match src.stage {
            Stage::Wait => break,
            Stage::Request => {
                if diag {
                    info!(
                        "{}: VERSION_REQUEST {}.{}",
                        src.name,
                        be16(payload, 2),
                        be16(payload, 4)
                    );
                }
                rs.version = frame.to_vec();
                dst.out.extend_from_slice(frame);
                src.stage = Stage::Wait;
                dst.stage = Stage::Response;
            }
            Stage::Response => {
                if diag {
                    info!(
                        "{}: VERSION_RESPONSE {}.{} status {}",
                        src.name,
                        be16(payload, 2),
                        be16(payload, 4),
                        be16(payload, 6)
                    );
                }
                // The car is past this if the phone has restarted
                if dst.stage != Stage::Ready {
                    dst.out.extend_from_slice(frame);
                    dst.stage = Stage::Handshake;
                }
                src.stage = Stage::Handshake;
                ssl_out(&mut src.tls, &mut src.out)?;
            }
            // Non-SSL frames during the handshake are dropped, as in aa-proxy-rs.
            Stage::Handshake => {
                if let Some(records) = payload.strip_prefix(&SSL) {
                    tls::read(&mut src.tls, records, plain)?;
                    ssl_out(&mut src.tls, &mut src.out)?;
                    if !src.tls.is_handshaking() {
                        src.stage = Stage::Ready;
                        let suite = src.tls.negotiated_cipher_suite().map(|s| s.suite());
                        info!("{}: TLS ready, {suite:?}", src.name);
                        if diag {
                            diag::log_tls(src.name, &src.tls);
                        }
                        if let Some((flags, msg)) = rs.auth() {
                            put(&mut src.tls, &mut src.out, 0, flags | FIRST | LAST, 0, msg)?;
                        }
                    }
                }
            }
            Stage::Ready if dst.stage != Stage::Ready => break,
            Stage::Ready => {
                let done = match rw.as_deref_mut() {
                    Some(rw) => {
                        rs.car(h, payload, &mut src.tls, &mut src.out, plain)?
                            || rw.frame(
                                h,
                                payload,
                                &mut src.tls,
                                &mut dst.tls,
                                &mut dst.out,
                                ov,
                                rs,
                            )?
                    }
                    None => false,
                };
                if !done {
                    plain.clear();
                    open(&mut src.tls, h.flags, payload, plain)?;
                    if let Some(nav) = nav.as_deref_mut().filter(|n| n.channel() == Some(h.ch)) {
                        if let Some((flags, reply)) = nav.phone(h, plain) {
                            put(&mut src.tls, &mut src.out, h.ch, flags, 0, &reply)?;
                        }
                        pos += h.hlen + h.len;
                        continue;
                    }
                    if rw.is_none() {
                        match rs.phone(h, plain, ov)? {
                            Phone::Relay => {}
                            Phone::Drop => {
                                pos += h.hlen + h.len;
                                continue;
                            }
                            Phone::Answer(flags, msg) => {
                                for (kind, range) in frame::fragments(msg.len()) {
                                    put(
                                        &mut src.tls,
                                        &mut src.out,
                                        h.ch,
                                        flags | kind,
                                        msg.len() as u32,
                                        &msg[range],
                                    )?;
                                }
                                pos += h.hlen + h.len;
                                continue;
                            }
                        }
                        if h.ch == 0 && h.flags & FIRST != 0 {
                            if let Some(id) = bye_id(plain) {
                                src.bye = Some(id);
                            }
                        }
                        let bind = match unbind.as_deref_mut() {
                            Some(u) => u.frame(h, plain)?,
                            None => Bind::Relay,
                        };
                        if let Bind::Whole(flags, msg) = &bind {
                            let base = flags & !MASK;
                            for (kind, range) in frame::fragments(msg.len()) {
                                let total = msg.len() as u32;
                                put(
                                    &mut dst.tls,
                                    &mut dst.out,
                                    h.ch,
                                    base | kind,
                                    total,
                                    &msg[range],
                                )?;
                            }
                        }
                        if !matches!(bind, Bind::Relay) {
                            pos += h.hlen + h.len;
                            continue;
                        }
                    }
                    // Only the car side has a rewriter; the overlay sees both directions.
                    let fwd = match rw {
                        Some(_) => {
                            rs.opened(h.ch, h.flags, plain);
                            ov.car(h.ch, plain)
                        }
                        None => ov.phone(h, plain)?,
                    };
                    if fwd {
                        put(&mut dst.tls, &mut dst.out, h.ch, h.flags, h.total, plain)?;
                        if rw.is_none() {
                            rs.relayed(h, plain.len());
                        }
                    }
                    if rw.is_none() {
                        inject(ov, dst, src)?;
                    }
                }
            }
        }
        pos += h.hlen + h.len;
    }
    src.inb.drain(..pos);
    Ok(pos > 0)
}

/// Big-endian u16 at `i`, or -1 when the frame is too short (diagnostic logging only).
fn be16(b: &[u8], i: usize) -> i32 {
    diag::be16(b, i).map_or(-1, i32::from)
}

pub async fn run(
    phone: std::net::TcpStream,
    car: std::net::TcpStream,
    certs: &Path,
    opts: Opts,
    diag: bool,
    codec: Option<Box<dyn Codec>>,
    nav: Option<Box<dyn NavSink>>,
) -> Result<()> {
    let mut nav = Nav::new(nav);
    if opts.nav_hud && !nav.available() {
        warn!("nav: no receiver in the app; no navigation channel declared");
    }
    // Declared only with a receiver for its messages
    let opts = Opts {
        nav_hud: opts.nav_hud && nav.available(),
        ..opts
    };
    if diag {
        diag::log_own_cert(certs);
    }
    let mut car = Side::new("car", car, tls::server(certs)?, Stage::Request)?;
    let mut phone = Side::new("phone", phone, tls::client(certs)?, Stage::Wait)?;
    let mut rw = Rewriter {
        patcher: Patcher::new(opts),
        mouse: Mouse::new(opts.touchpad_mouse),
        asm: HashMap::new(),
        diag,
        bye: false,
    };
    let mut ov = Overlay::new(codec);
    ov.set_keep_screen(opts.keep_screen);
    ov.set_always(opts.touchpad_mouse);
    let mut plain = Vec::new();
    let mut unbind = Unbind::default();
    let mut rs = Resume::default();
    let addr = phone.sock.peer_addr();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // The car's own messages failed (protocol, TLS): it is not just gone
    let mut car_failed = false;
    // The phone is there but misbehaves or hangs: not a restart
    let mut phone_failed = false;
    let end = loop {
        let end: Result<()> = async {
            loop {
                let rd = [car.can_read(&phone), phone.can_read(&car)];
                let mouse_dl = rw.mouse.next_deadline().map(tokio::time::Instant::from_std);
                // Readiness futures borrow the sockets immutably and are cancel-safe; so is Notified.
                let (timed, poll, m_due) = tokio::select! {
                    r = car.sock.readable(), if rd[0] => r.map(|_| (false, false, false))?,
                    r = phone.sock.readable(), if rd[1] => r.map(|_| (false, false, false))?,
                    r = car.sock.writable(), if car.pending() > 0 => r.map(|_| (false, false, false))?,
                    r = phone.sock.writable(), if phone.pending() > 0 => r.map(|_| (false, false, false))?,
                    _ = tick.tick() => (true, true, false),
                    _ = async { tokio::time::sleep_until(mouse_dl.unwrap()).await }, if mouse_dl.is_some() => (false, false, true),
                    _ = ov.woken() => (false, true, false),
                };
                if timed {
                    if phone.stage != Stage::Ready
                        && rs.restarted()
                        && phone.rx_at.elapsed() > RESTART_HANDSHAKE
                    {
                        phone.closed = true;
                        phone_failed = true;
                        return Err("phone: no answer after its restart".into());
                    }
                    let now = Instant::now();
                    let armed = [rd[0] && car.awaited(&phone), rd[1] && phone.awaited(&car)];
                    for (side, armed) in [(&mut car, armed[0]), (&mut phone, armed[1])] {
                        let silent = now - side.rx_at;
                        if !armed {
                            side.rx_at = now;
                        } else if silent > TIMEOUT {
                            side.closed = true;
                            phone_failed = true;
                            return Err(format!(
                                "{}: no data for {}s",
                                side.name,
                                TIMEOUT.as_secs()
                            )
                            .into());
                        } else if silent > STALL {
                            warn!(
                                "{}: silent for {} ms, pending={} {}",
                                side.name,
                                silent.as_millis(),
                                side.pending(),
                                diag::tcp_info(&side.sock)
                                    .as_deref()
                                    .unwrap_or("no TCP info")
                            );
                        }
                    }
                }
                let car_eof = rd[0] && !car.read()?;
                let phone_eof = rd[1] && !phone.read()?;
                // Until neither side progresses: a stage change on one side can unblock the other.
                loop {
                    let c = pump(
                        &mut car,
                        &mut phone,
                        Some(&mut rw),
                        &mut ov,
                        None,
                        None,
                        &mut rs,
                        &mut plain,
                        diag,
                    )
                    .map_err(|e| {
                        car_failed = true;
                        format!("car: {e}")
                    })?;
                    // Known once the car's ServiceDiscoveryResponse has passed, before the phone opens channels.
                    nav.set_channel(rw.patcher.hud());
                    unbind.ch = rw.patcher.added_nav_key();
                    let p = pump(
                        &mut phone,
                        &mut car,
                        None,
                        &mut ov,
                        Some(&mut nav),
                        Some(&mut unbind),
                        &mut rs,
                        &mut plain,
                        diag,
                    )
                    .map_err(|e| {
                        // A failed phone side (e.g. its TLS) gets nothing more, not even a goodbye
                        phone.closed = true;
                        phone_failed = true;
                        format!("phone: {e}")
                    })?;
                    if !(c || p) {
                        break;
                    }
                }
                if rs.bye.is_some() {
                    return Ok(());
                }
                if m_due && rw.mouse.enabled() && phone.stage == Stage::Ready {
                    if let Some((size, view)) = ov.geometry() {
                        rw.mouse.on_screen(size, view);
                    }
                    let synth = rw.mouse.poll(Instant::now());
                    if let Some(ch) = rw.mouse.input_channel() {
                        for m in synth {
                            put(
                                &mut phone.tls,
                                &mut phone.out,
                                ch,
                                ENCRYPTED | FIRST | LAST,
                                0,
                                &m,
                            )?;
                        }
                    }
                    if let Some(c) = rw.mouse.take_cursor_update() {
                        ov.set_cursor(c.visible, c.x, c.y, c.pressed);
                    }
                }
                if poll {
                    ov.poll(Instant::now());
                    inject(&mut ov, &mut car, &mut phone)?;
                }
                car.flush()?;
                phone.flush()?;
                // Told apart from a used-up server's "during handshake": a new session may work
                if phone_eof && !car_eof && phone.stage != Stage::Ready && rs.restarted() {
                    return Err("phone disconnected during its restart".into());
                }
                if car_eof || phone_eof {
                    let (closed, other) = if car_eof {
                        (&car, &mut phone)
                    } else {
                        (&phone, &mut car)
                    };
                    // Best effort: deliver what the closed side sent last (e.g. BYEBYE).
                    if let Ok(Err(e)) = tokio::time::timeout(LINGER, other.drain()).await {
                        debug!("{}: final flush: {e}", other.name);
                    }
                    return closed.eof(other);
                }
            }
        }
        .await;
        if !phone.closed
            || phone_failed
            || car.closed
            || car_failed
            || rw.bye
            || rs.bye.is_some()
            || phone.bye.is_some()
            || phone.stage != Stage::Ready
            || !rs.possible()
        {
            break end;
        }
        let Ok(addr) = &addr else { break end };
        info!("phone lost, keeping the car for Android Auto's restart");
        // A server still alive may wait for this before it takes the next connection
        let _ = phone.sock.shutdown().await;
        match restart(*addr, &mut car, &mut rs, certs, &mut plain).await {
            Ok(p) => phone = p,
            Err(e) => {
                info!("Android Auto not resumed: {e}");
                break end;
            }
        }
        ov.restart();
        ov.set_cursor(false, 0.5, 0.5, false);
        nav.restart();
        rw.mouse.restart();
        unbind = Unbind::default();
        rw.asm.clear();
    };
    if rs.bye.is_some() {
        let answer = async {
            put(
                &mut car.tls,
                &mut car.out,
                0,
                ENCRYPTED | FIRST | LAST,
                0,
                &bye_response()?,
            )?;
            car.drain().await
        };
        match tokio::time::timeout(LINGER, answer).await {
            Ok(Ok(())) => info!("car said goodbye, answered"),
            Ok(Err(e)) => info!("car said goodbye, answering failed: {e}"),
            Err(_) => info!("car said goodbye, answer not delivered"),
        }
    }
    let ready = car.stage == Stage::Ready && phone.stage == Stage::Ready;
    let what = farewell(
        car.closed || rs.bye.is_some(),
        car_failed,
        rw.bye,
        !phone.closed,
        ready,
        phone.bye,
    );
    if what != Farewell::None {
        let cause = match &end {
            Ok(()) if rs.bye.is_some() => "car said goodbye".to_owned(),
            Ok(()) => "car disconnected".to_owned(),
            Err(e) => e.to_string(),
        };
        let mut gone = Gone {
            phone: &mut phone,
            ov: &mut ov,
            plain: &mut plain,
            bye: rs.bye.take(),
        };
        if what == Farewell::Answer {
            answer_goodbye(&mut gone, &cause).await;
        } else {
            let ended = match rw.patcher.input() {
                Some(ch) => leave_to_map(&mut gone, ch, &cause).await,
                None => false,
            };
            if !ended && !gone.phone.closed {
                match gone.phone.bye {
                    None => say_goodbye(&mut gone, &cause).await,
                    // The phone said goodbye during the map window: its answer may still be on the way
                    Some(BYE_REQUEST) => finish_answer(&mut gone, &cause).await,
                    Some(_) => {}
                }
            }
        }
    }
    end
}

/// Connects to Android Auto's server at `addr` once it is back; meanwhile the car's pings are answered and the rest of what
/// it says is dropped.
async fn restart(
    addr: std::net::SocketAddr,
    car: &mut Side,
    rs: &mut Resume,
    certs: &Path,
    plain: &mut Vec<u8>,
) -> Result<Side> {
    rs.phone_lost(&mut car.tls, &mut car.out)?;
    let lost = tokio::time::Instant::now();
    let mut next = lost + RESTART_PAUSE;
    loop {
        let mut pos = 0;
        while let Some(h) = frame::parse(&car.inb[pos..]) {
            let payload = &car.inb[pos + h.hlen..pos + h.hlen + h.len];
            rs.car(h, payload, &mut car.tls, &mut car.out, plain)?;
            pos += h.hlen + h.len;
        }
        car.inb.drain(..pos);
        if rs.bye.is_some() {
            return Err("car said goodbye".into());
        }
        car.flush()?;
        tokio::select! {
            r = car.sock.readable() => {
                r?;
                if !car.read()? {
                    return Err("car disconnected".into());
                }
            }
            r = car.sock.writable(), if car.pending() > 0 => r?,
            _ = tokio::time::sleep_until(next) => match TcpStream::connect(addr).await {
                Ok(sock) => {
                    let mut phone =
                        Side::new("phone", sock.into_std()?, tls::client(certs)?, Stage::Response)?;
                    phone.out.extend_from_slice(&rs.version);
                    return Ok(phone);
                }
                Err(e) if lost.elapsed() > RESTART_WAIT => return Err(e.into()),
                Err(_) => next = tokio::time::Instant::now() + RESTART_POLL,
            },
        }
    }
}

/// What the proxy says to the phone when the session ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Farewell {
    None,
    /// Answer the phone's own goodbye.
    Answer,
    /// Say goodbye (after the Navigation key, if it is declared).
    Goodbye,
}

/// The car is gone (its socket closed, it went silent, e.g. its Wi-Fi dropped with the ignition, or the proxy answered its
/// goodbye) while both sides were up and the phone is fine: end the session for the phone as the car would, so that Android
/// Auto does not keep a dead client that crashes its next session. Nothing when the car's own goodbye was relayed, after
/// its own failure, or after the phone's.
fn farewell(
    car_gone: bool,
    car_failed: bool,
    car_bye: bool,
    phone_ok: bool,
    ready: bool,
    phone_bye: Option<u16>,
) -> Farewell {
    if !car_gone || car_failed || car_bye || !phone_ok || !ready {
        return Farewell::None;
    }
    match phone_bye {
        None => Farewell::Goodbye,
        // The phone asked to end it, and the car can no longer answer: answer in its name
        Some(BYE_REQUEST) => Farewell::Answer,
        Some(_) => Farewell::None,
    }
}

/// What the proxy works with when it ends the session for the phone in the name of a vanished car.
struct Gone<'a> {
    phone: &'a mut Side,
    /// Accounts for the phone's video: the phone sends no more while acks are owed.
    ov: &'a mut Overlay,
    plain: &'a mut Vec<u8>,
    /// The car's own goodbye, to be said once the phone is ready for it.
    bye: Option<Vec<u8>>,
}

/// Presses the car's Navigation key for the phone and gives Android Auto [`MAP_WAIT`] to switch to the map, so the session
/// does not end on a full-screen app's display (Fermata's companion): ending on one crashes the next session. True if the
/// phone ended the session itself meanwhile (no goodbye needed).
async fn leave_to_map(g: &mut Gone<'_>, ch: u8, cause: &str) -> bool {
    let mut pressed = false;
    let press = async {
        // The video the car never acked: the phone would stop sending it, and Android Auto may not switch to the map
        settle(g)?;
        let ts = now_us();
        for down in [true, false] {
            put(
                &mut g.phone.tls,
                &mut g.phone.out,
                ch,
                ENCRYPTED | FIRST | LAST,
                0,
                &nav_key(down, ts)?,
            )?;
        }
        g.phone.drain().await?;
        pressed = true;
        // Keep reading meanwhile, so the phone's video does not stall on a full socket
        read_until_bye(g).await
    };
    let r = tokio::time::timeout(MAP_WAIT, press).await;
    let key = if pressed {
        "pressed Navigation"
    } else {
        "Navigation not delivered"
    };
    match r {
        Err(_) => {
            info!("car gone ({cause}): {key} for the phone");
            false
        }
        Ok(Ok(Some(_))) => {
            info!("car gone ({cause}): {key}, the phone said goodbye");
            true
        }
        Ok(Ok(None)) => {
            info!("car gone ({cause}): {key}, the phone disconnected");
            true
        }
        Ok(Err(e)) => {
            info!("car gone ({cause}): pressing Navigation failed: {e}");
            false
        }
    }
}

/// Wall-clock microseconds, as aasdk-based head units stamp their input reports.
fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// `[INPUT_REPORT id][InputReport]` with one KEYCODE_NAVIGATION press or release at `ts` (microseconds).
fn nav_key(down: bool, ts: u64) -> Result<Vec<u8>> {
    let mut key = Key::new();
    key.set_keycode(KeyCode::KEYCODE_NAVIGATION as u32);
    key.set_down(down);
    key.set_metastate(0);
    let mut r = InputReport::new();
    r.set_timestamp(ts);
    r.key_event.mut_or_insert_default().keys.push(key);
    encode(INPUT_MESSAGE_INPUT_REPORT as u16, &r)
}

/// `[BYEBYE_RESPONSE id][ByeByeResponse]`.
fn bye_response() -> Result<Vec<u8>> {
    encode(BYE_RESPONSE, &ByeByeResponse::new())
}

/// Queues for the phone, in the vanished car's name, the acks its video is owed.
fn settle(g: &mut Gone<'_>) -> Result<()> {
    let (Some(ch), Some(ack)) = (g.ov.video, g.ov.settle()) else {
        return Ok(());
    };
    put(
        &mut g.phone.tls,
        &mut g.phone.out,
        ch,
        ENCRYPTED | FIRST | LAST,
        0,
        &ack,
    )
}

/// Reads and drops the phone's frames, acking its video, until it says goodbye (Some: its BYEBYE id; a request is answered
/// in the car's name) or disconnects (None), for as long as the caller waits. Every frame is decrypted: TLS records must be
/// read in order. A failure closes the phone side.
async fn read_until_bye(g: &mut Gone<'_>) -> Result<Option<u16>> {
    let r = async {
        loop {
            let mut pos = 0;
            let mut bye = None;
            while let Some(h) = frame::parse(&g.phone.inb[pos..]) {
                let payload = &g.phone.inb[pos + h.hlen..pos + h.hlen + h.len];
                g.plain.clear();
                open(&mut g.phone.tls, h.flags, payload, g.plain)?;
                pos += h.hlen + h.len;
                g.ov.discard(h, g.plain);
                if h.ch == 0 && h.flags & FIRST != 0 {
                    bye = bye_id(g.plain);
                    if bye.is_some() {
                        break;
                    }
                }
            }
            g.phone.inb.drain(..pos);
            settle(g)?;
            if let Some(id) = bye {
                // Known even if the caller's time runs out while answering: the answer is queued, see `finish_answer`
                g.phone.bye = Some(id);
                if id == BYE_REQUEST {
                    put(
                        &mut g.phone.tls,
                        &mut g.phone.out,
                        0,
                        ENCRYPTED | FIRST | LAST,
                        0,
                        &bye_response()?,
                    )?;
                    g.phone.drain().await?;
                    until_eof(g.phone).await?;
                }
                return Ok(Some(id));
            }
            g.phone.flush()?;
            tokio::select! {
                r = g.phone.sock.readable() => r?,
                // The acks must get out even while the phone sends nothing
                r = g.phone.sock.writable(), if g.phone.pending() > 0 => {
                    r?;
                    continue;
                }
            }
            if !g.phone.read()? {
                return Ok(None);
            }
        }
    }
    .await;
    if r.is_err() {
        g.phone.closed = true;
    }
    r
}

/// Reads and drops what the phone still sends until it closes: closing with unread data would reset the connection, which
/// can lose the last message sent to it.
async fn until_eof(phone: &mut Side) -> Result<()> {
    loop {
        phone.inb.clear();
        phone.sock.readable().await?;
        if !phone.read()? {
            return Ok(());
        }
    }
}

/// Sends the phone a BYEBYE_REQUEST and waits up to [`BYE_WAIT`] for its response; best effort.
async fn say_goodbye(g: &mut Gone<'_>, cause: &str) {
    match tokio::time::timeout(BYE_WAIT, goodbye_and_wait(g)).await {
        Ok(Ok(Some(BYE_RESPONSE))) => {
            info!("car gone ({cause}): said goodbye to the phone, it answered")
        }
        Ok(Ok(Some(_))) => {
            info!("car gone ({cause}): said goodbye to the phone, it said goodbye too")
        }
        Ok(Ok(None)) => info!("car gone ({cause}): said goodbye to the phone, it disconnected"),
        Ok(Err(e)) => info!("car gone ({cause}): goodbye to the phone failed: {e}"),
        // The phone's own goodbye came last: its answer may still be on the way
        Err(_) if g.phone.bye == Some(BYE_REQUEST) && !g.phone.closed => {
            finish_answer(g, cause).await
        }
        Err(_) => info!(
            "car gone ({cause}): said goodbye to the phone, no answer in {}s",
            BYE_WAIT.as_secs()
        ),
    }
}

/// The goodbye, then [`read_until_bye`] for the phone's answer.
async fn goodbye_and_wait(g: &mut Gone<'_>) -> Result<Option<u16>> {
    settle(g)?;
    let msg = match g.bye.take() {
        Some(msg) => msg,
        None => {
            let mut req = ByeByeRequest::new();
            req.set_reason(ByeByeReason::USER_SELECTION);
            encode(BYE_REQUEST, &req)?
        }
    };
    put(
        &mut g.phone.tls,
        &mut g.phone.out,
        0,
        ENCRYPTED | FIRST | LAST,
        0,
        &msg,
    )?;
    g.phone.drain().await?;
    read_until_bye(g).await
}

/// Answers the phone's own goodbye in the name of a car that can no longer do it.
async fn answer_goodbye(g: &mut Gone<'_>, cause: &str) {
    let queued = bye_response().and_then(|msg| {
        put(
            &mut g.phone.tls,
            &mut g.phone.out,
            0,
            ENCRYPTED | FIRST | LAST,
            0,
            &msg,
        )
    });
    match queued {
        Ok(()) => finish_answer(g, cause).await,
        Err(e) => info!("car gone ({cause}): answering the phone's goodbye failed: {e}"),
    }
}

/// Delivers the queued answer to the phone's goodbye and waits for it to close, up to [`BYE_WAIT`].
async fn finish_answer(g: &mut Gone<'_>, cause: &str) {
    let finish = async {
        g.phone.drain().await?;
        until_eof(g.phone).await
    };
    match tokio::time::timeout(BYE_WAIT, finish).await {
        Ok(Ok(())) => info!("car gone ({cause}): answered the phone's goodbye"),
        Ok(Err(e)) => info!("car gone ({cause}): answering the phone's goodbye failed: {e}"),
        Err(_) => info!(
            "car gone ({cause}): answered the phone's goodbye, it did not close in {}s",
            BYE_WAIT.as_secs()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::CONTROL;
    use crate::protos::ControlMessageType::{
        MESSAGE_CHANNEL_OPEN_REQUEST, MESSAGE_CHANNEL_OPEN_RESPONSE,
        MESSAGE_SERVICE_DISCOVERY_RESPONSE,
    };
    use crate::protos::{
        ChannelOpenRequest, ChannelOpenResponse, MessageStatus, Service, ServiceDiscoveryResponse,
    };
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream as StdStream};
    use std::ops::Range;
    use std::os::fd::AsRawFd;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::thread;

    const VERSION_REQ: &[u8] = &[0, 1, 0, 1, 0, 7];
    const VERSION_RESP: &[u8] = &[0, 2, 0, 1, 0, 7, 0, 0];
    const AUTH: &[u8] = &[0, 4, 8, 0];
    /// Flags of a message in one frame.
    const ONE: u8 = ENCRYPTED | FIRST | LAST;
    // AUTH_COMPLETE (type 4) with AuthResponse{status: -3} — the real car's rejection payload.
    const AUTH_FAIL: &[u8] = &[
        0, 4, 0x08, 0xfd, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
    ];

    /// Blocking AA endpoint: the fake car is a TLS client, the fake phone a TLS server.
    struct Peer {
        sock: StdStream,
        tls: Connection,
        inb: Vec<u8>,
    }

    impl Peer {
        fn new(sock: StdStream, tls: Connection) -> Self {
            Self {
                sock,
                tls,
                inb: Vec::new(),
            }
        }

        /// The fake phone, past the car's AUTH_COMPLETE.
        fn phone(sock: StdStream) -> Self {
            let mut p = Self::new(sock, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
            p.send(0, FIRST | LAST, 0, VERSION_RESP);
            p.handshake();
            assert_eq!(p.recv().1, AUTH);
            p
        }

        /// The fake car, past its AUTH_COMPLETE.
        fn car(sock: StdStream) -> Self {
            let mut c = Self::new(sock, tls::client(&certs()).unwrap());
            c.send(0, FIRST | LAST, 0, VERSION_REQ);
            assert_eq!(c.recv().1, VERSION_RESP);
            c.handshake();
            c.send(0, FIRST | LAST, 0, AUTH);
            c
        }

        fn send(&mut self, ch: u8, flags: u8, total: u32, data: &[u8]) {
            let mut out = Vec::new();
            put(&mut self.tls, &mut out, ch, flags, total, data).unwrap();
            self.sock.write_all(&out).unwrap();
        }

        /// Like `send`, in two writes with a pause: one frame split across the proxy's reads.
        fn send_split(&mut self, ch: u8, flags: u8, data: &[u8]) {
            let mut out = Vec::new();
            put(&mut self.tls, &mut out, ch, flags, 0, data).unwrap();
            let half = out.len() / 2;
            self.sock.write_all(&out[..half]).unwrap();
            thread::sleep(Duration::from_millis(50));
            self.sock.write_all(&out[half..]).unwrap();
        }

        /// Next frame header and its plaintext payload.
        fn recv(&mut self) -> (Header, Vec<u8>) {
            loop {
                if let Some(h) = frame::parse(&self.inb) {
                    let mut plain = Vec::new();
                    open(
                        &mut self.tls,
                        h.flags,
                        &self.inb[h.hlen..h.hlen + h.len],
                        &mut plain,
                    )
                    .unwrap();
                    self.inb.drain(..h.hlen + h.len);
                    return (h, plain);
                }
                let mut buf = vec![0; READ_CHUNK];
                let n = self.sock.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF");
                self.inb.extend_from_slice(&buf[..n]);
            }
        }

        fn handshake(&mut self) {
            loop {
                let mut out = Vec::new();
                ssl_out(&mut self.tls, &mut out).unwrap();
                self.sock.write_all(&out).unwrap();
                if !self.tls.is_handshaking() {
                    return;
                }
                let (_, p) = self.recv();
                tls::read(
                    &mut self.tls,
                    p.strip_prefix(&SSL).unwrap(),
                    &mut Vec::new(),
                )
                .unwrap();
            }
        }
    }

    fn pair() -> (StdStream, StdStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = StdStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }

    fn certs() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata")
    }

    fn big() -> Vec<u8> {
        (0..40_000u32).map(|i| i as u8).collect()
    }

    #[test]
    fn session_relays_both_ways() {
        let (car_peer, car) = pair();
        let (phone_peer, phone) = pair();
        let proxy = thread::spawn(move || {
            crate::run(phone, car, &certs(), Opts::default(), false, None, None)
        });
        let phone = thread::spawn(move || {
            let mut p = Peer::new(phone_peer, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
            p.send(0, FIRST | LAST, 0, VERSION_RESP);
            p.handshake();
            assert_eq!(p.recv().1, AUTH);
            let mut msg = Vec::new();
            let mut kinds = Vec::new();
            loop {
                let (h, data) = p.recv();
                assert_eq!((h.ch, h.flags & !MASK), (5, ENCRYPTED));
                kinds.push((h.flags & MASK, h.total));
                msg.extend_from_slice(&data);
                if h.flags & LAST != 0 {
                    break;
                }
            }
            assert_eq!(kinds, [(FIRST, 40_000), (0, 0), (LAST, 0)]);
            assert_eq!(msg, big());
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
        });

        let mut c = Peer::new(car_peer, tls::client(&certs()).unwrap());
        c.send(0, FIRST | LAST, 0, VERSION_REQ);
        assert_eq!(c.recv().1, VERSION_RESP);
        c.handshake();
        c.send(0, FIRST | LAST, 0, AUTH);
        let msg = big();
        for (kind, range) in frame::fragments(msg.len()) {
            c.send(5, ENCRYPTED | kind, msg.len() as u32, &msg[range]);
        }
        let (h, pong) = c.recv();
        assert_eq!(
            (h.ch, h.flags, pong.as_slice()),
            (3, ENCRYPTED | FIRST | LAST, &b"\x00\x0bpong"[..])
        );
        phone.join().unwrap();
        drop(c);
        proxy.join().unwrap().unwrap();
    }

    /// Whom the proxy says what to when the session ends.
    #[test]
    fn farewell_cases() {
        use Farewell as F;
        let f = |gone, failed, car_bye, phone_ok, ready, phone_bye| {
            farewell(gone, failed, car_bye, phone_ok, ready, phone_bye)
        };
        // The car vanished, the phone is fine
        assert_eq!(f(true, false, false, true, true, None), F::Goodbye);
        assert_eq!(
            f(true, false, false, true, true, Some(BYE_REQUEST)),
            F::Answer
        );
        assert_eq!(
            f(true, false, false, true, true, Some(BYE_RESPONSE)),
            F::None
        );
        // The car is still there, failed, or said goodbye itself
        assert_eq!(f(false, false, false, true, true, None), F::None);
        assert_eq!(f(true, true, false, true, true, None), F::None);
        assert_eq!(f(true, false, true, true, true, None), F::None);
        // The phone failed, or the session never got going
        assert_eq!(f(true, false, false, false, true, None), F::None);
        assert_eq!(f(true, false, false, true, false, None), F::None);
    }

    /// Runs a session: the fake phone's and the fake car's scripts in threads; the proxy's result.
    fn session(
        opts: Opts,
        phone: impl FnOnce(&mut Peer) + Send + 'static,
        car: impl FnOnce(&mut Peer),
    ) -> Result<()> {
        session_with(opts, None, phone, car)
    }

    /// [`session`] with a receiver of navigation messages.
    fn session_with(
        opts: Opts,
        nav: Option<Box<dyn NavSink>>,
        phone: impl FnOnce(&mut Peer) + Send + 'static,
        car: impl FnOnce(&mut Peer),
    ) -> Result<()> {
        let (car_peer, car_sock) = pair();
        let (phone_peer, phone_sock) = pair();
        let proxy = thread::spawn(move || {
            crate::run(phone_sock, car_sock, &certs(), opts, false, None, nav)
        });
        let phone = thread::spawn(move || phone(&mut Peer::phone(phone_peer)));
        let mut c = Peer::car(car_peer);
        car(&mut c);
        // A graceful close: the car's last message gets through, then the proxy sees EOF. Unread data at close would make
        // it a reset instead, which may lose that message.
        let _ = c.sock.shutdown(std::net::Shutdown::Write);
        let mut buf = [0u8; 4096];
        while matches!(c.sock.read(&mut buf), Ok(n) if n > 0) {}
        drop(c);
        let r = proxy.join().unwrap().map_err(|e| e.to_string().into());
        phone.join().unwrap();
        r
    }

    fn id(m: &[u8]) -> u16 {
        u16::from_be_bytes([m[0], m[1]])
    }

    /// The next read from the proxy is EOF: it sent nothing more.
    fn expect_eof(p: &mut Peer) {
        assert!(p.inb.is_empty());
        assert_eq!(p.sock.read(&mut [0u8; 1]).unwrap(), 0);
    }

    fn bye_request() -> Vec<u8> {
        let mut m = BYE_REQUEST.to_be_bytes().to_vec();
        m.extend_from_slice(&[0x08, 0x01]);
        m
    }

    /// A car that vanishes mid-session (its Wi-Fi gone with the ignition) is seen off for the phone with a BYEBYE.
    #[test]
    fn vanished_car_says_goodbye() {
        // With the option too: the car declares no input service, so there is no key to press
        for opts in [
            Opts::default(),
            Opts::from_flags(0, crate::patch::FLAG_LEAVE_TO_MAP),
        ] {
            says_goodbye(opts);
        }
    }

    fn says_goodbye(opts: Opts) {
        let phone = |p: &mut Peer| {
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
            // The car is gone: the proxy says goodbye in its name
            let (h, m) = p.recv();
            assert_eq!(
                (h.ch, h.flags, id(&m)),
                (0, ENCRYPTED | FIRST | LAST, BYE_REQUEST)
            );
            let req = ByeByeRequest::parse_from_bytes(&m[2..]).unwrap();
            assert_eq!(req.reason(), ByeByeReason::USER_SELECTION);
            // Video still in flight, one frame split across the proxy's reads, then the answer
            p.send_split(5, ENCRYPTED | FIRST | LAST, b"\x00\x00frame");
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &BYE_RESPONSE.to_be_bytes());
            expect_eof(p);
        };
        let car = |c: &mut Peer| assert_eq!(c.recv().1, b"\x00\x0bpong");
        session(opts, phone, car).unwrap();
    }

    /// With FLAG_LEAVE_TO_MAP the Navigation key is declared for the phone but kept from the car's key bindings, and a
    /// vanished car first presses it, then, after the map window, says goodbye.
    #[test]
    fn vanished_car_leaves_to_map() {
        leaves_to_map(false, false, false);
        // A car with its own Navigation key: the key is pressed, the binding request is the phone's as is
        leaves_to_map(true, false, false);
        // A binding request in two frames is collected, so that the key is kept out of it all the same
        leaves_to_map(false, true, false);
        leaves_to_map(true, true, false);
    }

    /// The same when the car says goodbye before leaving: it is answered at once, the phone gets its goodbye last.
    #[test]
    fn departing_car_leaves_to_map() {
        leaves_to_map(false, false, true);
    }

    fn leaves_to_map(car_has_nav: bool, split: bool, car_bye: bool) {
        let nav = KeyCode::KEYCODE_NAVIGATION as i32;
        let home = KeyCode::KEYCODE_HOME as i32;
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut s = Service::new();
        s.set_id(3);
        s.input_source_service
            .mut_or_insert_default()
            .keycodes_supported = if car_has_nav {
            vec![home, nav]
        } else {
            vec![home]
        };
        sdr.services.push(s);
        let mut sdr_msg = (MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16)
            .to_be_bytes()
            .to_vec();
        sdr.write_to_vec(&mut sdr_msg).unwrap();
        let binding = |keys: Vec<i32>| {
            let mut r = KeyBindingRequest::new();
            r.keycodes = keys;
            let mut m = (INPUT_MESSAGE_KEY_BINDING_REQUEST as u16)
                .to_be_bytes()
                .to_vec();
            r.write_to_vec(&mut m).unwrap();
            m
        };
        let bound = binding(vec![home, nav]);
        // Not the reason the proxy gives itself
        let departing = [&BYE_REQUEST.to_be_bytes()[..], &[0x08, 0x02]].concat();
        let farewell = departing.clone();
        let phone = move |p: &mut Peer| {
            let (_, m) = p.recv();
            let got = ServiceDiscoveryResponse::parse_from_bytes(&m[2..]).unwrap();
            assert_eq!(
                got.services[0].input_source_service.keycodes_supported,
                [home, nav]
            );
            if split {
                p.send(3, ENCRYPTED | FIRST, bound.len() as u32, &bound[..3]);
                p.send(3, ENCRYPTED | LAST, 0, &bound[3..]);
            } else {
                p.send(3, ENCRYPTED | FIRST | LAST, 0, &bound);
            }
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
            // The car is gone: Navigation pressed and released on its input channel ...
            let mut ts = Vec::new();
            for down in [true, false] {
                let (h, m) = p.recv();
                assert_eq!(
                    (h.ch, h.flags, id(&m)),
                    (
                        3,
                        ENCRYPTED | FIRST | LAST,
                        INPUT_MESSAGE_INPUT_REPORT as u16
                    )
                );
                let r = InputReport::parse_from_bytes(&m[2..]).unwrap();
                let key = &r.key_event.keys[0];
                assert_eq!((key.keycode(), key.down()), (nav as u32, down));
                ts.push(r.timestamp());
            }
            assert_eq!(ts[0], ts[1]);
            let released = Instant::now();
            // ... video still flows while Android Auto switches, then the goodbye after the map window
            p.send(5, ENCRYPTED | FIRST | LAST, 0, b"\x00\x00frame");
            let (h, m) = p.recv();
            assert_eq!((h.ch, id(&m)), (0, BYE_REQUEST));
            assert_eq!(m == departing, car_bye);
            // Not right away: after the map window (with room for a slow runner)
            assert!(released.elapsed() >= MAP_WAIT / 2);
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &BYE_RESPONSE.to_be_bytes());
            expect_eof(p);
        };
        let car = move |c: &mut Peer| {
            c.send(0, ENCRYPTED | FIRST | LAST, 0, &sdr_msg);
            // The phone's key binding request reaches the car without the key the car never offered
            let asked = if car_has_nav {
                vec![home, nav]
            } else {
                vec![home]
            };
            let (h, mut m) = c.recv();
            if h.flags & LAST == 0 {
                m.extend_from_slice(&c.recv().1);
            }
            assert_eq!(m, binding(asked));
            // Relayed as the phone sent it when there was nothing to take out, else whole
            assert_eq!(h.flags & MASK == FIRST, split && car_has_nav);
            assert_eq!(c.recv().1, b"\x00\x0bpong");
            if car_bye {
                c.send(0, ENCRYPTED | FIRST | LAST, 0, &farewell);
                assert_eq!(id(&c.recv().1), BYE_RESPONSE);
            }
        };
        session(
            Opts::from_flags(0, crate::patch::FLAG_LEAVE_TO_MAP),
            phone,
            car,
        )
        .unwrap();
    }

    /// The phone says goodbye while Android Auto switches to the map and closes only after the map window: it gets the
    /// answer, and no goodbye of the proxy's after it.
    #[test]
    fn phones_goodbye_in_the_map_window() {
        let nav = KeyCode::KEYCODE_NAVIGATION as i32;
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut s = Service::new();
        s.set_id(3);
        s.input_source_service
            .mut_or_insert_default()
            .keycodes_supported = vec![nav];
        sdr.services.push(s);
        let mut sdr_msg = (MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16)
            .to_be_bytes()
            .to_vec();
        sdr.write_to_vec(&mut sdr_msg).unwrap();
        let phone = |p: &mut Peer| {
            p.recv();
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
            for _ in 0..2 {
                assert_eq!(id(&p.recv().1), INPUT_MESSAGE_INPUT_REPORT as u16);
            }
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &bye_request());
            let (h, m) = p.recv();
            assert_eq!((h.ch, id(&m)), (0, BYE_RESPONSE));
            // Past the map window, well within the answer's
            thread::sleep(MAP_WAIT + BYE_WAIT / 4);
            // The proxy is still there, waiting for the phone to close
            p.sock.set_nonblocking(true).unwrap();
            assert_eq!(
                p.sock.read(&mut [0u8; 1]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        };
        let car = move |c: &mut Peer| {
            c.send(0, ENCRYPTED | FIRST | LAST, 0, &sdr_msg);
            assert_eq!(c.recv().1, b"\x00\x0bpong");
        };
        session(
            Opts::from_flags(0, crate::patch::FLAG_LEAVE_TO_MAP),
            phone,
            car,
        )
        .unwrap();
    }

    /// The video the vanished car never acked, and the video the phone sends after, are acked in its name: the phone
    /// stops sending video while acks are owed.
    #[test]
    fn vanished_car_acks_video() {
        use crate::protos::MediaMessageId::{
            MEDIA_MESSAGE_ACK, MEDIA_MESSAGE_DATA, MEDIA_MESSAGE_START,
        };
        use crate::protos::{Ack, DisplayType, Start, VideoConfiguration};
        const SESSION: i32 = 7;
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut s = Service::new();
        s.set_id(5);
        let sink = s.media_sink_service.mut_or_insert_default();
        sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
        sink.video_configs.push(VideoConfiguration::new());
        sdr.services.push(s);
        let mut sdr_msg = (MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16)
            .to_be_bytes()
            .to_vec();
        sdr.write_to_vec(&mut sdr_msg).unwrap();
        let mut start = (MEDIA_MESSAGE_START as u16).to_be_bytes().to_vec();
        let mut st = Start::new();
        st.set_session_id(SESSION);
        st.set_configuration_index(0);
        st.write_to_vec(&mut start).unwrap();
        let mut data = (MEDIA_MESSAGE_DATA as u16).to_be_bytes().to_vec();
        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(b"frame");
        let ack = |m: &[u8]| {
            assert_eq!(id(m), MEDIA_MESSAGE_ACK as u16);
            let a = Ack::parse_from_bytes(&m[2..]).unwrap();
            (a.session_id(), a.ack())
        };
        let (frame, start2) = (data.clone(), start.clone());
        let phone = move |p: &mut Peer| {
            p.recv();
            p.send(5, ENCRYPTED | FIRST | LAST, 0, &start2);
            // The car gets two video messages and vanishes without acking them
            p.send(5, ENCRYPTED | FIRST | LAST, 0, &frame);
            p.send(5, ENCRYPTED | FIRST, frame.len() as u32, &frame[..4]);
            p.send(5, ENCRYPTED | LAST, 0, &frame[4..]);
            let (h, m) = p.recv();
            assert_eq!((h.ch, ack(&m)), (5, (SESSION, 2)));
            let (h, m) = p.recv();
            assert_eq!((h.ch, id(&m)), (0, BYE_REQUEST));
            // Video sent after that is acked too
            p.send(5, ENCRYPTED | FIRST | LAST, 0, &frame);
            let (h, m) = p.recv();
            assert_eq!((h.ch, ack(&m)), (5, (SESSION, 1)));
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &BYE_RESPONSE.to_be_bytes());
            expect_eof(p);
        };
        let car = move |c: &mut Peer| {
            c.send(0, ENCRYPTED | FIRST | LAST, 0, &sdr_msg);
            assert_eq!(c.recv().1, start);
            assert_eq!(c.recv().1, data);
            let (_, mut m) = c.recv();
            m.extend_from_slice(&c.recv().1);
            assert_eq!(m, data);
        };
        session(Opts::default(), phone, car).unwrap();
    }

    /// The phone said goodbye and the car vanished without answering: the proxy answers in its name.
    #[test]
    fn phones_goodbye_answered_for_vanished_car() {
        let phone = |p: &mut Peer| {
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &bye_request());
            let (h, m) = p.recv();
            assert_eq!((h.ch, id(&m)), (0, BYE_RESPONSE));
            expect_eof(p);
        };
        let car = |c: &mut Peer| assert_eq!(id(&c.recv().1), BYE_REQUEST);
        session(Opts::default(), phone, car).unwrap();
    }

    /// The car answered the phone's goodbye itself: nothing more from the proxy.
    #[test]
    fn car_answers_phones_goodbye() {
        let phone = |p: &mut Peer| {
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &bye_request());
            assert_eq!(id(&p.recv().1), BYE_RESPONSE);
            expect_eof(p);
        };
        let car = |c: &mut Peer| {
            assert_eq!(id(&c.recv().1), BYE_REQUEST);
            c.send(0, ENCRYPTED | FIRST | LAST, 0, &BYE_RESPONSE.to_be_bytes());
        };
        session(Opts::default(), phone, car).unwrap();
    }

    /// The car said goodbye itself before leaving: no second one from the proxy.
    #[test]
    fn no_goodbye_after_cars_own() {
        // The phone speaks first: the proxy has then read all it sent, and closes the phone's socket without a reset
        let phone = |p: &mut Peer| {
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
            assert_eq!(id(&p.recv().1), BYE_REQUEST);
            expect_eof(p);
        };
        let car = |c: &mut Peer| {
            assert_eq!(c.recv().1, b"\x00\x0bpong");
            c.send(0, ENCRYPTED | FIRST | LAST, 0, &bye_request());
        };
        session(Opts::default(), phone, car).unwrap();
    }

    /// Runs a session whose phone can restart: the fake phone's script accepts each connection itself.
    fn restartable(
        phone: impl FnOnce(TcpListener) + Send + 'static,
        car: impl FnOnce(Peer),
    ) -> Result<()> {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let phone_sock = StdStream::connect(server.local_addr().unwrap()).unwrap();
        let (car_peer, car_sock) = pair();
        let proxy = thread::spawn(move || {
            crate::run(
                phone_sock,
                car_sock,
                &certs(),
                Opts::default(),
                false,
                None,
                None,
            )
        });
        let phone = thread::spawn(move || phone(server));
        car(Peer::car(car_peer));
        phone.join().unwrap();
        proxy.join().unwrap()
    }

    /// Android Auto dies mid-session and restarts: the car's session goes on with the new one, which gets the car's
    /// earlier answers, while the car sees neither its handshake nor a second opening of a channel.
    #[test]
    fn restarted_phone_keeps_the_car() {
        const CTL: u8 = ONE | CONTROL;
        const START: &[u8] = b"\x80\x01\x08\x01\x10\x00";
        const STOP: &[u8] = b"\x80\x02";
        const OPENED: &[u8] = b"\x00\x08\x08\x00";
        const MIC_ON: &[u8] = b"\x80\x05\x08\x01";
        const MIC_OFF: &[u8] = b"\x80\x05\x08\x00";
        // Not a CHANNEL_OPEN_REQUEST without the control flag
        const DATA: &[u8] = b"\x00\x07data";
        let open = |ch: u8| [0, 7, 8, 0, 16, ch];
        let mut sdr = ServiceDiscoveryResponse::new();
        for ch in [5, 7] {
            let mut s = Service::new();
            s.set_id(ch);
            s.media_sink_service.mut_or_insert_default();
            sdr.services.push(s);
        }
        let mut mic = Service::new();
        mic.set_id(9);
        mic.media_source_service.mut_or_insert_default();
        sdr.services.push(mic);
        let sdr = encode(MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16, &sdr).unwrap();
        let expected = sdr.clone();
        let mut refused = ChannelOpenResponse::new();
        refused.set_status(MessageStatus::STATUS_INVALID_CHANNEL);
        let refused = encode(MESSAGE_CHANNEL_OPEN_RESPONSE as u16, &refused).unwrap();
        let refusal = refused.clone();

        let phone = move |server: TcpListener| {
            let start = || {
                let mut p = Peer::phone(server.accept().unwrap().0);
                p.send(0, ONE, 0, b"\x00\x05");
                assert_eq!(p.recv().1, expected);
                p.send(5, CTL, 0, &open(5));
                let (h, m) = p.recv();
                assert_eq!((h.ch, h.flags, &m[..]), (5, CTL, OPENED));
                p.send(7, CTL, 0, &open(7));
                p
            };
            let mut p = start();
            assert_eq!(p.recv().1, refusal);
            p.send(5, ONE, 0, START);
            // Dies before the car's answer to this
            p.send(9, CTL, 0, &open(9));
            p.send(9, ONE, 0, MIC_ON);
            // Dies in the middle of a message
            p.send(5, ENCRYPTED | FIRST, 100, &[1; 40]);
            drop(p);
            let mut p = start();
            assert_eq!(p.recv().1, OPENED);
            let (h, m) = p.recv();
            assert_eq!((h.ch, &m[..]), (5, &b"\x80\x04fresh"[..]));
            p.send(9, CTL, 0, &open(9));
            let (h, m) = p.recv();
            assert_eq!((h.ch, &m[..]), (9, OPENED));
            p.send(5, ONE, 0, DATA);
            p.send(3, ONE, 0, b"\x00\x0bpong");
            assert_eq!(id(&p.recv().1), BYE_REQUEST);
            p.send(0, ONE, 0, &BYE_RESPONSE.to_be_bytes());
            expect_eof(&mut p);
        };
        let car = |mut c: Peer| {
            assert_eq!(c.recv().1, b"\x00\x05");
            c.send(0, ONE, 0, &sdr);
            assert_eq!(c.recv().1, open(5));
            c.send(5, CTL, 0, OPENED);
            assert_eq!(c.recv().1, open(7));
            c.send(7, CTL, 0, &refused);
            assert_eq!(c.recv().1, START);
            assert_eq!(c.recv().1, open(9));
            assert_eq!(c.recv().1, MIC_ON);
            assert_eq!(c.recv().1, [1; 40]);
            // The phone is gone: its message is completed, its media stopped, the car's ping answered
            let (h, m) = c.recv();
            assert_eq!((h.ch, h.flags, m), (5, ENCRYPTED | LAST, vec![0; 60]));
            assert_eq!(c.recv().1, STOP);
            let (h, m) = c.recv();
            assert_eq!((h.ch, &m[..]), (9, MIC_OFF));
            c.send(9, CTL, 0, OPENED);
            c.send(5, ONE, 0, b"\x80\x04stale");
            c.send(0, ONE, 0, PING);
            let (h, m) = c.recv();
            assert_eq!((h.ch, &m[..]), (0, PONG));
            // Of the new phone the car sees only what is new to it, the channel it refused included
            let (h, m) = c.recv();
            assert_eq!((h.ch, &m[..]), (7, &open(7)[..]));
            c.send(7, CTL, 0, OPENED);
            c.send(5, ONE, 0, b"\x80\x04fresh");
            let (h, m) = c.recv();
            assert_eq!((h.ch, &m[..]), (5, DATA));
            assert_eq!(c.recv().1, b"\x00\x0bpong");
        };
        restartable(phone, car).unwrap();
    }

    /// An empty ServiceDiscoveryResponse: enough for the car's session to be resumable.
    const SDR: &[u8] = &[0, 6];
    const PING: &[u8] = b"\x00\x0b\x08\x2a";
    const PONG: &[u8] = b"\x00\x0c\x08\x2a";

    /// The phone dies in the middle of a message.
    fn die(mut p: Peer) {
        p.send(5, ENCRYPTED | FIRST, 2, &[1]);
    }

    /// The car sees the message of [`die`] completed by the proxy: the wait for the phone's restart has begun.
    fn await_death(c: &mut Peer) {
        assert_eq!(c.recv().1, [1]);
        assert_eq!(c.recv().1, [0]);
    }

    /// Closes the connection with a RST instead of a FIN.
    fn reset(p: Peer) {
        let l = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the descriptor is open, `l` is valid for the length given.
        let r = unsafe {
            libc::setsockopt(
                p.sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                std::ptr::from_ref(&l).cast(),
                std::mem::size_of_val(&l) as libc::socklen_t,
            )
        };
        assert_eq!(r, 0);
    }

    /// The phone's part once the car is gone.
    fn answer_bye(p: &mut Peer) {
        assert_eq!(id(&p.recv().1), BYE_REQUEST);
        p.send(0, ONE, 0, &BYE_RESPONSE.to_be_bytes());
        expect_eof(p);
    }

    fn expect_silence(p: &mut Peer) {
        assert!(p.inb.is_empty());
        let timeout = Some(Duration::from_millis(100));
        p.sock.set_read_timeout(timeout).unwrap();
        let err = p.sock.read(&mut [0u8; 1]).unwrap_err();
        assert_eq!(err.kind(), WouldBlock);
        p.sock.set_read_timeout(None).unwrap();
    }

    /// A [`pair`] whose bytes are passed on one at a time, both ways.
    fn trickle() -> (StdStream, StdStream) {
        let (peer, near) = pair();
        let (far, proxied) = pair();
        for (mut from, mut to) in [
            (near.try_clone().unwrap(), far.try_clone().unwrap()),
            (far, near),
        ] {
            to.set_nodelay(true).unwrap();
            thread::spawn(move || {
                let mut buf = [0; 4096];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    if buf[..n].chunks(1).any(|b| to.write_all(b).is_err()) {
                        break;
                    }
                }
                let _ = to.shutdown(std::net::Shutdown::Write);
            });
        }
        (peer, proxied)
    }

    /// Handshakes and multi-frame messages survive any TCP segmentation.
    #[test]
    fn byte_by_byte_session() {
        const PARTS: [(u8, Range<usize>); 2] = [(FIRST, 0..300), (LAST, 300..600)];
        fn send(p: &mut Peer, ch: u8) {
            for (kind, r) in PARTS {
                p.send(ch, ENCRYPTED | kind, 600, &big()[r]);
            }
        }
        fn recv(p: &mut Peer, ch: u8) {
            for (kind, r) in PARTS {
                let (h, m) = p.recv();
                assert_eq!((h.ch, h.flags), (ch, ENCRYPTED | kind));
                assert_eq!(m, big()[r]);
            }
        }
        let (car_peer, car) = trickle();
        let (phone_peer, phone) = trickle();
        let proxy = thread::spawn(move || {
            crate::run(phone, car, &certs(), Opts::default(), false, None, None)
        });
        let phone = thread::spawn(move || {
            let mut p = Peer::phone(phone_peer);
            recv(&mut p, 5);
            send(&mut p, 3);
            answer_bye(&mut p);
        });
        let mut c = Peer::car(car_peer);
        send(&mut c, 5);
        recv(&mut c, 3);
        drop(c);
        phone.join().unwrap();
        proxy.join().unwrap().unwrap();
    }

    /// A phone connection that ends with a RST is a restart like one that ends with a FIN.
    #[test]
    fn phone_reset_keeps_the_car() {
        let phone = |server: TcpListener| {
            let mut p = Peer::phone(server.accept().unwrap().0);
            assert_eq!(p.recv().1, SDR);
            reset(p);
            let mut p = Peer::phone(server.accept().unwrap().0);
            p.send(0, ONE, 0, b"\x00\x05");
            assert_eq!(p.recv().1, SDR);
            p.send(3, ONE, 0, b"\x00\x0bpong");
            answer_bye(&mut p);
        };
        let car = |mut c: Peer| {
            c.send(0, ONE, 0, SDR);
            assert_eq!(c.recv().1, b"\x00\x0bpong");
        };
        restartable(phone, car).unwrap();
    }

    /// The phone gets its goodbye after a car's RST too.
    #[test]
    fn car_reset_ends_the_session() {
        let phone = |server: TcpListener| {
            let mut p = Peer::phone(server.accept().unwrap().0);
            p.send(3, ONE, 0, b"\x00\x0bpong");
            answer_bye(&mut p);
        };
        let car = |mut c: Peer| {
            assert_eq!(c.recv().1, b"\x00\x0bpong");
            reset(c);
        };
        // Finding: a RST is reported as an error, while a FIN at the same point ends the session with Ok.
        let err = restartable(phone, car).unwrap_err().to_string();
        assert!(err.starts_with("car: read: "), "{err}");
    }

    /// Android Auto never comes back: the car's pings are answered during the wait, then the session ends.
    #[test]
    fn restart_gives_up() {
        let phone = |server: TcpListener| {
            let mut p = Peer::phone(server.accept().unwrap().0);
            assert_eq!(p.recv().1, SDR);
            drop(server);
            die(p);
        };
        let car = |mut c: Peer| {
            let start = Instant::now();
            c.send(0, ONE, 0, SDR);
            await_death(&mut c);
            c.send(0, ONE, 0, PING);
            assert_eq!(c.recv().1, PONG);
            expect_eof(&mut c);
            assert!(start.elapsed() > RESTART_WAIT);
        };
        // Finding: the failed restart is only logged, the session's result is that of the phone's disconnection.
        restartable(phone, car).unwrap();
    }

    /// Finding: the car's pings are neither relayed nor answered while the phone's handshake is slow (up to TIMEOUT).
    #[test]
    fn slow_phone_handshake_holds_the_cars_ping() {
        let (go, wait) = mpsc::channel();
        let phone = move |server: TcpListener| {
            let mut p = Peer::new(server.accept().unwrap().0, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
            p.send(0, FIRST | LAST, 0, VERSION_RESP);
            wait.recv().unwrap();
            p.handshake();
            assert_eq!(p.recv().1, AUTH);
            assert_eq!(p.recv().1, PING);
            p.send(0, ONE, 0, PONG);
            answer_bye(&mut p);
        };
        let car = |mut c: Peer| {
            c.send(0, ONE, 0, PING);
            expect_silence(&mut c);
            go.send(()).unwrap();
            assert_eq!(c.recv().1, PONG);
        };
        restartable(phone, car).unwrap();
    }

    /// Finding: the car's pings are answered while the restarted server is waited for, but not during the handshake with
    /// it (up to RESTART_HANDSHAKE).
    #[test]
    fn restarted_phones_handshake_holds_the_cars_ping() {
        let (connected, reconnect) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let phone = move |server: TcpListener| {
            assert_eq!(Peer::phone(server.accept().unwrap().0).recv().1, SDR);
            let mut p = Peer::new(server.accept().unwrap().0, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
            connected.send(()).unwrap();
            wait.recv().unwrap();
            p.send(0, FIRST | LAST, 0, VERSION_RESP);
            p.handshake();
            assert_eq!(p.recv().1, AUTH);
            p.send(0, ONE, 0, b"\x00\x05");
            assert_eq!(p.recv().1, SDR);
            p.send(3, ONE, 0, b"\x00\x0bpong");
            answer_bye(&mut p);
        };
        let car = |mut c: Peer| {
            c.send(0, ONE, 0, SDR);
            reconnect.recv().unwrap();
            c.send(0, ONE, 0, PING);
            expect_silence(&mut c);
            go.send(()).unwrap();
            assert_eq!(c.recv().1, PONG);
            assert_eq!(c.recv().1, b"\x00\x0bpong");
        };
        restartable(phone, car).unwrap();
    }

    /// Finding: the car's first frame is relayed as its VERSION_REQUEST whatever it is; it is the phone that rejects it.
    #[test]
    fn first_car_frame_is_not_validated() {
        const JUNK: &[u8] = b"\x00\x09junk";
        let (car_peer, car) = pair();
        let (phone_peer, phone) = pair();
        let mut c = Peer::new(car_peer, tls::client(&certs()).unwrap());
        c.send(0, FIRST | LAST, 0, JUNK);
        let phone_thread = thread::spawn(move || {
            let mut p = Peer::new(phone_peer, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, JUNK);
        });
        let err = crate::run(phone, car, &certs(), Opts::default(), false, None, None).unwrap_err();
        assert_eq!(err.to_string(), "phone disconnected during handshake");
        phone_thread.join().unwrap();
    }

    /// A second FIRST before LAST is the receiver's to judge on a relayed channel, and an error on a reassembled one.
    #[test]
    fn duplicate_first_in_a_session() {
        let phone = |p: &mut Peer| {
            for _ in 0..2 {
                let (h, m) = p.recv();
                assert_eq!((h.ch, h.flags, h.total), (5, ENCRYPTED | FIRST, 20));
                assert_eq!(m, b"part");
            }
            p.send(3, ONE, 0, b"\x00\x0bpong");
            expect_eof(p);
        };
        let car = |c: &mut Peer| {
            for _ in 0..2 {
                c.send(5, ENCRYPTED | FIRST, 20, b"part");
            }
            assert_eq!(c.recv().1, b"\x00\x0bpong");
            for _ in 0..2 {
                c.send(0, ENCRYPTED | FIRST, 20, b"part");
            }
        };
        let err = session(Opts::default(), phone, car).unwrap_err();
        assert_eq!(
            err.to_string(),
            "car: channel 0: new message before the previous one ended"
        );
    }

    /// A phone that dies in a message declared too long to be completed is not waited for.
    #[test]
    fn oversized_partial_message_prevents_the_restart() {
        let phone = |server: TcpListener| {
            let mut p = Peer::phone(server.accept().unwrap().0);
            assert_eq!(p.recv().1, SDR);
            p.send(5, ENCRYPTED | FIRST, u32::MAX, b"part");
        };
        let car = |mut c: Peer| {
            c.send(0, ONE, 0, SDR);
            let (h, m) = c.recv();
            assert_eq!((h.total, &m[..]), (u32::MAX, &b"part"[..]));
            expect_eof(&mut c);
        };
        restartable(phone, car).unwrap();
    }

    /// A restarted phone that drops out of the handshake is not reported as a used-up server.
    #[test]
    fn restarted_phone_fails_the_handshake() {
        let phone = |server: TcpListener| {
            assert_eq!(Peer::phone(server.accept().unwrap().0).recv().1, SDR);
            let mut p = Peer::new(server.accept().unwrap().0, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
        };
        let car = |mut c: Peer| {
            c.send(0, ONE, 0, SDR);
            expect_eof(&mut c);
        };
        let err = restartable(phone, car).unwrap_err();
        assert_eq!(err.to_string(), "phone disconnected during its restart");
    }

    /// A phone that dies again right after its restart is not waited for once more.
    #[test]
    fn phone_restarts_once() {
        let phone = |server: TcpListener| {
            assert_eq!(Peer::phone(server.accept().unwrap().0).recv().1, SDR);
            let mut p = Peer::phone(server.accept().unwrap().0);
            p.send(0, ONE, 0, b"\x00\x05");
            assert_eq!(p.recv().1, SDR);
            drop(p);
            server.set_nonblocking(true).unwrap();
            thread::sleep(RESTART_PAUSE + RESTART_POLL);
            assert_eq!(server.accept().unwrap_err().kind(), WouldBlock);
        };
        let car = |mut c: Peer| {
            c.send(0, ONE, 0, SDR);
            expect_eof(&mut c);
        };
        restartable(phone, car).unwrap();
    }

    /// The car says goodbye while the phone is being waited for: it is answered and the session ends.
    #[test]
    fn car_leaves_during_phone_restart() {
        let phone = |server: TcpListener| {
            let mut p = Peer::phone(server.accept().unwrap().0);
            assert_eq!(p.recv().1, SDR);
            die(p);
        };
        let car = |mut c: Peer| {
            c.send(0, ONE, 0, SDR);
            // The phone's death has been noticed, the wait is not over
            await_death(&mut c);
            c.send(0, ONE, 0, &bye_request());
            assert_eq!(id(&c.recv().1), BYE_RESPONSE);
            expect_eof(&mut c);
        };
        restartable(phone, car).unwrap();
    }

    /// The navigation status channel is declared to the phone and answered by the proxy; its messages go to the app, and
    /// nothing of it reaches the car.
    #[test]
    fn nav_channel_is_the_proxys() {
        let phone = |p: &mut Peer| {
            let (h, sdr) = p.recv();
            assert_eq!(h.ch, 0);
            let sdr = ServiceDiscoveryResponse::parse_from_bytes(&sdr[2..]).unwrap();
            let nav = sdr
                .services
                .iter()
                .find(|s| s.navigation_status_service.is_some())
                .expect("navigation status service declared");
            // After the car's highest id
            assert_eq!(nav.id(), 2);
            let mut req = ChannelOpenRequest::new();
            req.set_priority(0);
            req.set_service_id(2);
            let mut m = (MESSAGE_CHANNEL_OPEN_REQUEST as u16).to_be_bytes().to_vec();
            req.write_to_vec(&mut m).unwrap();
            p.send(2, ENCRYPTED | CONTROL | FIRST | LAST, 0, &m);
            let (h, r) = p.recv();
            assert_eq!(
                (h.ch, h.flags, id(&r)),
                (
                    2,
                    ENCRYPTED | CONTROL | FIRST | LAST,
                    MESSAGE_CHANNEL_OPEN_RESPONSE as u16
                )
            );
            // Navigation data for the app, the channel closed, then a message for the car
            p.send(2, ENCRYPTED | FIRST | LAST, 0, b"\x80\x05\x08\x01\x10\x02");
            p.send(2, ENCRYPTED | CONTROL | FIRST | LAST, 0, b"\x00\x09");
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
            // The car leaves: the goodbye, then the end
            assert_eq!(id(&p.recv().1), BYE_REQUEST);
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &BYE_RESPONSE.to_be_bytes());
            expect_eof(p);
        };
        let car = |c: &mut Peer| {
            let mut sdr = ServiceDiscoveryResponse::new();
            let mut s = Service::new();
            s.set_id(1);
            sdr.services.push(s);
            let mut m = (MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16)
                .to_be_bytes()
                .to_vec();
            sdr.write_to_vec(&mut m).unwrap();
            c.send(0, ENCRYPTED | FIRST | LAST, 0, &m);
            // Only the ch3 message arrives: nothing of the navigation channel reaches the car
            let (h, pong) = c.recv();
            assert_eq!((h.ch, pong.as_slice()), (3, &b"\x00\x0bpong"[..]));
        };
        let opts = Opts {
            nav_hud: true,
            ..Opts::default()
        };
        let (sink, log) = crate::nav::tests::recorder(usize::MAX);
        session_with(opts, Some(sink), phone, car).unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                (0x8005, Some(b"\x08\x01\x10\x02".to_vec())),
                (crate::nav::RESET, None)
            ]
        );
    }

    /// Without a receiver in the app no navigation channel is declared.
    #[test]
    fn nav_channel_needs_a_receiver() {
        let phone = |p: &mut Peer| {
            let (_, sdr) = p.recv();
            let sdr = ServiceDiscoveryResponse::parse_from_bytes(&sdr[2..]).unwrap();
            assert!(sdr
                .services
                .iter()
                .all(|s| s.navigation_status_service.is_none()));
            p.send(3, ONE, 0, b"\x00\x0bpong");
            assert_eq!(id(&p.recv().1), BYE_REQUEST);
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &BYE_RESPONSE.to_be_bytes());
            expect_eof(p);
        };
        let car = |c: &mut Peer| {
            let mut sdr = ServiceDiscoveryResponse::new();
            let mut s = Service::new();
            s.set_id(1);
            sdr.services.push(s);
            let mut m = (MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16)
                .to_be_bytes()
                .to_vec();
            sdr.write_to_vec(&mut m).unwrap();
            c.send(0, ENCRYPTED | FIRST | LAST, 0, &m);
            // Leaves only once the phone is up
            assert_eq!(c.recv().1, b"\x00\x0bpong");
        };
        let opts = Opts {
            nav_hud: true,
            ..Opts::default()
        };
        session(opts, phone, car).unwrap();
    }

    /// A failure on the phone's side (here its TLS) ends the session without a goodbye or a key press to it.
    #[test]
    fn no_goodbye_after_phone_failure() {
        let phone = |p: &mut Peer| {
            // A record that does not decrypt
            let mut out = Vec::new();
            let at = frame::begin(&mut out, 3, ENCRYPTED | FIRST | LAST, 0);
            out.extend_from_slice(&[0x17, 3, 3, 0, 5, 1, 2, 3, 4, 5]);
            frame::end(&mut out, at).unwrap();
            p.sock.write_all(&out).unwrap();
            expect_eof(p);
        };
        // The car stays until the proxy ends the session, so that it is not the car that is gone
        let car = |c: &mut Peer| while matches!(c.sock.read(&mut [0u8; 4096]), Ok(n) if n > 0) {};
        let err = session(
            Opts::from_flags(0, crate::patch::FLAG_LEAVE_TO_MAP),
            phone,
            car,
        )
        .unwrap_err();
        assert!(err.to_string().starts_with("phone: "), "{err}");
    }

    /// A non-zero car AuthResponse.status ends the session with an actionable error, also when ch0 is rewritten.
    #[test]
    fn car_auth_failure_is_reported() {
        auth_failure(Opts::default());
        auth_failure(Opts {
            dpi: 160,
            ..Opts::default()
        });
    }

    fn auth_failure(opts: Opts) {
        let (car_peer, car) = pair();
        let (phone_peer, phone) = pair();
        let proxy =
            thread::spawn(move || crate::run(phone, car, &certs(), opts, false, None, None));
        let phone = thread::spawn(move || {
            let mut p = Peer::new(phone_peer, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
            p.send(0, FIRST | LAST, 0, VERSION_RESP);
            p.handshake();
            // Keep the phone socket open until the proxy tears the session down after the reject,
            // otherwise an early phone EOF would end the session before the car's AUTH is processed.
            let _ = p.sock.read(&mut [0u8; 1]);
        });
        let mut c = Peer::new(car_peer, tls::client(&certs()).unwrap());
        c.send(0, FIRST | LAST, 0, VERSION_REQ);
        assert_eq!(c.recv().1, VERSION_RESP);
        c.handshake();
        c.send(0, ENCRYPTED | FIRST | LAST, 0, AUTH_FAIL);
        let err = proxy.join().unwrap().unwrap_err().to_string();
        assert!(
            err.contains("car rejected auth (AuthResponse.status=-3)"),
            "{err}"
        );
        phone.join().unwrap();
        drop(c);
    }

    /// Feeds unencrypted channel-0 frames (patched when dpi is set) to a Rewriter.
    fn reassemble(frames: &[(u8, u32, usize)]) -> Result<bool> {
        let mut rw = Rewriter {
            patcher: Patcher::new(Opts {
                dpi: 160,
                ..Opts::default()
            }),
            mouse: Mouse::new(false),
            asm: HashMap::new(),
            diag: false,
            bye: false,
        };
        let (mut src, mut dst) = (tls::server(&certs())?, tls::client(&certs())?);
        let mut ov = Overlay::new(None);
        frames.iter().try_fold(false, |_, &(flags, total, len)| {
            let h = Header {
                ch: 0,
                flags,
                total,
                hlen: 0,
                len,
            };
            rw.frame(
                h,
                &vec![0; len],
                &mut src,
                &mut dst,
                &mut Vec::new(),
                &mut ov,
                &mut Resume::default(),
            )
        })
    }

    #[test]
    fn reassembly_is_bounded() {
        assert!(reassemble(&[(FIRST, 10, 8)]).unwrap());
        let err = reassemble(&[(FIRST, 10, 8), (0, 0, 8)]).unwrap_err();
        assert_eq!(err.to_string(), "channel 0: message exceeds 10 bytes");
        // An absent or absurd total does not lift the bound
        for total in [0, u32::MAX] {
            assert!(reassemble(&[(FIRST, total, 8), (LAST, 0, 8)]).unwrap());
            let err = reassemble(&[(FIRST, total, 8), (0, 0, MAX_MSG)]).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("channel 0: message exceeds {MAX_MSG} bytes")
            );
        }
    }

    #[test]
    fn first_before_last_fails() {
        let err = reassemble(&[(FIRST, 20, 8), (FIRST, 20, 8)]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "channel 0: new message before the previous one ended"
        );
    }

    #[test]
    fn disconnect_during_handshake_fails() {
        let (car_peer, car) = pair();
        let (_phone_peer, phone) = pair();
        drop(car_peer);
        let err = crate::run(phone, car, &certs(), Opts::default(), false, None, None).unwrap_err();
        assert_eq!(err.to_string(), "car disconnected during handshake");
    }

    #[test]
    fn silent_phone_is_reported() {
        let (car_peer, car) = pair();
        let (_phone_peer, phone) = pair();
        Peer::new(car_peer, tls::client(&certs()).unwrap()).send(0, FIRST | LAST, 0, VERSION_REQ);
        let err = crate::run(phone, car, &certs(), Opts::default(), false, None, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "car disconnected: phone sent no version response"
        );
    }
}
