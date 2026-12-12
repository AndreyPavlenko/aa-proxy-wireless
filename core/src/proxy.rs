//! One MITM session: version exchange and a TLS handshake per side, then car<->phone relay.
// Ported from aa-proxy-rs mitm.rs proxy() (Copyright (C) Mariusz Białończyk and aa-proxy-rs contributors), GPL-2.0-only.

use crate::frame::{self, Header, ENCRYPTED, FIRST, LAST, MASK};
use crate::overlay::{Codec, Overlay};
use crate::patch::{log_services, Opts, Patcher};
use crate::protos::key_event::Key;
use crate::protos::ControlMessageType::{
    MESSAGE_BYEBYE_REQUEST, MESSAGE_BYEBYE_RESPONSE, MESSAGE_ENCAPSULATED_SSL,
};
use crate::protos::InputMessageId::INPUT_MESSAGE_INPUT_REPORT;
use crate::protos::{ByeByeReason, ByeByeRequest, InputReport, KeyCode};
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
/// How long the phone has to answer the goodbye the proxy says for a vanished car.
const BYE: Duration = Duration::from_secs(1);
/// How long Android Auto has to switch to the map after the proxy presses Navigation for a vanished car.
const MAP: Duration = Duration::from_secs(1);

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
    /// Reached EOF or failed reading or writing.
    closed: bool,
    /// Sent a BYEBYE request or response: the session ends by the protocol.
    bye: bool,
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
            bye: false,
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
            self.bye |= is_bye(&msg);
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

/// Whether a channel-0 message is a BYEBYE request or response.
fn is_bye(msg: &[u8]) -> bool {
    let id = msg.first_chunk().map(|b| u16::from_be_bytes(*b));
    id == Some(MESSAGE_BYEBYE_REQUEST as u16) || id == Some(MESSAGE_BYEBYE_RESPONSE as u16)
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
                    if rw.is_none() && h.ch == 0 && h.flags & FIRST != 0 {
                        src.bye |= is_bye(plain);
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
    let mut plain = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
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
                    &mut plain,
                    diag,
                )
                .map_err(|e| format!("car: {e}"))?;
                let p = pump(&mut phone, &mut car, None, &mut ov, &mut plain, diag)
                    .map_err(|e| format!("phone: {e}"))?;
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
    // The car vanished without a goodbye (e.g. its Wi-Fi dropped with the ignition): say it to the phone as the car would,
    // so that Android Auto ends the session cleanly rather than keeping a dead client that crashes its next session.
    if car.stage == Stage::Ready
        && phone.stage == Stage::Ready
        && !phone.closed
        && !phone.bye
        && !rw.bye
    {
        let ended = match rw.patcher.input() {
            Some(ch) => leave_to_map(&mut phone, &mut plain, ch).await,
            None => false,
        };
        if !ended {
            bye(&mut phone, &mut plain).await;
        }
    }
    end
}

/// Presses the car's Navigation key for the phone and gives Android Auto [`MAP`] to switch to the map, so the session does
/// not end on a full-screen app's display (Fermata's companion): ending on one crashes the next session. True if the phone
/// ended the session itself meanwhile (no goodbye needed).
async fn leave_to_map(phone: &mut Side, plain: &mut Vec<u8>, ch: u8) -> bool {
    let press = async {
        for down in [true, false] {
            put(
                &mut phone.tls,
                &mut phone.out,
                ch,
                ENCRYPTED | FIRST | LAST,
                0,
                &nav_key(down)?,
            )?;
        }
        phone.drain().await?;
        // Keep reading meanwhile (TLS records in order), so the phone's video does not stall on a full socket
        skip_until_end(phone, plain).await
    };
    match tokio::time::timeout(MAP, press).await {
        Err(_) => {
            info!("car gone: pressed Navigation for the phone");
            false
        }
        Ok(Ok(())) => {
            info!("car gone: pressed Navigation, the phone ended the session");
            true
        }
        Ok(Err(e)) => {
            info!("car gone: pressing Navigation failed: {e}");
            false
        }
    }
}

/// `[INPUT_REPORT id][InputReport]` with one KEYCODE_NAVIGATION press or release.
fn nav_key(down: bool) -> Result<Vec<u8>> {
    let mut key = Key::new();
    key.set_keycode(KeyCode::KEYCODE_NAVIGATION as u32);
    key.set_down(down);
    key.set_metastate(0);
    let mut r = InputReport::new();
    let us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64);
    r.set_timestamp(us);
    r.key_event.mut_or_insert_default().keys.push(key);
    let mut msg = (INPUT_MESSAGE_INPUT_REPORT as u16).to_be_bytes().to_vec();
    r.write_to_vec(&mut msg)?;
    Ok(msg)
}

