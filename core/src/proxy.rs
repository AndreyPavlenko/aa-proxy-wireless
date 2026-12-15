//! One MITM session: version exchange and a TLS handshake per side, then car<->phone relay.
// Ported from aa-proxy-rs mitm.rs proxy() (Copyright (C) Mariusz Białończyk and aa-proxy-rs contributors), GPL-2.0-only.

use crate::frame::{self, Header, ENCRYPTED, FIRST, LAST, MASK};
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
use crate::{diag, tls, Result};
use log::{debug, info, warn};
use protobuf::Message;
use rustls::Connection;
use std::collections::hash_map::{Entry, HashMap};
use std::io::ErrorKind::WouldBlock;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;

/// Soft cap on buffered bytes per direction; reading pauses above it (backpressure).
const CAP: usize = 1 << 20;
const READ_CHUNK: usize = 64 << 10;
/// Hard cap on a reassembled car->phone message.
const MAX_MSG: usize = 1 << 20;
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

/// Delivers car->phone messages reassembled on ch0, the overlay's video channel and channels the patcher wants patched.
struct Rewriter {
    patcher: Patcher,
    /// Channel -> (FIRST frame flags, max length, plaintext so far).
    asm: HashMap<u8, (u8, usize, Vec<u8>)>,
    diag: bool,
    /// The car sent a BYEBYE request or response.
    bye: bool,
}

impl Rewriter {
    /// False if the frame is not part of a patchable message and must be relayed as is.
    fn frame(
        &mut self,
        h: Header,
        payload: &[u8],
        src: &mut Connection,
        dst: &mut Connection,
        out: &mut Vec<u8>,
        ov: &mut Overlay,
    ) -> Result<bool> {
        let first = h.flags & FIRST != 0;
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
                        || self.patcher.wants(h.ch)) =>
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
        if h.ch == 0 {
            self.bye |= bye_id(&msg).is_some();
            car_control(&msg, self.diag)?;
            // Before patching: what the car itself declares (e.g. an instrument cluster navigation channel)
            log_services(&msg);
        }
        self.patcher.car_to_phone(h.ch, &mut msg)?;
        if !ov.car(h.ch, &mut msg) {
            return Ok(true);
        }
        let base = flags & !MASK;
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
    msg.first_chunk()
        .map(|b| u16::from_be_bytes(*b))
        .filter(|&id| id == BYE_REQUEST || id == BYE_RESPONSE)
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

/// Appends the plaintext of a frame payload to `out`.
fn open(tls: &mut Connection, flags: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<()> {
    if flags & ENCRYPTED != 0 {
        tls::read(tls, payload, out)
    } else {
        out.extend_from_slice(payload);
        Ok(())
    }
}

/// Appends one frame carrying `data`, encrypted if `flags` says so.
fn put(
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
    // Phone side: the input channel whose key binding request must not ask the car for the Navigation key
    unbind: Option<u8>,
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
                dst.out.extend_from_slice(frame);
                src.stage = Stage::Handshake;
                dst.stage = Stage::Handshake;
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
                    }
                }
            }
            Stage::Ready if dst.stage != Stage::Ready => break,
            Stage::Ready => {
                let done = match rw.as_deref_mut() {
                    Some(rw) => {
                        rw.frame(h, payload, &mut src.tls, &mut dst.tls, &mut dst.out, ov)?
                    }
                    None => false,
                };
                if !done {
                    plain.clear();
                    open(&mut src.tls, h.flags, payload, plain)?;
                    if rw.is_none() {
                        if h.ch == 0 && h.flags & FIRST != 0 {
                            if let Some(id) = bye_id(plain) {
                                src.bye = Some(id);
                            }
                        }
                        if unbind == Some(h.ch)
                            && h.flags & (FIRST | LAST) == FIRST | LAST
                            && unbind_nav_key(plain)
                        {
                            info!(
                                "input: Navigation kept out of the key bindings asked of the car"
                            );
                        }
                    }
                    // Only the car side has a rewriter; the overlay sees both directions.
                    let fwd = match rw {
                        Some(_) => ov.car(h.ch, plain),
                        None => ov.phone(h, plain)?,
                    };
                    if fwd {
                        put(&mut dst.tls, &mut dst.out, h.ch, h.flags, h.total, plain)?;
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
) -> Result<()> {
    if diag {
        diag::log_own_cert(certs);
    }
    let mut car = Side::new("car", car, tls::server(certs)?, Stage::Request)?;
    let mut phone = Side::new("phone", phone, tls::client(certs)?, Stage::Wait)?;
    let mut rw = Rewriter {
        patcher: Patcher::new(opts),
        asm: HashMap::new(),
        diag,
        bye: false,
    };
    let mut ov = Overlay::new(codec);
    ov.set_keep_screen(opts.keep_screen);
    let mut plain = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // The car's own messages failed (protocol, TLS): it is not just gone
    let mut car_failed = false;
    let end: Result<()> = async {
        loop {
            let rd = [car.can_read(&phone), phone.can_read(&car)];
            // Readiness futures borrow the sockets immutably and are cancel-safe; so is Notified.
            let (timed, poll) = tokio::select! {
                r = car.sock.readable(), if rd[0] => r.map(|_| (false, false))?,
                r = phone.sock.readable(), if rd[1] => r.map(|_| (false, false))?,
                r = car.sock.writable(), if car.pending() > 0 => r.map(|_| (false, false))?,
                r = phone.sock.writable(), if phone.pending() > 0 => r.map(|_| (false, false))?,
                _ = tick.tick() => (true, true),
                _ = ov.woken() => (false, true),
            };
            if timed {
                let now = Instant::now();
                let armed = [rd[0] && car.awaited(&phone), rd[1] && phone.awaited(&car)];
                for (side, armed) in [(&mut car, armed[0]), (&mut phone, armed[1])] {
                    let silent = now - side.rx_at;
                    if !armed {
                        side.rx_at = now;
                    } else if silent > TIMEOUT {
                        side.closed = true;
                        return Err(
                            format!("{}: no data for {}s", side.name, TIMEOUT.as_secs()).into()
                        );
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
                    &mut plain,
                    diag,
                )
                .map_err(|e| {
                    car_failed = true;
                    format!("car: {e}")
                })?;
                let unbind = rw.patcher.added_nav_key();
                let p = pump(
                    &mut phone, &mut car, None, &mut ov, unbind, &mut plain, diag,
                )
                .map_err(|e| {
                    // A failed phone side (e.g. its TLS) gets nothing more, not even a goodbye
                    phone.closed = true;
                    format!("phone: {e}")
                })?;
                if !(c || p) {
                    break;
                }
            }
            if poll {
                ov.poll(Instant::now());
                inject(&mut ov, &mut car, &mut phone)?;
            }
            car.flush()?;
            phone.flush()?;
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
    let ready = car.stage == Stage::Ready && phone.stage == Stage::Ready;
    let what = farewell(
        car.closed,
        car_failed,
        rw.bye,
        !phone.closed,
        ready,
        phone.bye,
    );
    if what != Farewell::None {
        let cause = match &end {
            Ok(()) => "car disconnected".to_owned(),
            Err(e) => e.to_string(),
        };
        if what == Farewell::Answer {
            answer_goodbye(&mut phone, &cause).await;
        } else {
            let ended = match rw.patcher.input() {
                Some(ch) => leave_to_map(&mut phone, &mut plain, ch, &cause).await,
                None => false,
            };
            // The phone may have said goodbye during the map window
            if !ended && !phone.closed {
                if phone.bye == Some(BYE_REQUEST) {
                    let finish = async {
                        phone.drain().await?;
                        until_eof(&mut phone).await
                    };
                    if let Ok(Err(e)) = tokio::time::timeout(BYE_WAIT, finish).await {
                        debug!("phone: final goodbye flush: {e}");
                    }
                } else if phone.bye.is_none() {
                    say_goodbye(&mut phone, &mut plain, &cause).await;
                }
            }
        }
    }
    end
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

/// The car is gone (its socket closed, or it went silent, e.g. its Wi-Fi dropped with the ignition) while both sides were up
/// and the phone is fine: end the session for the phone as the car would, so that Android Auto does not keep a dead client
/// that crashes its next session. Nothing when the car said goodbye itself, after its own failure, or after the phone's.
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

/// Presses the car's Navigation key for the phone and gives Android Auto [`MAP_WAIT`] to switch to the map, so the session
/// does not end on a full-screen app's display (Fermata's companion): ending on one crashes the next session. True if the
/// phone ended the session itself meanwhile (no goodbye needed).
async fn leave_to_map(phone: &mut Side, plain: &mut Vec<u8>, ch: u8, cause: &str) -> bool {
    let mut pressed = false;
    let press = async {
        let ts = now_us();
        for down in [true, false] {
            put(
                &mut phone.tls,
                &mut phone.out,
                ch,
                ENCRYPTED | FIRST | LAST,
                0,
                &nav_key(down, ts)?,
            )?;
        }
        phone.drain().await?;
        pressed = true;
        // Keep reading meanwhile, so the phone's video does not stall on a full socket
        read_until_bye(phone, plain).await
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
    let mut msg = (INPUT_MESSAGE_INPUT_REPORT as u16).to_be_bytes().to_vec();
    r.write_to_vec(&mut msg)?;
    Ok(msg)
}

/// `[BYEBYE_RESPONSE id][ByeByeResponse]`.
fn bye_response() -> Result<Vec<u8>> {
    let mut msg = BYE_RESPONSE.to_be_bytes().to_vec();
    ByeByeResponse::new().write_to_vec(&mut msg)?;
    Ok(msg)
}

/// Reads and drops the phone's frames until it says goodbye (Some: its BYEBYE id; a request is answered in the car's name)
/// or disconnects (None), for as long as the caller waits. Every frame is decrypted: TLS records must be read in order.
/// A failure closes the phone side.
async fn read_until_bye(phone: &mut Side, plain: &mut Vec<u8>) -> Result<Option<u16>> {
    let r = async {
        loop {
            let mut pos = 0;
            let mut bye = None;
            while let Some(h) = frame::parse(&phone.inb[pos..]) {
                let payload = &phone.inb[pos + h.hlen..pos + h.hlen + h.len];
                plain.clear();
                open(&mut phone.tls, h.flags, payload, plain)?;
                pos += h.hlen + h.len;
                if h.ch == 0 && h.flags & FIRST != 0 {
                    bye = bye_id(plain);
                    if bye.is_some() {
                        break;
                    }
                }
            }
            phone.inb.drain(..pos);
            if let Some(id) = bye {
                // Known even if the caller's time runs out while answering
                phone.bye = Some(id);
                if id == BYE_REQUEST {
                    let msg = bye_response()?;
                    put(
                        &mut phone.tls,
                        &mut phone.out,
                        0,
                        ENCRYPTED | FIRST | LAST,
                        0,
                        &msg,
                    )?;
                    phone.drain().await?;
                    until_eof(phone).await?;
                }
                return Ok(Some(id));
            }
            phone.sock.readable().await?;
            if !phone.read()? {
                return Ok(None);
            }
        }
    }
    .await;
    if r.is_err() {
        phone.closed = true;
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
async fn say_goodbye(phone: &mut Side, plain: &mut Vec<u8>, cause: &str) {
    match tokio::time::timeout(BYE_WAIT, goodbye_and_wait(phone, plain)).await {
        Ok(Ok(Some(BYE_RESPONSE))) => {
            info!("car gone ({cause}): said goodbye to the phone, it answered")
        }
        Ok(Ok(Some(_))) => {
            info!("car gone ({cause}): said goodbye to the phone, it said goodbye too")
        }
        Ok(Ok(None)) => info!("car gone ({cause}): said goodbye to the phone, it disconnected"),
        Ok(Err(e)) => info!("car gone ({cause}): goodbye to the phone failed: {e}"),
        Err(_) => info!(
            "car gone ({cause}): said goodbye to the phone, no answer in {}s",
            BYE_WAIT.as_secs()
        ),
    }
}

/// The goodbye, then [`read_until_bye`] for the phone's answer.
async fn goodbye_and_wait(phone: &mut Side, plain: &mut Vec<u8>) -> Result<Option<u16>> {
    let mut req = ByeByeRequest::new();
    req.set_reason(ByeByeReason::USER_SELECTION);
    let mut msg = BYE_REQUEST.to_be_bytes().to_vec();
    req.write_to_vec(&mut msg)?;
    put(
        &mut phone.tls,
        &mut phone.out,
        0,
        ENCRYPTED | FIRST | LAST,
        0,
        &msg,
    )?;
    phone.drain().await?;
    read_until_bye(phone, plain).await
}

/// Answers the phone's own goodbye in the name of a car that can no longer do it.
async fn answer_goodbye(phone: &mut Side, cause: &str) {
    let answer = async {
        let msg = bye_response()?;
        put(
            &mut phone.tls,
            &mut phone.out,
            0,
            ENCRYPTED | FIRST | LAST,
            0,
            &msg,
        )?;
        phone.drain().await?;
        until_eof(phone).await
    };
    match tokio::time::timeout(BYE_WAIT, answer).await {
        Ok(Ok(())) => info!("car gone ({cause}): answered the phone's goodbye"),
        Ok(Err(e)) => info!("car gone ({cause}): answering the phone's goodbye failed: {e}"),
        // Sent; the phone did not close within the time
        Err(_) => info!("car gone ({cause}): answered the phone's goodbye"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protos::ControlMessageType::MESSAGE_SERVICE_DISCOVERY_RESPONSE;
    use crate::protos::{Service, ServiceDiscoveryResponse};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream as StdStream};
    use std::path::PathBuf;
    use std::thread;

    const VERSION_REQ: &[u8] = &[0, 1, 0, 1, 0, 7];
    const VERSION_RESP: &[u8] = &[0, 2, 0, 1, 0, 7, 0, 0];
    const AUTH: &[u8] = &[0, 4, 8, 0];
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
        let proxy =
            thread::spawn(move || crate::run(phone, car, &certs(), Opts::default(), false, None));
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
        let (car_peer, car_sock) = pair();
        let (phone_peer, phone_sock) = pair();
        let proxy =
            thread::spawn(move || crate::run(phone_sock, car_sock, &certs(), opts, false, None));
        let phone = thread::spawn(move || {
            let mut p = Peer::new(phone_peer, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
            p.send(0, FIRST | LAST, 0, VERSION_RESP);
            p.handshake();
            assert_eq!(p.recv().1, AUTH);
            phone(&mut p);
        });
        let mut c = Peer::new(car_peer, tls::client(&certs()).unwrap());
        c.send(0, FIRST | LAST, 0, VERSION_REQ);
        assert_eq!(c.recv().1, VERSION_RESP);
        c.handshake();
        c.send(0, FIRST | LAST, 0, AUTH);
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
        leaves_to_map(false);
        // A car with its own Navigation key: the key is pressed, the binding request is the phone's as is
        leaves_to_map(true);
    }

    fn leaves_to_map(car_has_nav: bool) {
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
        let phone = move |p: &mut Peer| {
            let (_, m) = p.recv();
            let got = ServiceDiscoveryResponse::parse_from_bytes(&m[2..]).unwrap();
            assert_eq!(
                got.services[0].input_source_service.keycodes_supported,
                [home, nav]
            );
            p.send(3, ENCRYPTED | FIRST | LAST, 0, &bound);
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
            assert_eq!(c.recv().1, binding(asked));
            assert_eq!(c.recv().1, b"\x00\x0bpong");
        };
        session(
            Opts::from_flags(0, crate::patch::FLAG_LEAVE_TO_MAP),
            phone,
            car,
        )
        .unwrap();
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
        let proxy = thread::spawn(move || crate::run(phone, car, &certs(), opts, false, None));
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
            )
        })
    }

    #[test]
    fn reassembly_is_bounded() {
        assert!(reassemble(&[(FIRST, 10, 8)]).unwrap());
        let err = reassemble(&[(FIRST, 10, 8), (0, 0, 8)]).unwrap_err();
        assert_eq!(err.to_string(), "channel 0: message exceeds 10 bytes");
        let err = reassemble(&[(FIRST, 0, 8), (0, 0, MAX_MSG)]).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("channel 0: message exceeds {MAX_MSG} bytes")
        );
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
        let err = crate::run(phone, car, &certs(), Opts::default(), false, None).unwrap_err();
        assert_eq!(err.to_string(), "car disconnected during handshake");
    }

    #[test]
    fn silent_phone_is_reported() {
        let (car_peer, car) = pair();
        let (_phone_peer, phone) = pair();
        Peer::new(car_peer, tls::client(&certs()).unwrap()).send(0, FIRST | LAST, 0, VERSION_REQ);
        let err = crate::run(phone, car, &certs(), Opts::default(), false, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "car disconnected: phone sent no version response"
        );
    }
}