/// Reads and drops the phone's frames until it says goodbye or disconnects (Ok), for as long as the caller waits.
async fn skip_until_end(phone: &mut Side, plain: &mut Vec<u8>) -> Result<()> {
    loop {
        let mut pos = 0;
        while let Some(h) = frame::parse(&phone.inb[pos..]) {
            let payload = &phone.inb[pos + h.hlen..pos + h.hlen + h.len];
            plain.clear();
            open(&mut phone.tls, h.flags, payload, plain)?;
            pos += h.hlen + h.len;
            if h.ch == 0 && h.flags & FIRST != 0 && is_bye(plain) {
                phone.inb.drain(..pos);
                return Ok(());
            }
        }
        phone.inb.drain(..pos);
        phone.sock.readable().await?;
        if !phone.read()? {
            return Ok(());
        }
    }
}

/// Sends the phone a BYEBYE_REQUEST and waits up to [`BYE`] for its response; best effort.
async fn bye(phone: &mut Side, plain: &mut Vec<u8>) {
    match tokio::time::timeout(BYE, say_bye(phone, plain)).await {
        Ok(Ok(true)) => info!("car gone: said goodbye to the phone, it answered"),
        Ok(Ok(false)) => info!("car gone: said goodbye to the phone, it disconnected"),
        Ok(Err(e)) => info!("car gone: goodbye to the phone failed: {e}"),
        Err(_) => info!(
            "car gone: said goodbye to the phone, no answer in {}s",
            BYE.as_secs()
        ),
    }
}

/// True once the phone answers the goodbye, false if it disconnects first.
async fn say_bye(phone: &mut Side, plain: &mut Vec<u8>) -> Result<bool> {
    let mut req = ByeByeRequest::new();
    req.set_reason(ByeByeReason::USER_SELECTION);
    let mut msg = (MESSAGE_BYEBYE_REQUEST as u16).to_be_bytes().to_vec();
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
    loop {
        let mut pos = 0;
        while let Some(h) = frame::parse(&phone.inb[pos..]) {
            let payload = &phone.inb[pos + h.hlen..pos + h.hlen + h.len];
            plain.clear();
            // Every frame is decrypted: TLS records must be read in order.
            open(&mut phone.tls, h.flags, payload, plain)?;
            pos += h.hlen + h.len;
            if h.ch == 0 && h.flags & FIRST != 0 && is_bye(plain) {
                return Ok(true);
            }
        }
        phone.inb.drain(..pos);
        phone.sock.readable().await?;
        if !phone.read()? {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// A car that vanishes mid-session (its Wi-Fi gone with the ignition) is seen off for the phone with a BYEBYE.
    #[test]
    fn vanished_car_says_goodbye() {
        use crate::protos::ControlMessageType::*;
        use crate::protos::*;
        use protobuf::Message;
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
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
            // The car is gone: the proxy says goodbye in its name
            let (h, m) = p.recv();
            assert_eq!((h.ch, h.flags), (0, ENCRYPTED | FIRST | LAST));
            assert_eq!(
                u16::from_be_bytes([m[0], m[1]]),
                MESSAGE_BYEBYE_REQUEST as u16
            );
            let req = ByeByeRequest::parse_from_bytes(&m[2..]).unwrap();
            assert_eq!(req.reason(), ByeByeReason::USER_SELECTION);
            // Video still in flight, then the answer
            p.send(5, ENCRYPTED | FIRST | LAST, 0, b"\x00\x00frame");
            p.send(
                0,
                ENCRYPTED | FIRST | LAST,
                0,
                &(MESSAGE_BYEBYE_RESPONSE as u16).to_be_bytes(),
            );
        });

        let mut c = Peer::new(car_peer, tls::client(&certs()).unwrap());
        c.send(0, FIRST | LAST, 0, VERSION_REQ);
        assert_eq!(c.recv().1, VERSION_RESP);
        c.handshake();
        c.send(0, FIRST | LAST, 0, AUTH);
        assert_eq!(c.recv().1, b"\x00\x0bpong");
        drop(c);
        proxy.join().unwrap().unwrap();
        phone.join().unwrap();
    }

    /// With FLAG_LEAVE_TO_MAP the Navigation key is declared, and a vanished car first presses it, then says goodbye.
    #[test]
    fn vanished_car_leaves_to_map() {
        use crate::protos::ControlMessageType::*;
        use crate::protos::*;
        use protobuf::Message;
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut s = Service::new();
        s.set_id(3);
        s.input_source_service
            .mut_or_insert_default()
            .keycodes_supported = vec![KeyCode::KEYCODE_HOME as i32];
        sdr.services.push(s);
        let mut sdr_msg = (MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16)
            .to_be_bytes()
            .to_vec();
        sdr.write_to_vec(&mut sdr_msg).unwrap();
        let (car_peer, car) = pair();
        let (phone_peer, phone) = pair();
        let opts = Opts::from_flags(0, crate::patch::FLAG_LEAVE_TO_MAP);
        let proxy = thread::spawn(move || crate::run(phone, car, &certs(), opts, false, None));
        let phone = thread::spawn(move || {
            let mut p = Peer::new(phone_peer, tls::server(&certs()).unwrap());
            assert_eq!(p.recv().1, VERSION_REQ);
            p.send(0, FIRST | LAST, 0, VERSION_RESP);
            p.handshake();
            assert_eq!(p.recv().1, AUTH);
            let (_, m) = p.recv();
            let got = ServiceDiscoveryResponse::parse_from_bytes(&m[2..]).unwrap();
            assert_eq!(
                got.services[0].input_source_service.keycodes_supported,
                [
                    KeyCode::KEYCODE_HOME as i32,
                    KeyCode::KEYCODE_NAVIGATION as i32
                ]
            );
            p.send(3, ENCRYPTED | FIRST | LAST, 0, b"\x00\x0bpong");
            // The car is gone: Navigation pressed and released on its input channel ...
            for down in [true, false] {
                let (h, m) = p.recv();
                assert_eq!((h.ch, h.flags), (3, ENCRYPTED | FIRST | LAST));
                assert_eq!(
                    u16::from_be_bytes([m[0], m[1]]),
                    INPUT_MESSAGE_INPUT_REPORT as u16
                );
                let key = &InputReport::parse_from_bytes(&m[2..])
                    .unwrap()
                    .key_event
                    .keys[0];
                assert_eq!(
                    (key.keycode(), key.down()),
                    (KeyCode::KEYCODE_NAVIGATION as u32, down)
                );
            }
            // ... video still flows while Android Auto switches, then the goodbye
            p.send(5, ENCRYPTED | FIRST | LAST, 0, b"\x00\x00frame");
            let (h, m) = p.recv();
            assert_eq!(
                (h.ch, u16::from_be_bytes([m[0], m[1]])),
                (0, MESSAGE_BYEBYE_REQUEST as u16)
            );
            p.send(
                0,
                ENCRYPTED | FIRST | LAST,
                0,
                &(MESSAGE_BYEBYE_RESPONSE as u16).to_be_bytes(),
            );
        });

        let mut c = Peer::new(car_peer, tls::client(&certs()).unwrap());
        c.send(0, FIRST | LAST, 0, VERSION_REQ);
        assert_eq!(c.recv().1, VERSION_RESP);
        c.handshake();
        c.send(0, FIRST | LAST, 0, AUTH);
        c.send(0, ENCRYPTED | FIRST | LAST, 0, &sdr_msg);
        assert_eq!(c.recv().1, b"\x00\x0bpong");
        drop(c);
        proxy.join().unwrap().unwrap();
        phone.join().unwrap();
    }

    /// The phone's own goodbye ends the session without a second one from the proxy.
    #[test]
    fn no_goodbye_after_phones_own() {
        use crate::protos::ControlMessageType::*;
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
            let mut bye = (MESSAGE_BYEBYE_REQUEST as u16).to_be_bytes().to_vec();
            bye.extend_from_slice(&[0x08, 0x01]);
            p.send(0, ENCRYPTED | FIRST | LAST, 0, &bye);
            // Nothing more from the proxy: the next read is EOF
            let mut b = [0u8; 1];
            assert_eq!(p.sock.read(&mut b).unwrap(), 0);
        });

        let mut c = Peer::new(car_peer, tls::client(&certs()).unwrap());
        c.send(0, FIRST | LAST, 0, VERSION_REQ);
        assert_eq!(c.recv().1, VERSION_RESP);
        c.handshake();
        c.send(0, FIRST | LAST, 0, AUTH);
        let (h, _) = c.recv();
        assert_eq!(h.ch, 0);
        drop(c);
        proxy.join().unwrap().unwrap();
        phone.join().unwrap();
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
